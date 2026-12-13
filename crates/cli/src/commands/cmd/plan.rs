//! Record lexical references once. Evaluation gives us concrete input values
//! but loses the reference that caused a dependency, in particular $after.
use std::collections::{HashMap, HashSet};

use rscue_core::{Span, ValueView, VecDiagnosticSink};
use rscue_parser::{
    self as ast, AstArena, AstVisitor, Expr, ExprId, FieldId, FieldLabelKind, Selector, visit,
};

use super::{CompiledSchema, Sources, fields, resolved};

pub(super) type Path = Vec<String>;

#[derive(Default)]
pub(super) struct Plan {
    declared: HashMap<Path, Span>,
    tools: HashSet<Path>,
    references: Vec<(Path, Path)>,
}

impl Plan {
    pub fn read(sources: &Sources, root: usize) -> Self {
        let mut plan = Self::default();
        for file in &sources.graph.packages[root].files {
            let (tree, arena) = ast::parse_file(
                file.file_id,
                sources.text(file.file_id),
                &mut VecDiagnosticSink::new(),
            );
            Visitor {
                plan: &mut plan,
                prefix: vec![],
                tool: file
                    .path
                    .as_os_str()
                    .as_encoded_bytes()
                    .ends_with(b"_tool.cue"),
            }
            .visit_file(&arena, &tree);
        }
        plan
    }

    pub fn has_command(&self, path: &[String]) -> bool {
        self.tools.contains(path)
    }

    pub fn path_at(&self, span: Span) -> Option<String> {
        self.declared
            .iter()
            .filter(|(_, decl)| decl.file == span.file && decl.start <= span.start)
            .max_by_key(|(_, decl)| decl.start)
            .map(|(path, _)| path.join("."))
    }

    pub fn location(&self, path: &[String]) -> Option<Span> {
        self.declared.get(path).copied()
    }

    fn resolve(&self, from: &[String], reference: &[String]) -> Option<Path> {
        let mut base = from.to_vec();
        base.pop();
        loop {
            base.push(reference[0].clone());
            if self.declared.contains_key(&base) {
                base.extend_from_slice(&reference[1..]);
                return Some(base);
            }
            base.pop();
            base.pop()?;
        }
    }

    /// Rebuild the active set after each batch. A comprehension can introduce
    /// new tasks or remove a conditional task as inputs become concrete.
    pub fn tasks<'a>(
        &self,
        schema: &CompiledSchema<'_>,
        root: &'a dyn ValueView,
        command: &[String],
    ) -> Vec<Task<'a>> {
        let mut tasks = Vec::new();
        for (key, child) in fields(root) {
            discover(schema, &mut vec![key], child, &mut tasks);
        }
        let mut todo: Vec<_> = tasks
            .iter()
            .enumerate()
            .filter(|(_, t)| t.path.starts_with(command))
            .map(|(i, _)| i)
            .collect();
        let mut seen = HashSet::new();
        while let Some(i) = todo.pop() {
            if !seen.insert(i) {
                continue;
            }
            let mut refs = vec![tasks[i].path.clone()];
            let mut visited = HashSet::new();
            let mut deps = Vec::new();
            while let Some(at) = refs.pop() {
                if !visited.insert(at.clone()) {
                    continue;
                }
                for (from, reference) in &self.references {
                    if !from.starts_with(&at) {
                        continue;
                    }
                    let Some(target) = self.resolve(from, reference) else {
                        continue;
                    };
                    let after = from.iter().any(|p| p == "$after");
                    if after && lookup(root, from).is_none() {
                        continue;
                    }
                    let mut matched = false;
                    for (j, other) in tasks.iter().enumerate() {
                        let direct = target.starts_with(&other.path);
                        if !direct && !other.path.starts_with(&target) {
                            continue;
                        }
                        matched = true;
                        if i == j {
                            continue;
                        }
                        // Concrete sibling inputs do not imply ordering. This
                        // allows two tasks to use each other's input values.
                        if direct
                            && !after
                            && target.len() > other.path.len()
                            && !other.output(&target[other.path.len()])
                            && lookup(root, &target).is_some_and(ValueView::is_concrete)
                        {
                            continue;
                        }
                        if !deps.contains(&other.path) {
                            deps.push(other.path.clone());
                            todo.push(j);
                        }
                    }
                    if !matched {
                        // e.g. let v = action.stdout; print: {text: v}
                        let mut prefix = target;
                        while !prefix.is_empty() && !self.declared.contains_key(&prefix) {
                            prefix.pop();
                        }
                        if !prefix.is_empty() {
                            refs.push(prefix);
                        }
                    }
                }
            }
            if let Some(after) = tasks[i].value.lookup_field("$after") {
                // In a comprehension the effective $after can be different
                // for each iteration. Resolve it on the evaluated value.
                let mut refs = Vec::new();
                after_tasks(schema, after, &mut refs);
                for reference in refs {
                    // A value comparison may order tasks inside this command,
                    // but must never introduce an external task on its own.
                    let matches = |j: &usize| {
                        i != *j
                            && tasks[*j].path.starts_with(command)
                            && same_task(reference, tasks[*j].value)
                    };
                    let mut found = (0..tasks.len()).filter(matches);
                    if let Some(j) = found.next()
                        && found.next().is_none()
                        && !deps.contains(&tasks[j].path)
                    {
                        todo.push(j);
                        deps.push(tasks[j].path.clone());
                    }
                }
            }
            tasks[i].deps = deps;
        }
        tasks
            .into_iter()
            .enumerate()
            .filter_map(|(i, t)| seen.contains(&i).then_some(t))
            .collect()
    }
}

