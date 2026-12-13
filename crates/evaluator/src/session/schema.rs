//! Reusable validation for materialized data. Only immutable compilation state is shared.
mod references;
pub use references::SchemaInspection;

use super::*;
use crate::{CloseMode, Conjunct, ConjunctSource, VertexId};
use rscue_core::{MaterializedValue, Span};

/// Compiled package graph for one root, optionally selecting a schema with
/// [`EvalOptions::expression`]. The caller owns the source map for diagnostics.
pub struct CompiledSchema<'a> {
    loaded: std::borrow::Cow<'a, LoadResult>,
    program: Program,
    targets: Vec<FxHashMap<String, ResolvedImportEntry>>,
    options: EvalOptions,
    stdlib: &'static DefaultStdlibRegistry,
    diagnostics: Arc<[Diagnostic]>,
}

impl CueEvaluator {
    /// Lower a loaded schema once. Inspect [`CompiledSchema::diagnostics`] for
    /// source errors before processing records.
    pub fn compile_schema<'a>(
        &self,
        loaded: &'a LoadResult,
        source_map: &mut InMemorySourceMap,
        fs: &impl FileSystem,
        options: &EvalOptions,
    ) -> Result<CompiledSchema<'a>, EvalError> {
        if loaded.roots.len() != 1 {
            return Err(EvalError::MissingPackage(
                "expected exactly one schema root".into(),
            ));
        }
        let mut options = options.clone();
        options.skip_teardown = false;
        let mut diagnostics = VecDiagnosticSink::new();
        let (loaded, program) = self.prepare(
            loaded,
            source_map,
            &mut diagnostics,
            fs,
            &options,
            selection::Request::schema(&options, &loaded.roots),
        )?;
        let targets = build_import_targets(self.stdlib, &loaded, &program.packages);
        Ok(CompiledSchema {
            loaded,
            program,
            targets,
            options,
            stdlib: self.stdlib,
            diagnostics: diagnostics.into_diagnostics().into(),
        })
    }
}

/// One independent validation or inspection batch.
pub struct SchemaSession<'s, 'a> {
    schema: &'s CompiledSchema<'a>,
    hir: HirArena,
}

impl<'a> CompiledSchema<'a> {
    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    /// Owning package of a hidden label from a value evaluated by this schema.
    /// Source packages can use the same private name without sharing identity.
    pub fn hidden_label_owner(&self, id: LabelId) -> Option<&str> {
        if !id.is_valid() {
            return None;
        }
        let pkg = self.program.hir.interner().label_pkg(id)?;
        Some(&self.loaded.packages.get(pkg.raw() as usize)?.import_path)
    }

    /// Prepare a reusable session for callers that already have a worker
    /// or need to interleave inspection with a lazy input iterator. On a
    /// small caller stack each evaluation reserves stack space as needed.
    /// Prefer [Self::with_session] for a complete batch of validations.
    pub fn session(&self) -> SchemaSession<'_, 'a> {
        SchemaSession {
            schema: self,
            hir: self.program.hir.clone(),
        }
    }

    /// Run the entire input loop on one large stack, including teardown of each
    /// record's arena. Multiple sessions may use the same schema concurrently.
    pub fn with_session<T: Send>(
        &self,
        run: impl FnOnce(&mut SchemaSession<'_, 'a>) -> T + Send,
    ) -> Result<T, EvalError> {
        std::thread::scope(|scope| {
            let handle = std::thread::Builder::new()
                .name("rscue-validation".into())
                .stack_size(EVAL_STACK_SIZE)
                .spawn_scoped(scope, || run(&mut self.session()))
                .map_err(|err| EvalError::Eval(format!("cannot start validation worker: {err}")))?;
            Ok(handle
                .join()
                .unwrap_or_else(|payload| std::panic::resume_unwind(payload)))
        })
    }
}

impl SchemaSession<'_, '_> {
    /// Unify an independent data document with this schema. No values, tags or
    /// memoized unifications from previous documents enter the new engine.
    pub fn validate(&mut self, data: &MaterializedValue, span: Span) -> EvaluatedValue {
        stacker::maybe_grow(EVAL_STACK_SIZE / 2, EVAL_STACK_SIZE, || {
            self.evaluate(data, span, None)
        })
    }

