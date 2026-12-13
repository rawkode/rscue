//! Execute tasks from explicitly selected, trusted CUE workflows. There are no
//! process or filesystem operations in the evaluator's tool package imports.
mod http;
mod local;
mod packages;
mod plan;
mod process;
mod serve;

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::thread;

use rscue_core::{
    FieldInfo, MaterializedStruct, MaterializedValue as Value, OsFileSystem, Severity, Span,
    ValueKind, ValueView,
};
use rscue_evaluator::{CompiledSchema, CueEvaluator, EvalOptions, TagBinding};

use self::plan::{Path, Plan, Task, lookup};
use self::process::Process;
use super::mod_common::plain;
use super::sources::Sources;
use crate::args::CmdArgs;
use crate::diag::collect_value_diagnostics;
use crate::error::CliError;
use crate::target::classify_inputs;
use crate::traits::{CliCommand, CliContext};

pub struct CmdCommand(pub CmdArgs);
type Environment = Option<BTreeMap<OsString, OsString>>;
type Updates = Vec<(String, Value)>;

impl CliCommand for CmdCommand {
    fn name(&self) -> &'static str {
        "cmd"
    }
    fn execute(&self, ctx: &mut CliContext<'_>) -> Result<i32, CliError> {
        let args = &self.0;
        if std::env::var("CUE_EXPERIMENT").is_ok_and(|s| {
            s.split(',')
                .any(|item| matches!(item.trim(), "cmdreferencepkg=0" | "cmdreferencepkg=false"))
        }) {
            return Err(plain(
                "cannot disable stable experiment \"cmdreferencepkg\"",
            ));
        }
        let classified = classify_inputs(&ctx.work_dir, &args.inputs, &OsFileSystem);
        let mut sources = Sources::load(
            ctx,
            &classified.cue_targets,
            EvalOptions {
                tags: args.inject.iter().map(|s| TagBinding::parse(s)).collect(),
                inject_vars: args.inject_vars,
                include_tools: true,
                all_definitions: true,
                check_unused: true,
                fallback_language_version: args.language_version.clone(),
                ..Default::default()
            },
        )?;
        let root = packages::merge(ctx, &mut sources, &classified.data_files)?;
        let command = vec!["command".into(), args.name.clone()];
        let plan = Plan::read(&sources, root);
        if !plan.has_command(&command[..1]) {
            return Err(plain(format!(
                "could not find command {:?}\nEnsure custom commands are defined in a \"_tool.cue\" file.\nRun 'cue help cmd' to list available custom commands.",
                args.name
            )));
        }
        let schema = CueEvaluator::new().compile_schema(
            &sources.graph,
            &mut sources.map,
            &OsFileSystem,
            &sources.options,
        )?;
        if schema
            .diagnostics()
            .iter()
            .any(|d| d.severity == Severity::Error)
        {
            if let [diag] = schema.diagnostics()
                && let Some(name) = diag
                    .message
                    .strip_prefix("reference '")
                    .and_then(|s| s.strip_suffix("' not found"))
                && let Some(path) = plan.path_at(diag.span)
            {
                return Err(plain(format!(
                    "{path}: reference {name:?} not found:\n    {}",
                    position(ctx, &sources, diag.span)
                )));
            }
            ctx.emit_diagnostics(schema.diagnostics(), &sources.map)?;
            return Err(CliError::Reported {
                count: schema.diagnostics().len(),
            });
        }
        Workflow {
            schema: &schema,
            plan: &plan,
            sources: &sources,
        }
        .run(ctx, &command, None)?;
        ctx.stdout.flush()?;
        ctx.stderr.flush()?;
        Ok(0)
    }
}

struct Workflow<'a> {
    schema: &'a CompiledSchema<'a>,
    plan: &'a Plan,
    sources: &'a Sources,
}

