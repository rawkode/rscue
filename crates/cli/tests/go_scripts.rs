//! Runs upstream CUE testscript archives in `tests/testdata/go_scripts` against `rscue`.
//!
//! Each `_registry<id>` directory is served by a [`MockRegistry`], with `CUE_REGISTRY<id>`
//! pointing at it, as Go's `cuetestscript.Setup` does. `memregistry` starts an empty registry
//! with immutable tags for publish tests.

#[path = "support/go_source.rs"]
mod go_source;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use regex::Regex;
use rscue_core::OsFileSystem;
use rscue_loader::auth::Environment;
use rscue_loader::testing::{MockRegistry, TokenCredential};
use rscue_loader::{CueRegistryConfig, UreqOciRegistryClient, module, modzip, publish};

const LANGUAGE_VERSION: &str = "v0.18.0";

#[test]
fn go_mod_scripts() {
    run_scripts(|name| {
        !name.starts_with("lsp_")
            && !name.starts_with("embed")
            && !name.starts_with("cmd_")
            && !name.starts_with("get_go_")
            && !name.starts_with("fmt")
            && !is_rewrite(name)
            && !is_conversion(name)
            && !is_value_script(name)
    });
}

fn is_value_script(name: &str) -> bool {
    name.starts_with("eval_")
        || name.starts_with("export_")
        || name.starts_with("vet_")
        || matches!(
            name,
            "cyclecomp"
                | "dotfile"
                | "empty_yaml"
                | "help_doc"
                | "hidden"
                | "inject"
                | "injecterr"
                | "json_syntax_error"
                | "openlists_export"
                | "vet"
        )
        || (name.starts_with("issue")
            && name != "issue2955" // Authenticated registry
            && !is_conversion(name)
            && !is_rewrite(name))
}

#[test]
fn go_value_scripts() {
    run_scripts(is_value_script);
}

#[test]
fn go_embed_scripts() {
    run_scripts(|name| name.starts_with("embed"));
}

#[test]
fn go_lsp_scripts() {
    run_scripts(|name| name.starts_with("lsp_"));
}

/// Includes CUE's process rendezvous, stdin, binary capture, environment
/// and task-origin tests. These scripts also call POSIX utilities directly.
#[test]
#[cfg(unix)]
fn go_workflow_scripts() {
    run_scripts(|name| name.starts_with("cmd_") && !is_conversion(name));
}

/// The archive already contains the JSON emitted by Go. Exercise the Rust
/// converter and vet against those bytes even on machines without Go.
#[test]
fn go_source_scripts() {
    run_scripts(|name| name.starts_with("get_go_") && name != "get_go_non_local");
}

/// Regenerate and compare that JSON, exercise go list, and use the bundled
/// module proxy to check transitive module downloads without network access.
#[test]
#[ignore = "requires RSCUE_GO_BIN pointing at a Go 1.27 or newer toolchain"]
fn go_source_with_toolchain() {
    let bin = PathBuf::from(std::env::var_os("RSCUE_GO_BIN").expect("set RSCUE_GO_BIN"));
    assert!(bin.is_absolute() && bin.is_file());
    run_scripts_with(|name| name.starts_with("get_go_"), Some(&bin));
}

fn is_conversion(name: &str) -> bool {
    name.starts_with("def_")
        || name.starts_with("get_crd_")
        || name.starts_with("import_")
        || matches!(
            name,
            "cmd_jsonpb"
                | "filetypes_pb"
                | "encoding_toml"
                | "issue116"
                | "issue217"
                | "issue289"
                | "issue304"
                | "issue3464"
        )
}

#[test]
fn go_conversion_scripts() {
    run_scripts(is_conversion);
}

fn is_rewrite(name: &str) -> bool {
    name.starts_with("modrename")
        || name.starts_with("modupgrade")
        || name.starts_with("fix")
        || name.starts_with("trim")
        || name == "issue236"
}

#[test]
fn go_rewrite_scripts() {
    run_scripts(is_rewrite);
}

