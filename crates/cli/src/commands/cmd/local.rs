//! Single-process tasks. The command's environment is private to this run.
//! Never change process-global variables while evaluator workers may be alive.
use std::collections::BTreeMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use rscue_core::{MaterializedList, ValueKind, ValueView};

use super::{Environment, Input, Task, Updates, Value, bytes, fail, fields, resolved, string};
use crate::traits::CliContext;

pub(super) fn execute(
    ctx: &mut CliContext<'_>,
    task: &Task<'_>,
    env: &mut Environment,
) -> Result<Updates, String> {
    let input = Input(task.value);
    match task.kind {
        "tool/cli.Print" => {
            let text = input.text("text")?;
            ctx.stdout.write_bytes(text.as_bytes()).map_err(msg)?;
            ctx.stdout.write_bytes(b"\n").map_err(msg)?;
        }
        "tool/cli.Ask" => {
            let prompt = input.text("prompt")?;
            let boolean = input.get("response")?.kind() == ValueKind::Bool;
            if !prompt.is_empty() {
                ctx.stdout.write_bytes(prompt.as_bytes()).map_err(msg)?;
                ctx.stdout.write_bytes(b" ").map_err(msg)?;
                ctx.stdout.flush().map_err(msg)?;
            }
            let mut s = String::new();
            io::stdin().read_line(&mut s).map_err(msg)?;
            let s = s.trim_end_matches(['\n', '\r']);
            let answer = if boolean {
                Value::bool(s.eq_ignore_ascii_case("yes"))
            } else {
                Value::string(s)
            };
            return Ok(vec![("response".into(), answer)]);
        }
        "tool/http.Do" => return super::http::request(input),
        kind if kind.starts_with("tool/file.") => return file(&ctx.work_dir, kind, input),
        kind if kind.starts_with("tool/os.") => return environment(env, kind, input),
        _ => return Err(format!("unknown task kind {:?}", task.kind)),
    }
    Ok(vec![])
}

fn msg(error: impl ToString) -> String {
    error.to_string()
}

fn permissions(input: Input<'_>) -> Result<u32, String> {
    let v = input.get("permissions")?;
    v.as_int()
        .and_then(|n| n.to_i64())
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| fail(v, "permissions"))
}

fn file(cwd: &Path, kind: &str, input: Input<'_>) -> Result<Updates, String> {
    match kind {
        "tool/file.Read" => {
            let name = input.text("filename")?;
            let data = fs::read(cwd.join(name)).map_err(|e| format!("open {name}: {e}"))?;
            return Ok(vec![("contents".into(), input.blob("contents", data)?)]);
        }
        "tool/file.Create" | "tool/file.Append" => {
            let name = input.text("filename")?;
            let data = bytes(input.get("contents")?)?;
            let mode = permissions(input)?;
            let append = kind.ends_with(".Append");
            let mut options = fs::OpenOptions::new();
            options
                .write(true)
                .create(true)
                .append(append)
                .truncate(!append);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, mode);
            let mut file = options
                .open(cwd.join(name))
                .map_err(|e| format!("open {name}: {e}"))?;
            file.write_all(data).map_err(msg)?;
        }
        "tool/file.Mkdir" => {
            let name = input.text("path")?;
            let mut builder = fs::DirBuilder::new();
            builder.recursive(input.boolean("createParents", false)?);
            let mode = permissions(input)?;
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, mode);
            builder
                .create(cwd.join(name))
                .map_err(|e| format!("failed to create directory: mkdir {name}: {e}"))?;
        }
        "tool/file.MkdirTemp" => {
            let dir = input.text("dir")?;
            let pattern = input.text("pattern")?;
            if pattern.contains(std::path::is_separator) {
                return Err("pattern contains a path separator".into());
            }
            let (prefix, suffix) = pattern.rsplit_once('*').unwrap_or((pattern, ""));
            let parent = if dir.is_empty() {
                env::temp_dir()
            } else {
                cwd.join(dir)
            };
            let path = tempfile::Builder::new()
                .prefix(prefix)
                .suffix(suffix)
                .tempdir_in(parent)
                .map_err(msg)?
                .keep();
            let display = if dir.is_empty() {
                &path
            } else {
                path.strip_prefix(cwd).unwrap_or(&path)
            };
            return Ok(vec![(
                "path".into(),
                Value::string(display.to_string_lossy()),
            )]);
        }
        "tool/file.Glob" => {
            let pattern = input.text("glob")?;
            let relative = Path::new(pattern).is_relative();
            let pattern = if relative {
                PathBuf::from(glob::Pattern::escape(&cwd.to_string_lossy())).join(pattern)
            } else {
                PathBuf::from(pattern)
            };
            let mut files = Vec::new();
            for path in glob::glob(&pattern.to_string_lossy()).map_err(msg)? {
                let path = path.map_err(msg)?;
                let display = if relative {
                    path.strip_prefix(cwd).unwrap_or(&path)
                } else {
                    &path
                };
                files.push(
                    display
                        .to_string_lossy()
                        .replace(std::path::MAIN_SEPARATOR, "/"),
                );
            }
            files.sort_unstable();
            return Ok(vec![(
                "files".into(),
                Value::List(MaterializedList::closed(
                    files.into_iter().map(Value::string).collect(),
                )),
            )]);
        }
        "tool/file.Symlink" => {
            let name = cwd.join(input.text("filename")?);
            let target = input.text("target")?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(target, name).map_err(msg)?;
            #[cfg(windows)]
            std::os::windows::fs::symlink_file(target, name).map_err(msg)?;
        }
        "tool/file.RemoveAll" => {
            let name = input.text("path")?;
            if Path::new(name).file_name().is_none() {
                return Err("expected a file or directory name".into());
            }
            let path = cwd.join(name);
            let removed = match path.symlink_metadata() {
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    false
                }
                Err(e) => return Err(msg(e)),
                Ok(meta) => {
                    if meta.is_dir() {
                        fs::remove_dir_all(&path)
                    } else {
                        fs::remove_file(&path)
                    }
                    .map_err(msg)?;
                    true
                }
            };
            return Ok(vec![("success".into(), Value::bool(removed))]);
        }
        _ => return Err(format!("unknown file task {kind}")),
    }
    Ok(vec![])
}

