//! Per-connection buffers. Disk siblings are considered only inside an
//! explicitly opened workspace, and unsaved buffers always take precedence.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use rscue_core::{Diagnostic, MemoryFileSystem, Severity, SourceFile, SourceMap, Span};
use rscue_evaluator::{CueEvaluator, EvalOptions};
use rscue_loader::{cueversion, syntax};
use serde_json::{Value, json};

use super::document::{Document, Symbol};
use crate::diag::collect_value_diagnostics;

#[derive(Default)]
pub(super) struct Workspace {
    pub docs: BTreeMap<String, Document>,
    roots: Vec<PathBuf>,
    open: BTreeSet<String>,
    sent: BTreeMap<String, Value>,
}

fn file_path(uri: &str) -> Option<PathBuf> {
    let raw = uri.strip_prefix("file://")?;
    let path = percent_decode_str(raw).decode_utf8().ok()?;
    let path = PathBuf::from(&*path);
    path.is_absolute().then_some(path)
}

fn file_uri(path: &Path) -> String {
    const ESCAPE: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'/')
        .remove(b'.')
        .remove(b'-')
        .remove(b'_')
        .remove(b'~');
    format!(
        "file://{}",
        utf8_percent_encode(&path.to_string_lossy(), ESCAPE)
    )
}

pub(super) fn directory(uri: &str) -> &str {
    uri.rsplit_once('/').map_or(uri, |(d, _)| d)
}

impl Workspace {
    pub fn initialize(&mut self, params: &Value) {
        self.roots = params["workspaceFolders"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v["uri"].as_str())
            .chain(params["rootUri"].as_str())
            .filter_map(file_path)
            .filter_map(|p| p.canonicalize().ok())
            .collect();
    }

    pub fn open(&mut self, uri: &str, doc: Document) {
        self.open.insert(uri.to_owned());
        self.docs.insert(uri.to_owned(), doc);
        self.read_siblings(uri);
    }

    pub fn is_open(&self, uri: &str) -> bool {
        self.open.contains(uri)
    }

    pub fn close(&mut self, uri: &str) {
        self.open.remove(uri);
        self.docs.remove(uri);
        self.sent.remove(uri);
        if self.open.iter().any(|u| directory(u) == directory(uri)) {
            self.read_siblings(uri);
        } else {
            self.docs.retain(|u, _| directory(u) != directory(uri));
        }
    }

    pub fn read_siblings(&mut self, uri: &str) {
        let Some(path) = file_path(uri) else {
            return;
        };
        let Some(dir) = path.parent() else {
            return;
        };
        let Ok(canonical) = dir.canonicalize() else {
            return;
        };
        if !self.roots.iter().any(|root| canonical.starts_with(root)) {
            return;
        }
        let Ok(entries) = dir.read_dir() else {
            return;
        };
        self.docs
            .retain(|u, _| self.open.contains(u) || directory(u) != directory(uri));
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if !name.ends_with(".cue")
                || name.starts_with(['.', '_'])
                || name.ends_with("_tool.cue")
                || name.ends_with("_test.cue")
            {
                continue;
            }
            let key = file_uri(&path);
            if self
                .open
                .iter()
                .any(|u| file_path(u).as_ref() == Some(&path))
            {
                continue;
            }
            if entry.file_type().is_ok_and(|ty| ty.is_file())
                && let Ok(text) = std::fs::read_to_string(path)
            {
                self.docs.insert(key, Document::new(0, text));
            }
        }
    }

    pub fn same_package(&self, a: &str, b: &str) -> bool {
        a == b
            || (directory(a) == directory(b)
                && self.docs[a].package.is_some()
                && self.docs[a].package == self.docs[b].package)
    }

    pub fn symbols<'a>(
        &'a self,
        uri: &'a str,
    ) -> impl Iterator<Item = (&'a str, &'a Document, &'a Symbol)> {
        self.docs
            .iter()
            .filter(move |(u, _)| self.same_package(u, uri))
            .flat_map(move |(u, doc)| {
                doc.symbols
                    .iter()
                    .filter(move |sym| !sym.file_local || u == uri)
                    .map(move |sym| (u.as_str(), doc, sym))
            })
    }

    /// Publish only changed diagnostics, including empty lists which clear
    /// errors. A change in one buffer can resolve a reference in another.
    pub fn publish(&mut self, uri: &str) -> Vec<Value> {
        let mut messages = vec![];
        let mut checked = BTreeSet::new();
        for key in &self.open {
            if directory(key) != directory(uri) || !checked.insert(key.clone()) {
                continue;
            }
            let group: Vec<_> = self
                .docs
                .iter()
                .filter(|(u, _)| self.same_package(key, u))
                .collect();
            let diagnostics = check(&group);
            for ((name, doc), ds) in group.into_iter().zip(diagnostics) {
                if !self.open.contains(name) {
                    continue;
                }
                checked.insert(name.clone());
                let data = json!({"uri":name,"version":doc.version,"diagnostics":ds});
                if self.sent.get(name) != Some(&data) {
                    self.sent.insert(name.clone(), data.clone());
                    messages.push(json!({"jsonrpc":"2.0","method":"textDocument/publishDiagnostics","params":data}));
                }
            }
        }
        messages
    }
}