#[test]
fn go_format_scripts() {
    run_scripts(|name| name.starts_with("fmt"));
}

fn run_scripts(include: impl Fn(&str) -> bool) {
    run_scripts_with(include, None);
}

fn run_scripts_with(include: impl Fn(&str) -> bool, go: Option<&Path>) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/testdata/go_scripts");
    let mut scripts: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "txtar"))
        .filter(|path| include(&path.file_stem().unwrap().to_string_lossy()))
        .collect();
    scripts.sort();
    assert!(
        !scripts.is_empty(),
        "expected the Go scripts in {}",
        dir.display()
    );

    let helpers = scripts
        .iter()
        .any(|path| path.ends_with("cmd_concurrent.txtar"))
        .then(|| {
            let dir = tempfile::tempdir().unwrap();
            let status = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
                .args(["--edition=2024", "tests/support/testcmd.rs", "--out-dir"])
                .arg(dir.path())
                .status()
                .unwrap();
            assert!(status.success(), "compiling workflow test helper");
            dir
        });
    let failures: Vec<String> = scripts
        .iter()
        .filter_map(|path| {
            let name = path.file_stem().unwrap().to_string_lossy().into_owned();
            Script::run(
                &name,
                &std::fs::read_to_string(path).unwrap(),
                go,
                helpers.as_ref().map(tempfile::TempDir::path),
            )
            .err()
            .map(|err| format!("{name}: {err}"))
        })
        .collect();
    assert!(
        failures.is_empty(),
        "{} of {} scripts failed:\n\n{}",
        failures.len(),
        scripts.len(),
        failures.join("\n\n")
    );
}

/// Splits a txtar archive into its comment (the script) and its files.
fn parse_txtar(text: &str) -> (String, Vec<(String, String)>) {
    let mut script = String::new();
    let mut files: Vec<(String, String)> = Vec::new();
    for line in text.split_inclusive('\n') {
        let header = line
            .trim_end_matches('\n')
            .strip_prefix("-- ")
            .and_then(|rest| rest.strip_suffix(" --"));
        match (header, files.last_mut()) {
            (Some(name), _) => files.push((name.trim().to_owned(), String::new())),
            (None, Some((_, data))) => data.push_str(line),
            (None, None) => script.push_str(line),
        }
    }
    // Go txtar supplies a final newline for the last non-empty file.
    if let Some((_, data)) = files.last_mut()
        && !data.is_empty()
        && !data.ends_with('\n')
    {
        data.push('\n');
    }
    (script, files)
}

struct Script {
    root: tempfile::TempDir,
    work: PathBuf,
    cwd: PathBuf,
    env: BTreeMap<String, String>,
    stdin: Option<String>,
    stdout: String,
    stderr: String,
    registries: Vec<MockRegistry>,
}

