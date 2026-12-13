//! Process tasks execute argument vectors directly, without a shell. Writing
//! stdin concurrently with draining both output pipes avoids pipe-buffer stalls.
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::thread;

use rscue_core::{ValueKind, ValueView};

use super::{Environment, Input, Updates, Value, fail, fields, resolved, string, strings};
use crate::error::CliError;
use crate::traits::CliContext;

#[derive(Clone, Copy)]
enum Stream {
    Inherit,
    Bytes,
    String,
}

impl Stream {
    fn parse(input: Input<'_>, key: &str) -> Result<Self, String> {
        Ok(match input.optional(key)? {
            Some(val) if val.kind() == ValueKind::Bytes => Self::Bytes,
            Some(val) if val.kind() != ValueKind::Null => Self::String,
            _ => Self::Inherit,
        })
    }

    fn put(self, updates: &mut Updates, name: &str, bytes: Vec<u8>) -> Vec<u8> {
        let value = match self {
            Self::Inherit => return bytes,
            Self::Bytes => Value::bytes(bytes),
            Self::String => Value::string(String::from_utf8_lossy(&bytes)),
        };
        updates.push((name.to_owned(), value));
        vec![]
    }
}

pub(super) struct Process {
    command: Command,
    display: String,
    stdin: Option<Vec<u8>>,
    stdout: Stream,
    stderr: Stream,
    must_succeed: bool,
}

fn environment(value: &dyn ValueView) -> Result<Vec<(String, String)>, String> {
    let mut env = Vec::new();
    match value.kind() {
        ValueKind::List => {
            for pair in strings(value)? {
                let Some((key, val)) = pair.split_once('=') else {
                    return Err(format!("invalid environment variable {pair:?}"));
                };
                env.push((key.to_owned(), val.to_owned()));
            }
        }
        ValueKind::Struct => {
            for (name, v) in fields(value) {
                env.push((name, string(resolved(v))?.to_owned()));
            }
        }
        _ => return Err(fail(value, "environment")),
    }
    if env.iter().any(|(k, _)| k.is_empty() || k.contains('=')) {
        return Err("invalid environment variable name".into());
    }
    Ok(env)
}

impl Process {
    pub fn prepare(input: Input<'_>, dir: &Path, env: &Environment) -> Result<Self, String> {
        let cmd = input.get("cmd")?;
        let args: Vec<_> = if let Some(text) = cmd.as_str() {
            text.split_whitespace().collect()
        } else {
            strings(cmd)?
        };
        let Some(first) = args.first().filter(|s| !s.is_empty()) else {
            return Err("empty command".into());
        };
        // Search using the workflow's PATH before replacing the child's
        // environment. A task-local env is a replacement, not an overlay.
        let path = env.as_ref().map_or_else(
            || std::env::var_os("PATH"),
            |vars| vars.get(std::ffi::OsStr::new("PATH")).cloned(),
        );
        let program = if Path::new(first).components().count() == 1 {
            path.as_deref().and_then(|p| {
                std::env::split_paths(p)
                    .filter(|p| p.is_absolute())
                    .map(|p| p.join(first))
                    .find(|p| p.is_file())
            })
        } else {
            None
        };
        let mut command = Command::new(program.as_deref().unwrap_or_else(|| Path::new(first)));
        command
            .args(&args[1..])
            .current_dir(match input.optional("dir")? {
                Some(v) => dir.join(string(v)?),
                None => dir.to_path_buf(),
            });
        let vars = environment(input.get("env")?)?;
        if !vars.is_empty() {
            command.env_clear().envs(vars);
        } else if let Some(vars) = env {
            command.env_clear().envs(vars);
        }
        let stdin = match input.optional("stdin")? {
            Some(v) if v.kind() != ValueKind::Null => Some(super::bytes(v)?.to_vec()),
            _ => None,
        };
        command
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::inherit()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        Ok(Self {
            command,
            display: args
                .iter()
                .map(|s| format!("{s:?}"))
                .collect::<Vec<_>>()
                .join(" "),
            stdin,
            stdout: Stream::parse(input, "stdout")?,
            stderr: Stream::parse(input, "stderr")?,
            must_succeed: input.boolean("mustSucceed", true)?,
        })
    }

    fn execute(&mut self) -> io::Result<Output> {
        let mut child = self.command.spawn()?;
        if let Some(mut pipe) = child.stdin.take() {
            let input = self.stdin.take().unwrap_or_default();
            thread::scope(|scope| {
                let writer = scope.spawn(move || pipe.write_all(&input));
                let result = child.wait_with_output();
                if let Err(e) = writer.join().expect("stdin writer")
                    && e.kind() != io::ErrorKind::BrokenPipe
                {
                    return Err(e);
                }
                result
            })
        } else {
            child.wait_with_output()
        }
    }

    pub fn run(mut self) -> Completed {
        let (stdout, stderr, failure) = match self.execute() {
            Ok(output) => {
                let error = (!output.status.success()).then(|| {
                    output.status.code().map_or_else(
                        || output.status.to_string(),
                        |code| format!("exit status {code}"),
                    )
                });
                (output.stdout, output.stderr, error)
            }
            Err(error) => (
                vec![],
                if matches!(self.stderr, Stream::Inherit) {
                    vec![]
                } else {
                    error.to_string().into_bytes()
                },
                Some(error.to_string()),
            ),
        };
        let mut updates = Vec::new();
        let success = failure.is_none();
        let error = failure.filter(|_| self.must_succeed).map(|reason| {
            let mut msg = format!("command [{}] failed: {reason}", self.display);
            if !matches!(self.stderr, Stream::Inherit) && reason.starts_with("exit status") {
                for line in String::from_utf8_lossy(&stderr).trim_end().lines() {
                    msg.push_str("\n  ");
                    msg.push_str(line);
                }
            }
            msg
        });
        let stdout = self.stdout.put(&mut updates, "stdout", stdout);
        let stderr = self.stderr.put(&mut updates, "stderr", stderr);
        updates.push(("success".into(), Value::bool(success)));
        Completed {
            stdout,
            stderr,
            result: error.map_or(Ok(updates), Err),
        }
    }
}

pub(super) struct Completed {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    result: Result<Updates, String>,
}

impl Completed {
    pub fn write(self, ctx: &mut CliContext<'_>, path: &str) -> Result<Updates, CliError> {
        ctx.stdout.write_bytes(&self.stdout)?;
        ctx.stderr.write_bytes(&self.stderr)?;
        self.result.map_err(|e| super::task_error(path, e))
    }
}
