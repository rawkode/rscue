//! Read-only symbol services use parsed declarations and lexical paths, so
//! strings, comments, and shadowed field names are not treated as references.
use rscue_core::{FileId, Span, VecDiagnosticSink};
use rscue_parser::{
    LexerConfig, TokenKind,
    format::{Options, format_source},
    tokenize_all,
};
use rscue_stdlib::{DefaultStdlibRegistry, StdlibRegistry};
use serde_json::{Value, json};
use std::collections::BTreeMap;

use super::document::{Document, Path, Position, Symbol, contains};
use super::workspace::Workspace;

pub(super) const METHODS: &[&str] = &[
    "textDocument/hover",
    "textDocument/definition",
    "textDocument/references",
    "textDocument/completion",
    "textDocument/formatting",
    "textDocument/documentSymbol",
    "textDocument/prepareRename",
    "textDocument/rename",
    "workspace/symbol",
];

fn location(uri: &str, doc: &Document, span: Span) -> Value {
    json!({"uri":uri,"range":doc.range(span)})
}

fn info(uri: &str, doc: &Document, sym: &Symbol) -> Value {
    json!({"name":sym.path.last(),"kind":sym.kind,"location":location(uri,doc,sym.selection),
        "containerName":sym.path[..sym.path.len()-1].join(".")})
}

fn resolve(ws: &Workspace, uri: &str, scope: &[String], name: &[String]) -> Option<Path> {
    let head = name.first()?;
    for n in (0..=scope.len()).rev() {
        let mut path = scope[..n].to_vec();
        path.push(head.clone());
        if ws.symbols(uri).any(|(_, _, s)| s.path == path) {
            path.extend_from_slice(&name[1..]);
            return Some(path);
        }
    }
    (head == "self").then(|| [scope, &name[1..]].concat())
}

fn target(ws: &Workspace, uri: &str, doc: &Document, offset: usize) -> Option<(Path, Span)> {
    if let Some(sym) = doc.symbols.iter().find(|s| contains(s.selection, offset)) {
        return Some((sym.path.clone(), sym.selection));
    }
    let usage = doc.uses.iter().find(|u| contains(u.span, offset))?;
    resolve(ws, uri, &usage.scope, &usage.target).map(|p| (p, usage.span))
}

fn valid_ident(name: &str) -> bool {
    let tokens = tokenize_all(
        FileId::DUMMY,
        name,
        LexerConfig::default(),
        &mut VecDiagnosticSink::new(),
    );
    !matches!(name, "" | "_" | "#")
        && tokens
            .first()
            .is_some_and(|t| t.kind == TokenKind::Ident && t.slice == name)
}

fn complete(ws: &Workspace, uri: &str, doc: &Document, offset: usize) -> Value {
    let fragment = doc.text[..offset]
        .rsplit(|c: char| !c.is_alphanumeric() && !matches!(c, '#' | '$' | '_' | '.'))
        .next()
        .unwrap_or("");
    let mut path = fragment.split('.').map(str::to_owned).collect::<Vec<_>>();
    let prefix = path.pop().unwrap_or_default();
    let mut items = BTreeMap::new();
    let mut add = |name: &str, kind: i32, detail: &str| {
        if name.starts_with(&prefix) && name != "_" {
            items
                .entry(name.to_owned())
                .or_insert_with(|| json!({"label":name,"kind":kind,"detail":detail}));
        }
    };
    let scope = doc.scope_at(offset);
    let context = resolve(ws, uri, scope, &path);
    for (_, source, sym) in ws.symbols(uri) {
        let parent = &sym.path[..sym.path.len() - 1];
        if (path.is_empty() && scope.starts_with(parent)) || context.as_deref() == Some(parent) {
            let detail = source.source(sym.span).lines().next().unwrap_or("");
            add(
                sym.path.last().unwrap(),
                if sym.kind == 5 {
                    7
                } else if sym.kind == 2 {
                    9
                } else {
                    5
                },
                detail,
            );
        }
    }
    let pkg = match path.as_slice() {
        [] => Some(""),
        [name] => doc
            .symbols
            .iter()
            .find(|s| s.path.first() == Some(name) && s.import.is_some())
            .and_then(|s| s.import.as_deref()),
        _ => None,
    };
    if let Some(name) = pkg {
        if let Some(pkg) = DefaultStdlibRegistry::shared().get_package(name) {
            for (key, member) in pkg.iter_members() {
                add(
                    key,
                    if member.as_builtin().is_some() { 3 } else { 21 },
                    name,
                );
            }
        }
        if let Some(text) = rscue_stdlib::pkg::tool::source(name) {
            for sym in Document::new(0, text.into())
                .symbols
                .iter()
                .filter(|s| s.path.len() == 1)
            {
                add(&sym.path[0], 7, name);
            }
        }
    }
    if path.is_empty() {
        for key in [
            "string", "bytes", "int", "float", "number", "bool", "true", "false", "null", "for",
            "if", "in", "let", "self", "package", "import",
        ] {
            add(key, 14, "CUE");
        }
    }
    json!({"isIncomplete":false,"items":items.into_values().collect::<Vec<_>>()})
}