impl Script {
    fn run(
        name: &str,
        text: &str,
        go: Option<&Path>,
        helpers: Option<&Path>,
    ) -> Result<(), String> {
        let (commands, files) = parse_txtar(text);
        let mut script = Self::setup(name, &files);
        if let Some(dir) = helpers {
            let path = std::env::var_os("PATH").unwrap_or_default();
            let entries = std::iter::once(dir.to_path_buf()).chain(std::env::split_paths(&path));
            script.env.insert(
                "PATH".into(),
                std::env::join_paths(entries)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        let using_golden = name.starts_with("get_go_") && go.is_none();
        if let Some(bin) = go {
            go_source::configure(&mut script, &files, bin)?;
        } else if using_golden {
            script.env.insert("RSCUE_GO_BIN".into(), String::new());
        }
        for (index, line) in commands.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if using_golden
                && matches!(line, "exec go run ./marshal" | "cmp stdout go_marshal.json")
            {
                continue;
            }
            let number = index + 1;
            let Some(line) = conditional_command(line)? else {
                continue;
            };
            if line.starts_with("skip ") {
                return Ok(());
            }
            script
                .command(line)
                .map_err(|err| format!("line {number}: {line}\n{err}"))?;
        }
        Ok(())
    }

    fn setup(name: &str, files: &[(String, String)]) -> Self {
        let root = tempfile::tempdir().unwrap();
        // Go makes the work directory's parent a module so a lookup never walks further up.
        std::fs::create_dir(root.path().join("cue.mod")).unwrap();
        let work = root.path().join(format!("script-{name}"));
        std::fs::create_dir(&work).unwrap();
        for (name, data) in files {
            let path = work.join(name);
            if name.ends_with('/') {
                std::fs::create_dir_all(&path).unwrap();
                continue;
            }
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, data).unwrap();
        }

        let mut env = BTreeMap::from([
            ("WORK".to_owned(), work.display().to_string()),
            (
                "CUE_CACHE_DIR".to_owned(),
                work.join(".tmp/cache").display().to_string(),
            ),
            (
                "CUE_CONFIG_DIR".to_owned(),
                work.join(".tmp/config").display().to_string(),
            ),
            (
                "CUE_LANGUAGE_VERSION".to_owned(),
                LANGUAGE_VERSION.to_owned(),
            ),
            (
                "CUE_LANGUAGE_VERSION_BUGFIX".to_owned(),
                "v0.18.99".to_owned(),
            ),
            ("CUE_REGISTRY".to_owned(), "none".to_owned()),
            ("/".to_owned(), std::path::MAIN_SEPARATOR.to_string()),
        ]);
        let mut registries = Vec::new();
        for id in registry_ids(&work) {
            let registry = MockRegistry::start();
            let dir = work.join(format!("_registry{id}"));
            let prefix = std::fs::read_to_string(work.join(format!("_registry{id}_prefix")))
                .unwrap_or_default();
            let prefix = prefix.trim();
            let location = if prefix.is_empty() {
                registry.host()
            } else {
                format!("{}/{prefix}", registry.host())
            };
            let publisher = UreqOciRegistryClient::with_environment(
                CueRegistryConfig::parse(&format!("{location}+insecure")).unwrap(),
                Environment::from_vars(env.clone()),
            );
            push_modules(&publisher, &dir);
            let auth_config = dir.join("auth.json");
            if auth_config.is_file() {
                configure_auth(&registry, &auth_config);
            }
            if work.join(format!("_registry{id}_gzip")).is_file() {
                registry.compress_responses();
            }
            env.insert(format!("CUE_REGISTRY{id}"), format!("{location}+insecure"));
            env.insert(format!("DEBUG_REGISTRY{id}_HOST"), registry.host());
            registries.push(registry);
        }
        Self {
            root,
            cwd: work.clone(),
            work,
            env,
            stdin: None,
            stdout: String::new(),
            stderr: String::new(),
            registries,
        }
    }

