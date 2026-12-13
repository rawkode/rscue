//! Reusable validation for materialized data. Only immutable compilation state is shared.
use super::*;
use crate::{CloseMode, Conjunct, ConjunctSource};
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
        let loaded = builtins::link(loaded, source_map);
        let program = self.prepare(
            &loaded,
            source_map,
            &mut diagnostics,
            fs,
            &options,
            options.expression.as_slice(),
            &loaded.roots,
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

/// One validation batch on a scoped, large-stack worker.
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
        if !id.is_valid() { return None; }
        let pkg = self.program.hir.interner().label_pkg(id)?;
        Some(&self.loaded.packages.get(pkg.raw() as usize)?.import_path)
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
                .spawn_scoped(scope, || {
                    run(&mut SchemaSession {
                        schema: self,
                        hir: self.program.hir.clone(),
                    })
                })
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
        let schema = self.schema;
        // Keep the compiled prefix and allocation capacity, but discard all
        // previous document literals, including dynamically interned labels.
        self.hir.reset_document(&schema.program.hir);
        let expr = crate::embed::materialized_to_hir_expr(data, span, &mut self.hir);
        let mut engine = CueEvalEngine::new(
            &mut self.hir,
            schema.stdlib,
            schema.options.tags.clone(),
            schema.options.inject_vars,
            schema.options.promote_float_bounds,
        );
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
        }
        let node = freeze_evaluated(
            target,
            &engine.state.arena,
            engine.state.hir,
            &mut FxHashMap::default(),
            false,
        );
        EvaluatedValue::with_diagnostics(node, Arc::clone(&schema.diagnostics))
    }
}