pub(super) fn lookup<'a>(
    mut value: &'a dyn ValueView,
    path: &[String],
) -> Option<&'a dyn ValueView> {
    for name in path {
        value = resolved(value).lookup_field(name)?;
    }
    Some(value)
}

pub(super) struct Task<'a> {
    pub path: Path,
    pub kind: &'a str,
    pub value: &'a dyn ValueView,
    pub deps: Vec<Path>,
}

impl Task<'_> {
    fn output(&self, name: &str) -> bool {
        match self.kind {
            "tool/exec.Run" => matches!(name, "stdout" | "stderr" | "success"),
            "tool/cli.Ask" => name == "response",
            "tool/file.Read" => name == "contents",
            "tool/file.Glob" => name == "files",
            "tool/file.MkdirTemp" => name == "path",
            "tool/file.RemoveAll" => name == "success",
            "tool/os.Getenv" | "tool/os.Environ" => true,
            "tool/http.Do" => name == "response",
            _ => false,
        }
    }
}

// A public $id is ordinary data. Only the _id private to the matching
// builtin package can authorize effectful dispatch. This also protects data
// decoded from a file or HTTP response after the first round of evaluation.
fn task_kind<'a>(schema: &CompiledSchema<'_>, value: &'a dyn ValueView) -> Option<&'a str> {
    let kind = value.lookup_field("$id")?.as_str()?;
    let (owner, _) = kind.rsplit_once('.')?;
    rscue_stdlib::pkg::tool::source(owner)?;
    for i in 0..value.struct_len() {
        let (info, id) = value.struct_field_ref(i)?;
        if info.is_hidden
            && info.label == "_id"
            && id.as_str() == Some(kind)
            && info
                .label_id
                .and_then(|label| schema.hidden_label_owner(label))
                == Some(owner)
        {
            return Some(kind);
        }
    }
    None
}

fn discover<'a>(
    schema: &CompiledSchema<'_>,
    path: &mut Path,
    value: &'a dyn ValueView,
    tasks: &mut Vec<Task<'a>>,
) {
    let value = resolved(value);
    if let Some(kind) = task_kind(schema, value) {
        tasks.push(Task {
            path: path.clone(),
            value,
            kind,
            deps: vec![],
        });
    } else {
        for (name, child) in fields(value) {
            if name.starts_with('$') {
                continue;
            }
            path.push(name);
            discover(schema, path, child, tasks);
            path.pop();
        }
    }
}

struct Visitor<'a> {
    plan: &'a mut Plan,
    prefix: Path,
    tool: bool,
}