    fn command(&mut self, line: &str) -> Result<(), String> {
        let (negated, line) = match line.strip_prefix('!') {
            Some(rest) => (true, rest.trim_start()),
            None => (false, line),
        };
        let words = self.split(line);
        let (name, args) = words.split_first().ok_or("empty command")?;
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        match (name.as_str(), args.as_slice()) {
            ("exec", ["go", "run", "./marshal"]) => self.go(&["run", "./marshal"]),
            ("go", ["get", module]) => self.go(&["get", module]),
            ("go", ["mod", "tidy"]) => self.go(&["mod", "tidy"]),
            ("exec", [program @ ("cue" | "git" | "cue_stdinpipe"), rest @ ..]) => {
                self.exec(program, rest, negated)
            }
            ("stdin", [file]) if !negated => {
                self.stdin = Some(self.contents(file)?);
                Ok(())
            }
            ("cmp", [a, b]) => self.compare(a, b, false, negated),
            ("cmpenv", [a, b]) => self.compare(a, b, true, negated),
            ("env", assignments) => {
                for assignment in assignments {
                    let (key, value) = assignment.split_once('=').ok_or("env needs KEY=VALUE")?;
                    self.env.insert(key.to_owned(), value.to_owned());
                }
                Ok(())
            }
            ("env-fill", paths) => {
                for path in paths {
                    let path = self.path(path);
                    let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
                    std::fs::write(&path, self.expand(&text).as_bytes())
                        .map_err(|e| e.to_string())?;
                }
                Ok(())
            }
            ("env-read", [key, path]) if !negated => {
                let text = std::fs::read_to_string(self.path(path)).map_err(|e| e.to_string())?;
                let value = text.strip_suffix('\n').unwrap_or(&text);
                self.env.insert((*key).to_owned(), value.to_owned());
                Ok(())
            }
            ("oauthregistry", [mode]) if !negated => {
                let registry = MockRegistry::start();
                match *mode {
                    "device-code-not-found" => {
                        registry.reject_device_authorization("404 Not Found")
                    }
                    "device-code-method-not-allowed" => {
                        registry.reject_device_authorization("405 Method Not Allowed")
                    }
                    // The token fixture must complete without contacting the device endpoint.
                    "device-code-expired" => {
                        registry.reject_device_authorization("400 Bad Request")
                    }
                    _ => return Err(format!("unknown oauthregistry mode {mode}")),
                }
                self.env.insert(
                    "CUE_REGISTRY".into(),
                    format!("{}+insecure", registry.host()),
                );
                self.registries.push(registry);
                Ok(())
            }
            ("memregistry", [options @ .., key]) if !negated => self.memregistry(options, key),
            ("get-manifest", [reference, file]) if !negated => self.get_manifest(reference, file),
            #[cfg(unix)]
            ("symlink", [link, "->", target]) if !negated => {
                std::os::unix::fs::symlink(target, self.path(link))
                    .map_err(|e| format!("symlink {link} -> {target}: {e}"))
            }
            ("cd", [dir]) => {
                self.cwd = self.path(dir);
                Ok(())
            }
            ("cp", [stream @ ("stdout" | "stderr"), to]) => {
                std::fs::write(self.path(to), self.contents(stream)?)
                    .map_err(|e| format!("cp {stream} {to}: {e}"))
            }
            ("cp", [from, to]) => {
                let source = self.path(from);
                let mut destination = self.path(to);
                if destination.is_dir() {
                    destination.push(source.file_name().ok_or("cp expects a source file name")?);
                }
                std::fs::copy(source, destination)
                    .map(|_| ())
                    .map_err(|e| format!("cp {from} {to}: {e}"))
            }
            ("mv", [from, to]) if !negated => {
                std::fs::rename(self.path(from), self.path(to))
                    .map_err(|e| format!("mv {from} {to}: {e}"))
            }
            #[cfg(unix)]
            ("chmod", [mode, path]) => {
                use std::os::unix::fs::PermissionsExt;

                let permissions = u32::from_str_radix(mode, 8).map_err(|e| e.to_string())?;
                std::fs::set_permissions(
                    self.path(path),
                    std::fs::Permissions::from_mode(permissions),
                )
                .map_err(|e| format!("chmod {mode} {path}: {e}"))
            }
            ("exists", paths) => {
                for path in paths {
                    if self.path(path).exists() == negated {
                        return Err(format!("{path}: exists is {}", !negated));
                    }
                }
                Ok(())
            }
            ("rm", paths) => {
                for path in paths {
                    let path = self.path(path);
                    // Go testscript makes read-only cache entries writable before removing them.
                    rscue_loader::remove_cache_dir(&path)
                        .map_err(|e| format!("rm {}: {e}", path.display()))?;
                }
                Ok(())
            }
            ("mkdir", paths) => {
                for path in paths {
                    std::fs::create_dir_all(self.path(path)).map_err(|e| e.to_string())?;
                }
                Ok(())
            }
            ("stdout" | "stderr" | "grep", mut args) => {
                let count = if let [first, rest @ ..] = args
                    && let Some(n) = first.strip_prefix("-count=")
                {
                    args = rest;
                    Some(n.parse::<usize>().map_err(|e| e.to_string())?)
                } else {
                    None
                };
                let [pattern, rest @ ..] = args else {
                    return Err(format!("missing {name} pattern"));
                };
                let output = match (name.as_str(), rest) {
                    ("stdout", []) => self.stdout.clone(),
                    ("stderr", []) => self.stderr.clone(),
                    ("grep", [file]) => self.contents(file)?,
                    _ => return Err(format!("bad {name} arguments")),
                };
                let quoted = pattern.strip_prefix(r"\Q").map(regex::escape);
                let pattern = quoted.as_deref().unwrap_or(pattern);
                // Go treats a trailing opening brace as a literal. The Rust
                // regex parser expects a repetition count after it.
                let regex = Regex::new(&format!("(?m){pattern}"))
                    .or_else(|err| {
                        let prefix = pattern.strip_suffix('{').ok_or(err)?;
                        Regex::new(&format!(r"(?m){prefix}\{{"))
                    })
                    .map_err(|e| e.to_string())?;
                if let Some(count) = count {
                    let found = regex.find_iter(&output).count();
                    if (found == count) == negated {
                        return Err(format!("{name} count for {pattern:?} is {found}: {output}"));
                    }
                } else if regex.is_match(&output) == negated {
                    return Err(format!(
                        "{name} match for {pattern:?} is {negated}:\n{output}"
                    ));
                }
                Ok(())
            }
            ("find-files", paths) => {
                self.stdout = paths
                    .iter()
                    .flat_map(|path| files_under(&self.path(path)))
                    .map(|file| {
                        let rel = file.strip_prefix(&self.work).unwrap();
                        format!("{}\n", rel.to_string_lossy().replace('\\', "/"))
                    })
                    .collect();
                Ok(())
            }
            _ => Err(format!("unsupported command {name:?}")),
        }
    }