fn diagnostic(doc: &Document, d: &Diagnostic) -> Value {
    let (start, msg) = syntax::describe(&doc.text, d);
    let end = (d.span.end as usize).max(start);
    let range = doc.range_at(start, end);
    let severity = match d.severity {
        Severity::Error => 1,
        Severity::Warning => 2,
        Severity::Note => 3,
    };
    let mut result = json!({"range":range,"severity":severity,"source":"rscue","message":msg});
    if let Some(code) = &d.code {
        result["code"] = json!(code);
    }
    result
}

fn check(group: &[(&String, &Document)]) -> Vec<Vec<Value>> {
    let mut by_file: Vec<Vec<_>> = group
        .iter()
        .map(|(_, doc)| doc.diagnostics.iter().map(|d| diagnostic(doc, d)).collect())
        .collect();
    if by_file.iter().any(|ds| !ds.is_empty()) {
        return by_file;
    }
    let fs = MemoryFileSystem::new();
    let dir = Path::new("/editor");
    let mut files = vec![];
    for (i, (_, doc)) in group.iter().enumerate() {
        let path = dir.join(format!("{i}.cue"));
        fs.add_file(&path, doc.text.as_bytes());
        files.push(path);
    }
    let paths = files.iter().map(PathBuf::as_path).collect::<Vec<_>>();
    let options = EvalOptions {
        fallback_language_version: Some(cueversion::LANGUAGE_VERSION.into()),
        ..Default::default()
    };
    // Never contact a registry, read external embeds, or execute tasks while
    // typing. Missing external module context still permits syntax services.
    let Ok(out) = CueEvaluator::new().eval_files_fs(fs, dir, &paths, &options) else {
        return by_file;
    };
    let mut ds = out.diagnostics;
    ds.extend(collect_value_diagnostics(&out.value, true).hard_errors);
    for mut d in ds {
        let index = out
            .source_map
            .get_file(d.span.file)
            .and_then(|file| files.iter().position(|p| p == Path::new(file.path())));
        let Some(i) = index.or_else(|| {
            // A unification conflict can have a synthetic span. Place it on
            // the last declaration of the conflicting field in the package.
            let path = d.message.split_once(':')?.0;
            let (i, symbol) = group.iter().enumerate().rev().find_map(|(i, (_, doc))| {
                doc.symbols
                    .iter()
                    .rev()
                    .find(|s| s.path.join(".") == path)
                    .map(|s| (i, s))
            })?;
            d.span = symbol.selection;
            Some(i)
        }) else {
            continue;
        };
        if d.span.start as usize > group[i].1.text.len() {
            d.span = Span::dummy();
        }
        let data = diagnostic(group[i].1, &d);
        if !by_file[i].contains(&data) {
            by_file[i].push(data);
        }
    }
    by_file
}