fn accepts(v: &dyn ValueView, kind: ValueKind) -> bool {
    v.kind() == kind
        || (0..v.disjunction_len()).any(|i| {
            v.disjunction_variant(i)
                .is_some_and(|(_, val)| accepts(val, kind))
        })
}

fn parse_variable(name: &str, val: &OsStr, v: &dyn ValueView) -> Result<Value, String> {
    let s = val.to_string_lossy();
    if accepts(v, ValueKind::String) || v.is_top() {
        return Ok(Value::string(s));
    }
    if accepts(v, ValueKind::Bool) {
        match s.as_ref() {
            "1" | "t" | "true" | "True" | "T" | "TRUE" => return Ok(Value::bool(true)),
            "0" | "f" | "false" | "False" | "F" | "FALSE" => return Ok(Value::bool(false)),
            _ => {}
        }
    }
    if let Ok(number @ (Value::Int(_) | Value::Float(_))) =
        rscue_stdlib::json_fmt::unmarshal_json(s.as_bytes())
    {
        return Ok(number);
    }
    Err(format!("invalid value for environment variable {name}"))
}

fn environment(env: &mut Environment, kind: &str, input: Input<'_>) -> Result<Updates, String> {
    if kind == "tool/os.Clearenv" {
        *env = Some(BTreeMap::new());
        return Ok(vec![]);
    }
    let env = env.get_or_insert_with(|| env::vars_os().collect());
    let mut output = vec![];
    for (key, value) in fields(input.0).filter(|(key, _)| !key.starts_with('$')) {
        if key.is_empty() || key.contains(['=', '\0']) {
            return Err("invalid environment variable name".into());
        }
        let name = OsString::from(&key);
        match kind {
            "tool/os.Setenv" => {
                let v = resolved(value);
                if v.kind() == ValueKind::Null {
                    env.remove(&name);
                    continue;
                }
                let s = v
                    .as_bool()
                    .map(|b| b.to_string())
                    .or_else(|| v.as_number().map(|n| n.to_string()))
                    .map(Ok)
                    .unwrap_or_else(|| string(v).map(str::to_owned))?;
                env.insert(name, s.into());
            }
            "tool/os.Getenv" | "tool/os.Environ" => {
                let val = env
                    .get(&name)
                    .map_or(Ok(Value::Null), |s| parse_variable(&key, s, value))?;
                output.push((key, val));
            }
            _ => return Err(format!("unknown environment task {kind}")),
        }
    }
    if kind == "tool/os.Environ" {
        for (key, val) in env {
            let key = key.to_string_lossy();
            if input.0.lookup_field(&key).is_none() {
                output.push((key.into_owned(), Value::string(val.to_string_lossy())));
            }
        }
    }
    Ok(output)
}