    fn go(&mut self, args: &[&str]) -> Result<(), String> {
        let bin = self
            .env
            .get("RSCUE_GO_BIN")
            .filter(|s| !s.is_empty())
            .ok_or("missing Go toolchain")?
            .clone();
        self.exec(&bin, args, false)
    }

    fn exec(&mut self, program: &str, args: &[&str], negated: bool) -> Result<(), String> {
        let executable = if matches!(program, "cue" | "cue_stdinpipe") {
            env!("CARGO_BIN_EXE_rscue")
        } else {
            program
        };
        let mut child = Command::new(executable);
        let mut _writer = None;
        if program == "cue_stdinpipe" {
            let (reader, writer) = std::io::pipe().map_err(|e| e.to_string())?;
            _writer = Some(writer);
            child.stdin(reader);
        }
        if let Some(data) = self.stdin.take() {
            let input = self.root.path().join("stdin");
            std::fs::write(&input, data).map_err(|e| e.to_string())?;
            child.stdin(std::fs::File::open(input).map_err(|e| e.to_string())?);
        }
        child.args(args);
        let output = child
            .current_dir(&self.cwd)
            .env_clear()
            .envs(std::env::vars().filter(|(key, _)| key == "PATH" || key == "SYSTEMROOT"))
            .env("HOME", self.work.join(".tmp/home"))
            .envs(&self.env)
            .output()
            .map_err(|e| e.to_string())?;
        self.stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        self.stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        if output.status.success() == negated {
            return Err(format!(
                "exit status {:?}\nstdout:\n{}\nstderr:\n{}",
                output.status.code(),
                self.stdout,
                self.stderr
            ));
        }
        Ok(())
    }