pub(super) fn request(ws: &Workspace, method: &str, p: &Value) -> Result<Value, &'static str> {
    if method == "workspace/symbol" {
        let query = p["query"].as_str().unwrap_or("").to_lowercase();
        let mut symbols = Vec::new();
        for (uri, doc) in &ws.docs {
            for sym in &doc.symbols {
                if sym.path.join(".").to_lowercase().contains(&query) {
                    symbols.push(info(uri, doc, sym));
                }
            }
        }
        return Ok(Value::Array(symbols));
    }
    let uri = p["textDocument"]["uri"]
        .as_str()
        .ok_or("missing textDocument.uri")?;
    let doc = ws.docs.get(uri).ok_or("document is not open")?;
    if method == "textDocument/documentSymbol" {
        return Ok(Value::Array(
            doc.symbols.iter().map(|sym| info(uri, doc, sym)).collect(),
        ));
    }
    if method == "textDocument/formatting" {
        let Ok(mut formatted) = format_source(&doc.text, Options::default()) else {
            return Ok(json!([]));
        };
        if doc.text.contains("\r\n") {
            formatted = formatted.replace("\r\n", "\n").replace('\n', "\r\n");
        }
        return Ok(if doc.text == formatted {
            json!([])
        } else {
            json!([{"range":doc.range_at(0,doc.text.len()),"newText":formatted}])
        });
    }
    let pos: Position =
        serde_json::from_value(p["position"].clone()).map_err(|_| "invalid position")?;
    let offset = doc.offset(pos).ok_or("invalid UTF-16 position")?;
    if method == "textDocument/completion" {
        return Ok(complete(ws, uri, doc, offset));
    }
    let Some((path, span)) = target(ws, uri, doc, offset) else {
        return Ok(Value::Null);
    };
    let declarations = ws
        .symbols(uri)
        .filter(|(_, _, s)| s.path == path)
        .collect::<Vec<_>>();
    if declarations.is_empty() {
        return Ok(Value::Null);
    }
    if method == "textDocument/definition" {
        return Ok(Value::Array(
            declarations
                .into_iter()
                .map(|(u, d, s)| location(u, d, s.selection))
                .collect(),
        ));
    }
    if method == "textDocument/hover" {
        let values = declarations
            .into_iter()
            .map(|(_, d, s)| {
                let text = d.source(s.span);
                let text = &text[..text.floor_char_boundary(text.len().min(4096))];
                json!({"language":"cue","value":text})
            })
            .collect::<Vec<_>>();
        return Ok(json!({"contents":values,"range":doc.range(span)}));
    }
    let local = declarations.iter().any(|(_, _, s)| s.file_local);
    let rename = method != "textDocument/references";
    if rename
        && declarations
            .iter()
            .any(|(_, d, s)| s.import.is_some() || d.source(s.selection) != s.path.last().unwrap())
    {
        return Ok(Value::Null);
    }
    if method == "textDocument/prepareRename" {
        return Ok(json!(doc.range(span)));
    }
    let old = path.last().unwrap();
    let mut edits = BTreeMap::<&str, Vec<Value>>::new();
    let mut references = vec![];
    let new_name = p["newName"].as_str().unwrap_or("");
    if rename {
        if !valid_ident(new_name)
            || old.starts_with('#') != new_name.starts_with('#')
            || old.starts_with('_') != new_name.starts_with('_')
        {
            return Err("expected an identifier of the same label kind");
        }
        let mut renamed = path.clone();
        *renamed.last_mut().unwrap() = new_name.to_owned();
        if renamed != path && ws.symbols(uri).any(|(_, _, s)| s.path == renamed) {
            return Err("identifier already declared");
        }
    }
    let mut record = |u, d: &Document, at: Span| -> Result<(), &'static str> {
        if rename {
            if d.source(at) != old {
                return Err("cannot rename quoted or dynamic references");
            }
            edits
                .entry(u)
                .or_default()
                .push(json!({"range":d.range(at),"newText":new_name}));
        } else {
            references.push(location(u, d, at));
        }
        Ok(())
    };
    if rename || p["context"]["includeDeclaration"] == true {
        for (u, d, s) in declarations {
            record(u, d, s.selection)?;
        }
    }
    for (u, source) in &ws.docs {
        if !ws.same_package(u, uri) || (u != uri && local) {
            continue;
        }
        for reference in &source.uses {
            if reference.target.last() == Some(old)
                && resolve(ws, u, &reference.scope, &reference.target).as_deref() == Some(&path)
            {
                record(u.as_str(), source, reference.span)?;
            }
        }
    }
    Ok(if rename {
        json!({"changes":edits})
    } else {
        Value::Array(references)
    })
}