impl Workflow<'_> {
    fn run(
        &self,
        ctx: &mut CliContext<'_>,
        command: &[String],
        request: Option<Value>,
    ) -> Result<rscue_evaluator::EvaluatedValue, CliError> {
        let Self {
            schema,
            plan,
            sources,
        } = *self;
        let mut results = Value::Struct(MaterializedStruct::new());
        let mut completed = HashSet::<Path>::new();
        if let Some(request) = request {
            put(&mut results, command, vec![("request".into(), request)])?;
            completed.insert(command.to_owned());
        }
        let debug = std::env::var("CUE_DEBUG")
            .is_ok_and(|s| s.split(',').any(|part| part == "toolsflow=1"));
        let mut environment = None;
        loop {
            let value = schema.with_session(|session| session.validate(&results, Span::dummy()))?;
            let tasks = plan.tasks(schema, &value, command);
            let selected = lookup(&value, command);
            if selected.is_none() && completed.is_empty() {
                return Err(plain(format!(
                    "could not find command {:?}",
                    command.last().unwrap()
                )));
            }
            if debug {
                ctx.stderr
                    .write_bytes(plan::diagram(&tasks, &completed).as_bytes())?;
            }
            if completed.is_empty() {
                if tasks.iter().any(|t| t.kind == "tool/http.Serve") {
                    serve::listen(ctx, self, &tasks)?;
                    return Ok(value);
                }
                // Validate ordinary package fields before executing tool effects.
                for (name, field) in fields(&value).filter(|(n, _)| n != "command") {
                    if let Some(error) = field.bottom_info().filter(|e| !e.kind.is_incomplete()) {
                        return Err(plain(format!("{name}: {}", reason(&error.message))));
                    }
                }
            }
            if tasks.is_empty() && completed.is_empty() {
                let mut message = format!("{}: no tasks found", command.join("."));
                if let Some(selected) = selected {
                    let diagnostics = collect_value_diagnostics(selected, true);
                    for diag in diagnostics
                        .hard_errors
                        .iter()
                        .chain(&diagnostics.incomplete_errors)
                    {
                        message.push_str(&format!(
                            "\n{}.{}",
                            command.join("."),
                            reason(&diag.message)
                        ));
                    }
                }
                return Err(plain(message));
            }
            let pending: Vec<_> = tasks
                .iter()
                .filter(|t| !completed.contains(&t.path))
                .collect();
            if pending.is_empty() {
                if let Some(selected) = selected
                    && let Some(err) = collect_value_diagnostics(selected, false)
                        .hard_errors
                        .first()
                {
                    return Err(plain(format!("{}.{}", command.join("."), err.message)));
                }
                return Ok(value);
            }
            let mut jobs = Vec::new();
            let mut blocked = None;
            let mut progress = false;
            let ready: Vec<_> = pending
                .iter()
                .copied()
                .filter(|task| task.deps.iter().all(|p| completed.contains(p)))
                .collect();
            for task in ready {
                let path = task.path.join(".");
                let input = Input(task.value);
                if task.kind == "tool/exec.Run" {
                    match Process::prepare(input, &ctx.work_dir, &environment) {
                        Ok(job) => jobs.push((task, job)),
                        Err(e) => {
                            blocked.get_or_insert_with(|| plain(format!("{path}: {}", reason(&e))));
                        }
                    }
                    continue;
                }
                let updates = match local::execute(ctx, task, &mut environment) {
                    Ok(updates) => updates,
                    Err(e) if e.contains("non-concrete value") => {
                        blocked.get_or_insert_with(|| plain(format!("{path}.{}", reason(&e))));
                        continue;
                    }
                    Err(e) if e.starts_with("failed to create directory") => {
                        let loc = plan
                            .location(&task.path)
                            .map(|span| position(ctx, sources, span))
                            .unwrap_or_default();
                        return Err(plain(format!("{path}: {e}:\n    {loc}")));
                    }
                    Err(e) => return Err(task_error(&path, reason(&e))),
                };
                put(&mut results, &task.path, updates)?;
                progress = true;
                completed.insert(task.path.clone());
            }
            // Independent subprocesses must be able to rendezvous. Bound the
            // number of workers irrespective of the number of generated tasks.
            let mut jobs = jobs.into_iter().peekable();
            while jobs.peek().is_some() {
                let completed_jobs = thread::scope(|scope| {
                    let mut handles = vec![];
                    for (task, process) in jobs.by_ref().take(32) {
                        let worker =
                            thread::Builder::new().spawn_scoped(scope, move || process.run())?;
                        handles.push((task, worker));
                    }
                    handles
                        .into_iter()
                        .map(|(task, handle)| {
                            let out = handle.join().map_err(|_| plain("task worker failed"))?;
                            Ok((task, out))
                        })
                        .collect::<Result<Vec<_>, CliError>>()
                })?;
                for (task, out) in completed_jobs {
                    let updates = out.write(ctx, &task.path.join("."))?;
                    put(&mut results, &task.path, updates)?;
                    completed.insert(task.path.clone());
                    progress = true;
                }
            }
            if !progress {
                if let Some(error) = blocked {
                    return Err(error);
                }
                return Err(cycle(ctx, sources, plan, &pending, &completed));
            }
        }
    }
}
fn cycle(
    ctx: &CliContext,
    sources: &Sources,
    plan: &Plan,
    pending: &[&Task<'_>],
    done: &HashSet<Path>,
) -> CliError {
    let mut seen = Vec::new();
    let mut path = &pending[0].path;
    while !seen.contains(&path) {
        seen.push(path);
        let Some(next) = pending
            .iter()
            .find(|t| &t.path == path)
            .and_then(|t| t.deps.iter().find(|p| !done.contains(*p)))
        else {
            break;
        };
        path = next;
    }
    if let Some(i) = seen.iter().position(|p| *p == path) {
        seen.drain(..i);
    }
    if let Some(task) = pending
        .iter()
        .rev()
        .find(|t| seen.contains(&&t.path) && t.value.lookup_field("$after").is_some())
    {
        return plain(format!("{}.$after: structural cycle", task.path.join(".")));
    }
    let mut locations = seen
        .iter()
        .filter_map(|p| plan.location(p))
        .map(|s| position(ctx, sources, s))
        .collect::<Vec<_>>();
    locations.sort();
    locations.dedup();
    seen.push(path);
    let chain = seen
        .iter()
        .map(|p| p.join("."))
        .collect::<Vec<_>>()
        .join(" refers to\n\ttask ");
    plain(format!(
        "cyclic task dependency:\n\ttask {chain}:\n    {}",
        locations.join("\n    ")
    ))
}

fn position(ctx: &CliContext<'_>, sources: &Sources, span: Span) -> String {
    let (line, col) =
        rscue_loader::syntax::line_column(sources.text(span.file), span.start as usize);
    let path = sources
        .graph
        .packages
        .iter()
        .flat_map(|p| &p.files)
        .find(|f| f.file_id == span.file)
        .map(|f| super::rewrite::display_path(&f.path, &ctx.work_dir))
        .unwrap_or_default();
    let prefix = if path.starts_with(['.', '/']) {
        ""
    } else {
        "./"
    };
    format!("{prefix}{path}:{line}:{col}")
}

fn reason(message: &str) -> String {
    if let Some((prefix, name)) = message.split_once("undefined symbol '")
        && let Some((name, _)) = name.split_once("' in package '")
    {
        format!("{prefix}undefined field: {name}")
    } else if let Some((prefix, name)) = message.split_once("undefined field '") {
        format!("{prefix}undefined field: {}", name.trim_end_matches('\''))
    } else if let Some(detail) = message.strip_suffix(" in json.Marshal") {
        format!("error in call to encoding/json.Marshal: {detail}")
    } else {
        message.to_owned()
    }
}

// Results are data, never interpolated into source. Preserve arbitrary output
// bytes, quotes, and backslashes across re-evaluation.
fn put(mut parent: &mut Value, path: &[String], updates: Updates) -> Result<(), CliError> {
    if updates.is_empty() {
        return Ok(());
    }
    for key in path {
        let Value::Struct(st) = parent else {
            return Err(plain("invalid task result path"));
        };
        parent = &mut st
            .fields
            .entry(key.clone())
            .or_insert_with(|| {
                (
                    FieldInfo::regular(key.clone()),
                    Value::Struct(MaterializedStruct::new()),
                )
            })
            .1;
    }
    let Value::Struct(st) = parent else {
        return Err(plain("invalid task result"));
    };
    for (key, value) in updates {
        st.fields
            .insert(key.clone(), (FieldInfo::regular(key), value));
    }
    Ok(())
}

fn task_error(path: &str, msg: String) -> CliError {
    plain(format!("{path}: task failed: {msg}"))
}

fn fields(value: &dyn ValueView) -> impl Iterator<Item = (String, &dyn ValueView)> {
    (0..value.struct_len()).filter_map(|i| {
        let (info, value) = value.struct_field_ref(i)?;
        (!info.is_hidden && !info.is_definition && !info.is_optional && !info.is_required)
            .then(|| (info.label.clone(), value))
    })
}

fn resolved(v: &dyn ValueView) -> &dyn ValueView {
    v.default_view().unwrap_or(v)
}

fn fail(value: &dyn ValueView, expected: &str) -> String {
    value.bottom_info().map_or_else(
        || {
            format!(
                "non-concrete value {} in {expected} argument",
                if value.kind() == ValueKind::Disjunction
                    && (0..value.disjunction_len()).all(|i| value
                        .disjunction_variant(i)
                        .is_some_and(|(_, v)| v.kind() == ValueKind::String))
                {
                    "string".to_owned()
                } else {
                    format!("{:?}", value.kind()).to_lowercase()
                }
            )
        },
        |e| e.message.into_owned(),
    )
}

fn string(v: &dyn ValueView) -> Result<&str, String> {
    resolved(v).as_str().ok_or_else(|| fail(v, "string"))
}

fn bytes(v: &dyn ValueView) -> Result<&[u8], String> {
    let v = resolved(v);
    v.as_bytes()
        .or_else(|| v.as_str().map(str::as_bytes))
        .ok_or_else(|| fail(v, "bytes"))
}

fn strings(v: &dyn ValueView) -> Result<Vec<&str>, String> {
    if v.kind() != ValueKind::List || v.list_is_open() {
        return Err(fail(v, "list"));
    }
    (0..v.list_len())
        .map(|i| string(v.list_elem(i).expect("valid list element")))
        .collect()
}

#[derive(Clone, Copy)]
struct Input<'a>(&'a dyn ValueView);
impl<'a> Input<'a> {
    fn optional(self, key: &str) -> Result<Option<&'a dyn ValueView>, String> {
        let value = fields(self.0).find_map(|(k, v)| (k == key).then(|| resolved(v)));
        if let Some(v) = value
            && v.is_bottom()
        {
            return Err(format!("{key}: {}", fail(v, key)));
        }
        Ok(value)
    }
    fn get(self, key: &str) -> Result<&'a dyn ValueView, String> {
        self.optional(key)?
            .ok_or_else(|| format!("missing argument {key}"))
    }
    fn text(self, key: &str) -> Result<&'a str, String> {
        string(self.get(key)?).map_err(|e| format!("{key}: {e}"))
    }
    fn boolean(self, key: &str, fallback: bool) -> Result<bool, String> {
        self.optional(key)?
            .map_or(Ok(fallback), |v| v.as_bool().ok_or_else(|| fail(v, "bool")))
    }
    fn blob(self, key: &str, data: Vec<u8>) -> Result<Value, String> {
        if self.get(key)?.kind() == ValueKind::String {
            String::from_utf8(data)
                .map(Value::string)
                .map_err(|e| e.to_string())
        } else {
            Ok(Value::bytes(data))
        }
    }
}