    fn memregistry(&mut self, options: &[&str], key: &str) -> Result<(), String> {
        const USAGE: &str =
            "usage: memregistry [-auth=username:password] [-error=CODE[:message]] env-var";
        if key.starts_with('-') {
            return Err(USAGE.into());
        }
        let mut auth = None;
        let mut failure = None;
        for option in options {
            if let Some(value) = option.strip_prefix("-auth=") {
                auth = Some(value.split_once(':').ok_or(USAGE)?);
            } else if let Some(value) = option.strip_prefix("-error=") {
                let (code, message) = value.split_once(':').unwrap_or((value, ""));
                if code.is_empty() {
                    return Err(USAGE.into());
                }
                failure = Some((code, message));
            } else {
                return Err(USAGE.into());
            }
        }
        let registry = MockRegistry::start();
        if let Some((username, password)) = auth {
            registry.require_basic_auth(username, password);
        }
        if let Some((code, message)) = failure {
            registry.fail_oci_requests(code, message);
        }
        self.env.insert(key.to_owned(), registry.host());
        self.registries.push(registry);
        Ok(())
    }

    fn get_manifest(&self, reference: &str, file: &str) -> Result<(), String> {
        let (host, target) = reference.split_once('/').ok_or("expected an OCI reference")?;
        let (repository, tag) = target.rsplit_once(':').ok_or("expected an OCI tag")?;
        let registry = self
            .registries
            .iter()
            .find(|registry| registry.host() == host)
            .ok_or_else(|| format!("no test registry for {host}"))?;
        let bytes = registry
            .manifest_bytes(repository, tag)
            .ok_or_else(|| format!("no manifest for {reference}"))?;
        std::fs::write(self.path(file), bytes).map_err(|e| e.to_string())
    }

    fn compare(&self, got: &str, want: &str, expand: bool, negated: bool) -> Result<(), String> {
        let got = self.contents(got)?;
        let mut want = self.contents(want)?;
        if expand {
            want = self.expand(&want).into_owned();
        }
        if (got == want) == negated {
            return Err(format!("got:\n{got}\nwant:\n{want}"));
        }
        Ok(())
    }

    fn contents(&self, name: &str) -> Result<String, String> {
        match name {
            "stdout" => Ok(self.stdout.clone()),
            "stderr" => Ok(self.stderr.clone()),
            path => std::fs::read_to_string(self.path(path)).map_err(|e| format!("{path}: {e}")),
        }
    }

    fn path(&self, path: &str) -> PathBuf {
        self.cwd.join(path)
    }

    /// Expand testscript variables, using an empty string for unknown names.
    fn expand<'a>(&self, text: &'a str) -> Cow<'a, str> {
        if !text.contains('$') {
            return Cow::Borrowed(text);
        }
        static VARIABLE: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"\$(?:\{(\w+|/)\}|(\w+))").unwrap());
        VARIABLE.replace_all(text, |caps: &regex::Captures| {
            let key = caps.get(1).or(caps.get(2)).unwrap().as_str();
            self.env.get(key).map_or("", String::as_str)
        })
    }

    /// Splits a command line into words: single quotes group literally (`''` is a quote),
    /// and variables outside quotes are expanded.
    fn split(&self, line: &str) -> Vec<String> {
        let mut words = Vec::new();
        let mut word: Option<String> = None;
        let mut rest = line;
        while let Some(c) = rest.chars().next() {
            if c == '#' {
                break;
            }
            if c == '\'' {
                let body = &rest[1..];
                let mut quoted = String::new();
                let mut chars = body.char_indices().peekable();
                let mut end = body.len();
                while let Some((i, c)) = chars.next() {
                    if c == '\'' {
                        if chars.peek().is_some_and(|&(_, next)| next == '\'') {
                            quoted.push('\'');
                            chars.next();
                            continue;
                        }
                        end = i + 1;
                        break;
                    }
                    quoted.push(c);
                }
                word.get_or_insert_default().push_str(&quoted);
                rest = &body[end..];
            } else if c.is_whitespace() {
                words.extend(word.take());
                rest = &rest[c.len_utf8()..];
            } else {
                let len = rest
                    .find(|c: char| matches!(c, '\'' | '#') || c.is_whitespace())
                    .unwrap_or(rest.len());
                word.get_or_insert_default()
                    .push_str(&self.expand(&rest[..len]));
                rest = &rest[len..];
            }
        }
        words.extend(word);
        words
    }
}

