//! File-local name checks run during lowering, including on expressions
//! in disjunctions and definitions that lazy evaluation may never reach.
use rscue_core::{DiagnosticSink, Span, StrId};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use crate::error::{E_CYCLIC_LET, E_UNUSED_BINDING, emit_error};
use crate::hir::HirArena;

#[derive(Clone, Copy, Debug)]
pub(super) enum Name {
    Local(StrId),
    Import { path: StrId, alias: Option<StrId> },
}

#[derive(Debug, Clone)]
struct Declaration {
    name: Name,
    span: Span,
    used: bool,
    dependencies: SmallVec<[(usize, Span); 1]>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct Bindings {
    pub check_unused: bool,
    by_span: FxHashMap<Span, usize>,
    entries: Vec<Declaration>,
    pub active: Option<usize>,
}

impl Bindings {
    pub fn declare(&mut self, key: Span, span: Span, name: Name) {
        self.by_span.insert(key, self.entries.len());
        self.entries.push(Declaration {
            name,
            span,
            used: false,
            dependencies: SmallVec::new(),
        });
    }

    pub fn index(&self, key: Span) -> Option<usize> {
        self.by_span.get(&key).copied()
    }

    pub fn reference(&mut self, key: Span, site: Span) {
        let Some(target) = self.index(key) else {
            // Comprehension variables have their own lexical frames.
            return;
        };
        self.entries[target].used = true;
        if let Some(source) = self.active {
            self.entries[source].dependencies.push((target, site));
        }
    }

    pub fn finish(&mut self, hir: &HirArena, diags: &mut impl DiagnosticSink) {
        if self.entries.is_empty() {
            return;
        }
        if let Some(site) = self.cycle() {
            emit_error(
                diags,
                E_CYCLIC_LET,
                site,
                "cyclic references in let clause or alias",
            );
        }
        if self.check_unused {
            for decl in self.entries.iter().filter(|e| !e.used) {
                let msg = match decl.name {
                    Name::Local(id) => format!("unreferenced alias or let clause {}", hir.str(id)),
                    Name::Import { path, alias } => {
                        let mut msg = format!("imported and not used: \"{}\"", hir.str(path));
                        if let Some(alias) = alias {
                            msg.push_str(" as ");
                            msg.push_str(hir.str(alias));
                        }
                        msg
                    }
                };
                emit_error(diags, E_UNUSED_BINDING, decl.span, msg);
            }
        }
        self.entries.clear();
        self.by_span.clear();
        self.active = None;
    }

    // Iterative DFS keeps even a long sequence of forward declarations off
    // the process stack. Only let-to-let references form these edges. A
    // field in the chain can be constrained later and belongs to the evaluator.
    fn cycle(&self) -> Option<Span> {
        #[derive(Clone, Copy)]
        enum Mark {
            Unseen,
            Visiting,
            Done,
        }
        if !self.entries.iter().any(|d| !d.dependencies.is_empty()) {
            return None;
        }
        let mut marks = vec![Mark::Unseen; self.entries.len()];
        let mut stack = SmallVec::<[(usize, usize); 8]>::new();
        for start in 0..self.entries.len() {
            if !matches!(marks[start], Mark::Unseen) {
                continue;
            }
            marks[start] = Mark::Visiting;
            stack.push((start, 0));
            while let Some((i, next)) = stack.last_mut() {
                if let Some(&(j, site)) = self.entries[*i].dependencies.get(*next) {
                    *next += 1;
                    match marks[j] {
                        Mark::Unseen => {
                            marks[j] = Mark::Visiting;
                            stack.push((j, 0));
                        }
                        Mark::Visiting => return Some(site),
                        Mark::Done => {}
                    }
                } else {
                    marks[*i] = Mark::Done;
                    stack.pop();
                }
            }
        }
        None
    }
}