impl AstVisitor for Visitor<'_> {
    fn visit_field(&mut self, arena: &AstArena, id: FieldId) {
        let field = arena.field(id);
        let n = self.prefix.len();
        for label in arena.field_labels(field.labels) {
            let name = match label.kind {
                FieldLabelKind::Ident(i) => arena.str(i.name),
                FieldLabelKind::String(s) => arena.str(s.value),
                _ => {
                    self.prefix.truncate(n);
                    return;
                }
            };
            self.prefix.push(name.to_owned());
            self.plan
                .declared
                .entry(self.prefix.clone())
                .or_insert(label.span);
            if self.tool {
                self.plan.tools.insert(self.prefix.clone());
            }
        }
        self.visit_expr(arena, field.value);
        self.prefix.truncate(n);
    }

    fn visit_let_decl(&mut self, arena: &AstArena, decl: &ast::LetDecl) {
        self.prefix.push(arena.str(decl.name.name).to_owned());
        self.plan.declared.insert(self.prefix.clone(), decl.span);
        self.visit_expr(arena, decl.value);
        self.prefix.pop();
    }

    fn visit_expr(&mut self, arena: &AstArena, id: ExprId) {
        if let Some(path) = reference(arena, id) {
            self.plan.references.push((self.prefix.clone(), path));
        } else {
            visit::walk_expr(self, arena, id);
        }
    }
}

fn reference(arena: &AstArena, id: ExprId) -> Option<Path> {
    let (base, key) = match *arena.expr(id) {
        Expr::Ident(i) => return Some(vec![arena.str(i.name).to_owned()]),
        Expr::Selector { base, sel, .. } => (
            base,
            match sel {
                Selector::Ident(i) => arena.str(i.name),
                Selector::String(s) => arena.str(s.value),
            },
        ),
        Expr::Index { base, index, .. } => {
            let Expr::String(key) = arena.expr(index) else {
                return None;
            };
            (base, arena.str(key.value))
        }
        _ => return None,
    };
    let mut path = reference(arena, base)?;
    path.push(key.to_owned());
    Some(path)
}

fn after_tasks<'a>(
    schema: &CompiledSchema<'_>,
    value: &'a dyn ValueView,
    out: &mut Vec<&'a dyn ValueView>,
) {
    if task_kind(schema, value).is_some() {
        out.push(value);
        return;
    }
    for (_, child) in fields(value) {
        after_tasks(schema, child, out);
    }
    for i in 0..value.list_len() {
        if let Some(child) = value.list_elem(i) {
            after_tasks(schema, child, out);
        }
    }
}

fn same_task(lhs: &dyn ValueView, rhs: &dyn ValueView) -> bool {
    if std::ptr::addr_eq(lhs, rhs) {
        return true;
    }
    // Freezing a selector can produce a separate node. Only match on
    // concrete inputs, and only when those inputs identify a unique task.
    let Some(kind) = lhs.lookup_field("$id").and_then(ValueView::as_str) else {
        return false;
    };
    if rhs.lookup_field("$id").and_then(ValueView::as_str) != Some(kind) {
        return false;
    }
    let mut compared = false;
    for (key, value) in fields(lhs) {
        if key.starts_with('$') || !value.is_concrete() {
            continue;
        }
        let Some(other) = rhs.lookup_field(&key) else {
            return false;
        };
        if !rscue_stdlib::helpers::cue_values_equal(value, other).unwrap_or(false) {
            return false;
        }
        compared = true;
    }
    compared
}

pub(super) fn diagram(tasks: &[Task<'_>], done: &HashSet<Path>) -> String {
    use std::fmt::Write;
    let tick = "```";
    let mut graph = format!("tools/flow task dependency graph:\n{tick}mermaid\ngraph TD\n");
    for (i, task) in tasks.iter().enumerate() {
        let state = if done.contains(&task.path) {
            "Terminated"
        } else if task.deps.iter().all(|p| done.contains(p)) {
            "Ready"
        } else {
            "Waiting"
        };
        let name = task
            .path
            .iter()
            .map(|s| crate::commands::schema::label(s))
            .collect::<Vec<_>>()
            .join(".")
            .replace('#', "#35;")
            .replace('"', "#quot;");
        writeln!(graph, "  t{i}(\"{name} [{state}]\")").unwrap();
    }
    for (i, task) in tasks.iter().enumerate() {
        for dep in &task.deps {
            if let Some(target) = tasks.iter().position(|t| t.path == *dep) {
                writeln!(graph, "  t{i}-->t{target}").unwrap();
            }
        }
    }
    writeln!(graph, "{tick}").unwrap();
    graph
}