fn conditional_command(mut line: &str) -> Result<Option<&str>, String> {
    while let Some(condition) = line.strip_prefix('[') {
        let (condition, command) = condition.split_once(']').ok_or("unterminated condition")?;
        let (negated, condition) = condition
            .strip_prefix('!')
            .map_or((false, condition), |condition| (true, condition));
        let matches = match condition {
            "windows" => cfg!(windows),
            "unix" => cfg!(unix),
            "short" => false,
            "exec:git" => Command::new("git").arg("--version").output().is_ok(),
            // The module ZIP writer matches Go 1.27's compress/flate output.
            "go1.27" => true,
            _ => return Err(format!("unsupported condition {condition:?}")),
        };
        if matches == negated {
            return Ok(None);
        }
        line = command.trim_start();
    }
    Ok(Some(line))
}

/// Configures auth as Go's modregistrytest does for the ported fixtures.
fn configure_auth(registry: &MockRegistry, path: &Path) {
    let data = std::fs::read(path).unwrap();
    let config: serde_json::Value = serde_json::from_slice(&data).unwrap();
    if config["useTokenServer"].as_bool().unwrap_or(false) {
        registry.require_bearer_token("ok-token-for-registrytest");
        registry.require_token_credentials(TokenCredential::RefreshToken(
            "registrytest-refresh".to_owned(),
        ));
    } else if let Some(token) = config["bearerToken"].as_str().filter(|token| !token.is_empty()) {
        registry.require_static_bearer_token(token);
    } else {
        registry.require_basic_auth(
            config["username"].as_str().unwrap_or_default(),
            config["password"].as_str().unwrap_or_default(),
        );
    }
    if let Some(allow) = config["acl"]["allow"].as_array() {
        let allowed =
            regex::RegexSet::new(allow.iter().map(|pattern| pattern.as_str().unwrap())).unwrap();
        registry.restrict_repositories(
            move |repository| allowed.is_match(repository),
            config["always401"].as_bool().unwrap_or(false),
        );
    }
}

/// The `<id>` of each `_registry<id>` directory (the plain `_registry` has an empty id).
fn registry_ids(work: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(work) else {
        return Vec::new();
    };
    let mut ids: Vec<String> = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().into_string().ok()?;
            let id = name.strip_prefix("_registry")?;
            entry.file_type().ok()?.is_dir().then(|| id.to_owned())
        })
        .collect();
    ids.sort();
    ids
}

/// Publishes each `<path with _ for />_<version>` module directory like Go's `modregistrytest`.
fn push_modules(publisher: &UreqOciRegistryClient, dir: &Path) {
    static MODULE_LINE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?m)^module:\s*"([^"]+)""#).unwrap());
    for entry in std::fs::read_dir(dir).unwrap() {
        let module_dir = entry.unwrap().path();
        if !module_dir.is_dir() {
            continue;
        }
        let module_file = std::fs::read_to_string(module_dir.join("cue.mod/module.cue"))
            .unwrap_or_else(|error| panic!("reading module.cue in {}: {error}", module_dir.display()));
        let module = &MODULE_LINE.captures(&module_file).unwrap()[1];
        let base = module.split_once('@').map_or(module, |(base, _)| base);
        let dir_name = module_dir.file_name().unwrap().to_string_lossy();
        let version = dir_name
            .strip_prefix(&format!("{}_", base.replace('/', "_")))
            .unwrap_or_else(|| panic!("{dir_name} does not match module {module}"));
        let version = module::new_version(module, version).unwrap();
        let mut zip = Vec::new();
        modzip::create_from_dir(&mut zip, &OsFileSystem, &module_dir)
            .unwrap_or_else(|error| panic!("creating archive for {version}: {error}"));
        publish::put_module(publisher, &version, &zip, None)
            .unwrap_or_else(|error| panic!("seeding {version}: {error}"));
    }
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}