    /// Inspect constraints by unifying just the shape of a document. Top
    /// placeholders leave scalar types unconstrained. This also resolves
    /// scalar metadata on non-default alternatives, which validation can skip.
    pub fn inspect(&mut self, shape: &MaterializedValue, span: Span) -> SchemaInspection {
        let mut references = FxHashMap::default();
        let value = stacker::maybe_grow(EVAL_STACK_SIZE / 2, EVAL_STACK_SIZE, || {
            self.evaluate(shape, span, Some(&mut references))
        });
        SchemaInspection { value, references }
    }

    fn evaluate(
        &mut self,
        data: &MaterializedValue,
        span: Span,
        inspect: Option<&mut FxHashMap<usize, references::References>>,
    ) -> EvaluatedValue {
        let schema = self.schema;
        // Keep the compiled prefix and allocation capacity, but discard all
        // previous document literals, including dynamically interned labels.
        self.hir.reset_document(&schema.program.hir);
        let expr = crate::embed::materialized_to_hir_expr(data, span, &mut self.hir);
        let mut engine = CueEvalEngine::new(
            &mut self.hir,
            schema.stdlib,
            Vec::new(),
            false,
            schema.options.promote_float_bounds,
        );
        engine.state.prepared_tags = Some(&schema.program.tags);
        register_packages_with_targets(
            &mut engine,
            &schema.loaded,
            &schema.program.packages,
            &schema.targets,
        );
        let index = schema.loaded.roots[0];
        let (target, found) = match schema.program.selectors.first() {
            Some(label) => selector_vertex(&mut engine, index, label),
            None => (engine.state.packages[index].root_vertex, true),
        };
        if found {
            let env = engine.state.packages[index].root_env;
            let vertex = engine.state.arena.vertex_mut(target);
            vertex.is_explicit_unify = !schema.program.selectors.is_empty();
            // Root evaluation may have forced a selector via an embedding
            // or validator. Invalidate that value before attaching the row.
            vertex.push_conjunct(Conjunct {
                env,
                source: ConjunctSource::Expr(expr),
                close_mode: CloseMode::Open,
                span,
                caller_env: None,
            });
            // CUE checks incoming data against the package. Use the same
            // operand order as a mixed CUE/data command-line evaluation.
            vertex.conjuncts.rotate_right(1);
            engine.eval_vertex(target);
            engine.materialize_recursive(target);
            if inspect.is_some() {
                resolve_scalar_definitions(&mut engine, target);
            }
        }
        let mut nodes = FxHashMap::default();
        let node = freeze_evaluated(
            target,
            &engine.state,
            &mut nodes,
            false,
            &schema.program.docs,
        );
        if let Some(output) = inspect {
            *output = references::collect(&engine.state.arena, engine.state.hir, &nodes);
        }
        EvaluatedValue::with_diagnostics(node, Arc::clone(&schema.diagnostics))
    }
}

// Walk the already evaluated graph once. Do not materialize entire
// alternatives or unbounded list tails, which can be recursive schemas.
fn resolve_scalar_definitions(engine: &mut CueEvalEngine<'_>, root: VertexId) {
    let mut seen = FxHashSet::default();
    let mut todo = vec![root];
    while let Some(id) = todo.pop() {
        if !seen.insert(id) {
            continue;
        }
        match &engine.state.arena.vertex(id).value {
            VertexValue::Struct(st) if st.embedded_scalar.is_some() => {
                let st = Arc::clone(st);
                for field in &st.fields {
                    if field.label.is_definition() {
                        engine.eval_vertex(field.value);
                    }
                }
            }
            VertexValue::Struct(st) => {
                todo.extend(
                    st.fields
                        .iter()
                        .filter(|f| f.label.is_regular())
                        .map(|f| f.value),
                );
            }
            VertexValue::List(list) => todo.extend(list.elems.iter().copied()),
            VertexValue::Disjunction(choices) => {
                todo.extend(choices.variants.iter().map(|b| b.vertex));
            }
            _ => {}
        }
    }
}
