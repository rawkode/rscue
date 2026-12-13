//! Arena-backed graph nodes, environments, conjuncts, bounds, and regex cache.

pub(crate) mod order;

use std::borrow::Cow;
use std::sync::{Arc, OnceLock, PoisonError, RwLock};

use regex::Regex;
use rscue_core::{
    Arena, Attr, BottomKind, BoundOp, CueFloat, CueInt, LabelId, PkgId, Span,
    ValidatorConstraint, VecArena, define_idx,
};
use rscue_hir::{HirExprId, HirPackageId, HirStructId, ScopeKind, UniverseSymbol};
use rscue_stdlib::BuiltinFn;
use rscue_parser::FieldConstraint;
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use crate::error::BottomPayload;

define_idx! {
    /// Typed index into [`EvalArena`] for a CUE lattice vertex.
    pub struct VertexId;
}

define_idx! {
    /// Typed index into [`EvalArena`] for a lexical/package evaluation frame.
    pub struct EnvId;
}

/// Evaluation progress state for demand-driven memoization & cycle detection.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum EvalState {
    Unstarted,
    Evaluating,
    StructExpanding,
    Evaluated,
}

/// Closedness mode propagated through conjuncts and struct literals.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CloseMode {
    /// Open context (regular fields and top-level packages).
    Open,
    /// Directly a `#Definition` or `#{...}`: creates intrinsic closedness (`from_enclosing_def = false`).
    RecursiveClosed {
        /// Pre-v0.18 embedding rule: sibling fields in the same literal bypass closed embeddings.
        allow_embedding_siblings: bool,
    },
    /// A literal contributed by one declaration of a multiply declared definition.
    DefinitionPart {
        definition: VertexId,
        allow_embedding_siblings: bool,
        inherited: bool,
    },
    /// A field of a closed definition stays closed through ordinary selections.
    /// A postfix spread can explicitly open it.
    InheritedClosed {
        allow_embedding_siblings: bool,
    },
    /// Explicit `close(expr)` closes only the outermost struct (`from_enclosing_def = false`).
    ShallowClosed,
    /// Struct literals in one close call admit each other's fields, including
    /// fields produced later by conditional declarations.
    CloseCall { call: HirExprId, env: EnvId },
    /// Explicit `expr...` (`PostfixOpen`): opens the outermost struct and inherited closedness
    /// from its own definition, while explicit nested `#SubDef`s stay closed.
    PostfixOpened {
        allow_embedding_siblings: bool,
        /// Closedness removed by the spread, retained for a later __reclose.
        source: CloseStrength,
    },
    /// Structural wrapper that avoids closing this struct literal itself while propagating
    /// `InheritedClosed` to its children (used for comprehension yields and `&` under `#Def`).
    InheritedChildren {
        allow_embedding_siblings: bool,
    },
}

impl CloseMode {
    #[inline]
    pub const fn is_closed(self) -> bool {
        matches!(
            self,
            Self::RecursiveClosed { .. }
                | Self::DefinitionPart { .. }
                | Self::InheritedClosed { .. }
                | Self::ShallowClosed
                | Self::CloseCall { .. }
        )
    }

    #[inline]
    pub const fn is_inherited_closed(self) -> bool {
        matches!(
            self,
            Self::InheritedClosed { .. }
                | Self::DefinitionPart {
                    inherited: true,
                    ..
                }
        )
    }

    /// Mode propagated into child fields of a struct evaluated with `self`.
    #[inline]
    pub const fn child_mode(self) -> Self {
        match self {
            Self::RecursiveClosed {
                allow_embedding_siblings,
            }
            | Self::InheritedClosed {
                allow_embedding_siblings,
            }
            | Self::InheritedChildren {
                allow_embedding_siblings,
            } => Self::InheritedClosed {
                allow_embedding_siblings,
            },
            Self::DefinitionPart {
                definition,
                allow_embedding_siblings,
                ..
            } => Self::DefinitionPart {
                definition,
                allow_embedding_siblings,
                inherited: true,
            },
            Self::Open
            | Self::ShallowClosed
            | Self::CloseCall { .. }
            | Self::PostfixOpened { .. } => Self::Open,
        }
    }
}

/// What a conjunct inside a [`Vertex`] originated from.
#[derive(Clone, Debug)]
pub enum ConjunctSource {
    /// Unevaluated HIR expression.
    Expr(HirExprId),
    /// Direct HIR struct literal.
    Struct(HirStructId),
    /// Pre-evaluated or pre-constructed vertex handle.
    Vertex(VertexId),
    /// Materialized scalar/validator/list/struct value.
    Value(Arc<VertexValue>),
}

/// A single conjunct attached to a [`Vertex`].
#[derive(Clone, Debug)]
pub struct Conjunct {
    pub env: EnvId,
    pub source: ConjunctSource,
    pub close_mode: CloseMode,
    pub span: Span,
    pub caller_env: Option<EnvId>,
}

fn global_compile_regex(pattern: &str) -> Result<Regex, String> {
    static GLOBAL_REGEX_CACHE: OnceLock<RwLock<FxHashMap<String, Result<Regex, String>>>> =
        OnceLock::new();
    let lock = GLOBAL_REGEX_CACHE.get_or_init(Default::default);
    if let Some(hit) = lock
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .get(pattern)
    {
        return hit.clone();
    }
    let translated = translate_re2_pattern(pattern);
    let compiled =
        Regex::new(translated.as_ref()).map_err(|e| format!("invalid regex '{pattern}': {e}"));
    lock.write()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(pattern.to_string())
        .or_insert(compiled)
        .clone()
}

/// Cached regex compiler translating Go RE2 escapes (`\v`, `\f`, `\a`, `\pX`) into Rust `regex` syntax.
#[derive(Debug, Default)]
pub struct RegexCache {
    entries: FxHashMap<String, Result<Regex, String>>,
}

impl RegexCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn compile(&mut self, pattern: &str) -> Result<Regex, String> {
        if let Some(res) = self.entries.get(pattern) {
            return res.clone();
        }
        let compiled = global_compile_regex(pattern);
        self.entries.insert(pattern.to_string(), compiled.clone());
        compiled
    }

    /// Checks that `pattern` compiles (caching the result) without cloning the `Regex`.
    pub fn validate(&mut self, pattern: &str) -> Result<(), String> {
        if !self.entries.contains_key(pattern) {
            let compiled = global_compile_regex(pattern);
            self.entries.insert(pattern.to_string(), compiled);
        }
        match &self.entries[pattern] {
            Ok(_) => Ok(()),
            Err(e) => Err(e.clone()),
        }
    }

    pub fn is_match(&mut self, pattern: &str, text: &str) -> Result<bool, String> {
        if let Some(res) = self.entries.get(pattern) {
            return match res {
                Ok(re) => Ok(re.is_match(text)),
                Err(e) => Err(e.clone()),
            };
        }
        let compiled = global_compile_regex(pattern);
        let matched = compiled.as_ref().map(|re| re.is_match(text)).map_err(Clone::clone);
        self.entries.insert(pattern.to_string(), compiled);
        matched
    }
}

pub(crate) fn cached_regex_match(pattern: &str, text: &str) -> Result<bool, String> {
    use std::cell::RefCell;
    thread_local! {
        static TLS_REGEX_CACHE: RefCell<RegexCache> = RefCell::new(RegexCache::new());
    }
    TLS_REGEX_CACHE.with(|cache| cache.borrow_mut().is_match(pattern, text))
}

/// Translates Go RE2 escape sequences (`\v`, `\f`, `\a`, unbraced `\pX`/`\PX`) into Rust `regex` equivalents.
pub fn translate_re2_pattern(pattern: &str) -> Cow<'_, str> {
    let bytes = pattern.as_bytes();
    let mut needs_rewrite = false;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            if matches!(next, b'v' | b'f' | b'a') {
                needs_rewrite = true;
                break;
            }
            if (next == b'p' || next == b'P') && i + 2 < bytes.len() && bytes[i + 2] != b'{' {
                needs_rewrite = true;
                break;
            }
            i += 2;
        } else {
            i += 1;
        }
    }
    if !needs_rewrite {
        return Cow::Borrowed(pattern);
    }

    let mut out = String::with_capacity(pattern.len() + 8);
    let mut pos = 0;
    let chars: Vec<char> = pattern.chars().collect();
    let mut idx = 0;
    while idx < chars.len() {
        let ch = chars[idx];
        if ch == '\\' && idx + 1 < chars.len() {
            let next = chars[idx + 1];
            match next {
                'v' => {
                    out.push_str("\\x0B");
                    idx += 2;
                    pos += 2;
                }
                'f' => {
                    out.push_str("\\x0C");
                    idx += 2;
                    pos += 2;
                }
                'a' => {
                    out.push_str("\\x07");
                    idx += 2;
                    pos += 2;
                }
                'p' | 'P' if idx + 2 < chars.len() && chars[idx + 2] != '{' => {
                    out.push('\\');
                    out.push(next);
                    out.push('{');
                    out.push(chars[idx + 2]);
                    out.push('}');
                    idx += 3;
                    pos += 3;
                }
                _ => {
                    out.push('\\');
                    out.push(next);
                    idx += 2;
                    pos += 2;
                }
            }
        } else {
            out.push(ch);
            idx += 1;
            pos += ch.len_utf8();
        }
    }
    let _ = pos;
    Cow::Owned(out)
}

/// Source value bound to a `let` or `alias` slot inside an [`EnvFrame`].
#[derive(Clone, Debug)]
pub enum SlotSource {
    /// Unevaluated `let` expression evaluated lazily on demand.
    LetExpr {
        expr: HirExprId,
        cached: Option<VertexId>,
        evaluating: bool,
    },
    /// Directly bound vertex (comprehension `for` value, pattern value alias, etc.).
    Vertex(VertexId),
    /// Directly bound interned string (comprehension `for` key, pattern key alias, etc.).
    String(String),
    /// Directly bound integer (comprehension `for` list index).
    Int(CueInt),
    /// Alias targeting a concrete field's unified value in `struct_vertex`.
    FieldValue {
        struct_vertex: VertexId,
        label: LabelId,
    },
    /// Alias targeting a concrete field's label string.
    FieldLabel(String),
    /// Alias targeting a dynamic field's computed key or value.
    DynamicAlias {
        struct_vertex: VertexId,
        dyn_idx: usize,
        is_label: bool,
    },
}

/// Lexical or package evaluation environment frame matching `rscue-hir` `ScopeFrame` depths.
#[derive(Clone, Debug)]
pub struct EnvFrame {
    pub kind: ScopeKind,
    pub parent: Option<EnvId>,
    pub vertex: Option<VertexId>,
    pub pkg_id: PkgId,
    pub eval_pkg: Option<usize>,
    pub hir_struct: Option<HirStructId>,
    pub lets: SmallVec<[(u32, SlotSource); 4]>,
    pub aliases: SmallVec<[(u32, SlotSource); 4]>,
    pub close_mode: CloseMode,
    pub closed_group: Option<EnvId>,
}

impl EnvFrame {
    #[inline]
    pub fn find_let_mut(&mut self, slot: u32) -> Option<&mut SlotSource> {
        self.lets
            .iter_mut()
            .find_map(|(s, src)| (*s == slot).then_some(src))
    }

    #[inline]
    pub fn find_alias_mut(&mut self, slot: u32) -> Option<&mut SlotSource> {
        self.aliases
            .iter_mut()
            .find_map(|(s, src)| (*s == slot).then_some(src))
    }
}

/// Single unary bound constraint (`!=`, `<`, `<=`, `>`, `>=`, `=~`, `!~`) with an evaluated RHS.
#[derive(Clone, Debug)]
pub struct BoundConstraint {
    pub op: BoundOp,
    pub rhs: BoundRhs,
    pub span: Span,
}

/// RHS value stored inside a [`BoundConstraint`].
#[derive(Clone, Debug)]
pub enum BoundRhs {
    Null,
    Bool(bool),
    Int(CueInt),
    Float(CueFloat),
    String(String),
    Bytes(Vec<u8>),
    /// Arbitrary fallback vertex for `!= struct` / `!= list` / symbolic comparisons.
    Vertex(VertexId),
}

impl BoundRhs {
    pub fn from_value(v: &VertexValue, vid: Option<VertexId>) -> Option<Self> {
        match v {
            VertexValue::Null => Some(Self::Null),
            VertexValue::Bool(Some(b)) => Some(Self::Bool(*b)),
            VertexValue::Int {
                concrete: Some(i), ..
            } => Some(Self::Int(i.clone())),
            VertexValue::Float {
                concrete: Some(f), ..
            } => Some(Self::Float(f.clone())),
            VertexValue::String {
                concrete: Some(s), ..
            } => Some(Self::String(s.clone())),
            VertexValue::Bytes {
                concrete: Some(b), ..
            } => Some(Self::Bytes(b.clone())),
            VertexValue::Struct(_) | VertexValue::List(_) => vid.map(Self::Vertex),
            _ => None,
        }
    }
}

/// Unconstrained-base bound list (e.g. `!= null`).
#[derive(Clone, Debug)]
pub struct BoundData {
    pub constraints: SmallVec<[BoundConstraint; 2]>,
    pub validators: SmallVec<[Arc<dyn ValidatorConstraint>; 2]>,
}

/// Single branch inside a [`DisjunctionData`].
#[derive(Copy, Clone, Debug)]
pub struct DisjunctBranch {
    pub is_default: bool,
    pub vertex: VertexId,
}

/// Disjunction value paired with optional resolved default per CUE rules `U0`–`U2`, `D0`–`D2`, `M0`–`M3`.
#[derive(Clone, Debug)]
pub struct DisjunctionData {
    pub variants: SmallVec<[DisjunctBranch; 4]>,
    /// Resolved default branch/value when at least one valid default exists (Rule `U1`/`U2`/`D1`/`D2`).
    /// `None` if unmarked or if defaults conflicted to `_|_` (`(*1|2) & (1|*2)`), or if multiple
    /// incompatible defaults remained (`*1 | *2`).
    pub default_vertex: Option<VertexId>,
    /// `true` if `default_vertex` was explicitly derived from `*`-marked terms.
    pub has_marked_default: bool,
}

/// Field slot inside [`StructData`].
#[derive(Clone, Debug)]
pub struct FieldSlot {
    pub label: LabelId,
    pub constraint: FieldConstraint,
    pub attrs: SmallVec<[Arc<Attr>; 2]>,
    pub value: VertexId,
    /// Origin conjunct spans/metadata for closedness & diagnostics.
    pub from_embedding: bool,
}

/// Pattern constraint entry `[pattern]: value` attached to a [`StructData`].
#[derive(Clone, Debug)]
pub struct PatternEntry {
    pub pattern: VertexId,
    pub template_expr: HirExprId,
    pub env: EnvId,
    pub key_alias: Option<(u32, LabelId, Span)>,
    pub value_alias: Option<(u32, LabelId, Span)>,
    pub close_mode: CloseMode,
    pub span: Span,
}

/// Dynamic field entry `(expr): value` or `"\(k)": value` pending or resolved on a struct.
#[derive(Clone, Debug)]
pub struct DynamicFieldEntry {
    pub key_expr: HirExprId,
    pub value_expr: HirExprId,
    pub constraint: FieldConstraint,
    pub env: EnvId,
    pub attrs: SmallVec<[Arc<Attr>; 2]>,
    pub key_alias: Option<(u32, LabelId, Span)>,
    pub value_alias: Option<(u32, LabelId, Span)>,
    pub close_mode: CloseMode,
    pub span: Span,
    pub comp_root_span: Option<Span>,
    pub owner_cs: Option<usize>,
    pub resolved_key: Option<String>,
    pub resolved_vertex: Option<VertexId>,
}

/// Closedness set contributed by one closed schema literal or `close(...)` call.
#[derive(Clone, Debug)]
pub struct ClosedSet {
    pub allowed_fields: SmallVec<[LabelId; 8]>,
    pub patterns: SmallVec<[VertexId; 2]>,
    pub is_open: bool,
    /// Definition identity for literals contributed by separate declarations.
    pub definition: Option<VertexId>,
    /// One specific application of close, including its iteration bindings.
    pub close_call: Option<(HirExprId, EnvId)>,
    /// True when closedness was inherited from an enclosing `#Definition` rather than
    /// originating from a `#Definition` or `close(...)` directly on this field.
    pub from_enclosing_def: bool,
    /// Enclosing `EnvId` that originated this inherited closed set (conjuncts sharing the same
    /// `def_env` union their allowed fields instead of rejecting each other).
    pub def_env: Option<EnvId>,
    /// Immediate parent `EnvId` where this top-level conjunct was instantiated.
    pub conjunct_env: Option<EnvId>,
    /// Shared enclosing conjunction `EnvId` propagated down child fields.
    pub closed_group: Option<EnvId>,
    /// Enclosing conjunction `EnvId`s of parent definitions refining this instantiated definition.
    pub parent_groups: SmallVec<[EnvId; 2]>,
    pub span: Span,
}

/// Ordered field chain from a single struct literal or comprehension yield,
/// used by CUE's topological field merge sort (`toposort_fields`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldChain {
    pub file: rscue_core::FileId,
    pub pos: u32,
    pub is_explicit: bool,
    pub is_comp: bool,
    pub is_for: bool,
    pub labels: SmallVec<[LabelId; 8]>,
}

/// Strength of the closing operation before a spread opened a value.
/// Stored on each struct so disjunctions can restore alternatives independently.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum CloseStrength {
    #[default]
    Open,
    Shallow,
    Recursive,
}

/// Evaluated struct representation.
#[derive(Clone, Debug, Default)]
pub struct StructData {
    pub fields: Vec<FieldSlot>,
    pub field_index: Option<Box<FxHashMap<LabelId, usize>>>,
    /// Ordered field chains per conjunct/comprehension for CUE's topological field merge sort.
    pub field_chains: SmallVec<[FieldChain; 1]>,
    /// Optional export permutation of `fields` indices produced by `toposort_fields`
    /// (Go CUE uses insertion order for comprehension iteration and toposort order for export).
    pub export_order: Vec<usize>,
    pub origin_structs: SmallVec<[HirStructId; 2]>,
    pub patterns: Vec<PatternEntry>,
    pub dynamic_fields: Vec<DynamicFieldEntry>,
    pub attrs: Vec<Attr>,
    pub closed_sets: SmallVec<[ClosedSet; 1]>,
    pub has_ellipsis: bool,
    pub is_closed: bool,
    /// Strongest closing supplied by this literal and its embeddings. A
    /// postfix spread clears the current restrictions but preserves this.
    pub close_strength: CloseStrength,
    /// A literal with no embeddings imposes the struct kind, even when
    /// all its fields are hidden or optional.
    pub has_plain_literal: bool,
    /// An incomplete comprehension can still contribute fields, even to a
    /// closed struct. Missing selectors remain incomplete until it resolves.
    pub pending_fields: Option<Arc<rscue_core::BottomData>>,
    /// Scalar/list/bound value when struct contains a non-struct embedding alongside definitions/hidden fields.
    pub embedded_scalar: Option<Box<VertexValue>>,
    pub validators: SmallVec<[Arc<dyn ValidatorConstraint>; 2]>,
}

impl StructData {
    /// Reading a partial field set must not turn a deferred guard or label
    /// into a concrete projection, count, or list of elements.
    pub(crate) fn pending_error(&self) -> Option<BottomPayload> {
        self.pending_fields.as_deref().map(|reason| BottomPayload {
            kind: BottomKind::Incomplete,
            message: reason.message.clone(),
            context: reason.context.clone(),
            span: reason.span,
            code: None,
            optional_miss: false,
            is_custom: false,
        })
    }

    /// Only regular or required fields and plain struct literals require an
    /// object. An embedding can otherwise supply a scalar or list value.
    pub(crate) fn permits_scalar(&self) -> bool {
        !self.has_plain_literal
            && !self
                .fields
                .iter()
                .any(|f| f.label.is_regular() && f.constraint != FieldConstraint::Optional)
    }

    /// Freeze the allowed field set when applying an explicit close or
    /// importing a closed struct from the public materialized value API.
    pub(crate) fn close(&mut self, span: Span) {
        self.is_closed = true;
        self.close_strength = self.close_strength.max(CloseStrength::Shallow);
        if !self.has_ellipsis {
            let allowed_fields: SmallVec<[LabelId; 8]> = self
                .fields
                .iter()
                .filter(|f| f.label.is_regular())
                .map(|f| f.label)
                .collect();
            let patterns: SmallVec<[VertexId; 2]> =
                self.patterns.iter().map(|p| p.pattern).collect();
            self.closed_sets.push(ClosedSet {
                allowed_fields,
                patterns,
                is_open: false,
                definition: None,
                close_call: None,
                from_enclosing_def: false,
                def_env: None,
                conjunct_env: None,
                closed_group: None,
                parent_groups: SmallVec::new(),
                span,
            });
        }
    }

    /// Computes Go CUE's topological merge order (`internal/core/toposort`) into `export_order`
    /// while leaving `fields` in Arc insertion order (used by comprehension iteration).
    pub fn toposort_fields(&mut self, interner: &rscue_core::FxInterner) {
        self.export_order = self.compute_export_order(interner);
    }

    /// Computes Go CUE's topological merge order (`internal/core/toposort`) without mutating `&self`.
    /// Returns an empty `Vec` when insertion order in `self.fields` already matches export order.
    pub fn compute_export_order(&self, interner: &rscue_core::FxInterner) -> Vec<usize> {
        use rscue_core::{FileId, Interner};

        // A single loop can still contribute nested fields on later
        // passes. Other single chains are in insertion order already.
        match self.field_chains.as_slice() {
            [] => return Vec::new(),
            [chain]
                if !chain.is_for
                    || chain
                        .labels
                        .iter()
                        .copied()
                        .eq(self.fields.iter().map(|f| f.label)) =>
            {
                return Vec::new();
            }
            _ => {}
        }
        // Definitions and hidden labels participate in the source order too.
        // Visibility is decided when the result is rendered.
        let n = self.fields.len();
        if n <= 1 {
            return Vec::new();
        }

        // Two complete declarations in different files contribute independent
        // paths. Equal paths already have insertion order. Opposite paths
        // form one strongly connected component, ordered by field name.
        if let [a, b] = self.field_chains.as_slice()
            && a.file != b.file
            && !a.is_comp
            && !b.is_comp
            && !a.is_for
            && !b.is_for
            && a.labels.len() == n
            && b.labels.len() == n
            && a.labels
                .iter()
                .copied()
                .eq(self.fields.iter().map(|f| f.label))
        {
            if a.labels == b.labels {
                return Vec::new();
            }
            if a.labels.iter().eq(b.labels.iter().rev()) {
                let name = |i: usize| interner.resolve(self.fields[i].label);
                if (1..n).all(|i| name(i - 1) < name(i)) {
                    return Vec::new();
                }
                let mut indices: Vec<_> = (0..n).collect();
                indices.sort_unstable_by_key(|&i| name(i));
                // Preserve the graph traversal's tie-break for scoped labels.
                if indices.windows(2).all(|w| name(w[0]) != name(w[1])) {
                    return indices;
                }
            }
        }

        let fallback;
        let lbl_to_idx = match &self.field_index {
            Some(index) => index.as_ref(),
            None => {
                fallback = self
                    .fields
                    .iter()
                    .enumerate()
                    .map(|(i, field)| (field.label, i))
                    .collect::<FxHashMap<_, _>>();
                &fallback
            }
        };

        let mut chains: SmallVec<[&FieldChain; 8]> = self.field_chains.iter().collect();
        chains.sort_by_key(|c| (c.is_comp, c.file.raw(), c.pos));
        // A shared definition can reach a vertex through several paths.
        // Treating repeated copies as distinct peers turns an implicit
        // unification into an explicit one and creates spurious order cycles.
        chains.dedup();

        let mut adj = vec![order::Edges::new(); n];
        let mut add_edge = |u: usize, v: usize| {
            if u != v {
                adj[u].push(v);
            }
        };

        // Checking a label against the entire prefix is quadratic on large
        // generated structs. Tag each node with the last chain it occurred in.
        let mut visited_by = vec![0usize; n];
        let mut chain_id = 0;
        let mut node_file: Vec<Option<FileId>> = vec![None; n];
        let mut previous: SmallVec<[usize; 4]> = SmallVec::new();
        let mut prev_file: Option<FileId> = None;
        let mut comp_tails: SmallVec<[(FileId, u32, usize); 8]> = SmallVec::new();
        let mut for_heads: SmallVec<[(FileId, u32, usize); 8]> = SmallVec::new();

        let mut idx = 0usize;
        while idx < chains.len() {
            let head = chains[idx];
            let mut end = idx + 1;
            if !head.is_comp {
                let mut cur_explicit = head.is_explicit;
                while end < chains.len()
                    && !chains[end].is_comp
                    && chains[end].file == head.file
                    && (chains[end].pos == head.pos || (cur_explicit && chains[end].is_explicit))
                {
                    cur_explicit = cur_explicit || chains[end].is_explicit;
                    end += 1;
                }
            }
            let batch = &chains[idx..end];
            idx = end;

            let batch_explicit =
                head.is_comp || batch.len() > 1 || batch[0].is_explicit;
            if prev_file.is_some_and(|pf| pf != head.file) || head.is_comp {
                previous.clear();
            }

            let mut next_prev: SmallVec<[usize; 4]> = SmallVec::new();
            for chain in batch {
                chain_id += 1;
                let mut first_in_chain: Option<usize> = None;
                let mut last: Option<usize> = None;
                for &lbl in &chain.labels {
                    let Some(&cur) = lbl_to_idx.get(&lbl) else {
                        continue;
                    };
                    if visited_by[cur] == chain_id {
                        continue;
                    }
                    if !batch_explicit && node_file[cur] == Some(chain.file) {
                        continue;
                    }
                    visited_by[cur] = chain_id;
                    node_file[cur] = Some(chain.file);
                    if first_in_chain.is_none() {
                        first_in_chain = Some(cur);
                    }
                    if let Some(p) = last {
                        add_edge(p, cur);
                    } else {
                        for &p in &previous {
                            add_edge(p, cur);
                        }
                    }
                    last = Some(cur);
                }
                if chain.is_for
                    && let Some(fh) = first_in_chain
                {
                    for_heads.push((chain.file, chain.pos, fh));
                }
                if let Some(l) = last {
                    if chain.is_comp && !chain.is_for {
                        comp_tails.push((chain.file, chain.pos, l));
                    }
                    if !next_prev.contains(&l) {
                        next_prev.push(l);
                    }
                } else {
                    for &p in &previous {
                        if !next_prev.contains(&p) {
                            next_prev.push(p);
                        }
                    }
                }
            }
            previous = next_prev;
            prev_file = if head.is_comp { None } else { Some(head.file) };
        }
        for &(ff, fpos, fhead) in &for_heads {
            for &(cf, cpos, ctail) in &comp_tails {
                if cf == ff && cpos <= fpos {
                    add_edge(ctail, fhead);
                }
            }
        }

        let ordered = order::sort(&adj, |i| interner.resolve(self.fields[i].label));
        debug_assert_eq!(ordered.len(), n);
        if ordered.iter().copied().eq(0..n) {
            return Vec::new();
        }
        ordered
    }

    pub fn iter_export_fields(&self) -> impl Iterator<Item = &FieldSlot> {
        let use_perm = self.export_order.len() == self.fields.len();
        (0..self.fields.len()).map(move |i| {
            if use_perm {
                &self.fields[self.export_order[i]]
            } else {
                &self.fields[i]
            }
        })
    }

    pub fn iter_export_fields_with<'a>(&'a self, order: &'a [usize]) -> impl Iterator<Item = &'a FieldSlot> {
        let use_perm = order.len() == self.fields.len();
        (0..self.fields.len()).map(move |i| {
            if use_perm {
                &self.fields[order[i]]
            } else {
                &self.fields[i]
            }
        })
    }

    pub fn rebuild_field_index(&mut self) {
        if self.fields.len() <= 8 {
            self.field_index = None;
            return;
        }
        let mut map = self.field_index.take().unwrap_or_else(|| {
            Box::new(FxHashMap::with_capacity_and_hasher(
                self.fields.len(),
                Default::default(),
            ))
        });
        map.clear();
        for (i, f) in self.fields.iter().enumerate() {
            map.insert(f.label, i);
        }
        self.field_index = Some(map);
    }

    pub fn ensure_field(
        &mut self,
        label: LabelId,
        constraint: FieldConstraint,
        default_vertex: impl FnOnce() -> VertexId,
    ) -> usize {
        if let Some(ref mut map) = self.field_index {
            use std::collections::hash_map::Entry;
            let idx = self.fields.len();
            match map.entry(label) {
                Entry::Occupied(entry) => {
                    let idx = *entry.get();
                    let slot = &mut self.fields[idx];
                    slot.constraint = merge_field_constraint(slot.constraint, constraint);
                    idx
                }
                Entry::Vacant(entry) => {
                    entry.insert(idx);
                    self.fields.push(FieldSlot {
                        label,
                        constraint,
                        attrs: SmallVec::new(),
                        value: default_vertex(),
                        from_embedding: false,
                    });
                    idx
                }
            }
        } else {
            if let Some(idx) = self.fields.iter().position(|f| f.label == label) {
                let slot = &mut self.fields[idx];
                slot.constraint = merge_field_constraint(slot.constraint, constraint);
                return idx;
            }
            let idx = self.fields.len();
            self.fields.push(FieldSlot {
                label,
                constraint,
                attrs: SmallVec::new(),
                value: default_vertex(),
                from_embedding: false,
            });
            if self.fields.len() > 8 {
                self.rebuild_field_index();
            }
            idx
        }
    }

    pub fn push_attr(&mut self, attr: Attr) {
        if !self.attrs.iter().any(|a| a.raw == attr.raw) {
            self.attrs.push(attr);
        }
    }

    pub fn push_field_attr(&mut self, slot_idx: usize, attr: Arc<Attr>) {
        let slot = &mut self.fields[slot_idx];
        if !slot.attrs.iter().any(|a| a.raw == attr.raw) {
            slot.attrs.push(attr);
        }
    }

    #[inline]
    pub fn get_field(&self, label: LabelId) -> Option<&FieldSlot> {
        if let Some(ref map) = self.field_index {
            map.get(&label).map(|&i| &self.fields[i])
        } else {
            self.fields.iter().find(|f| f.label == label)
        }
    }

    #[inline]
    pub fn get_field_mut(&mut self, label: LabelId) -> Option<&mut FieldSlot> {
        if let Some(ref map) = self.field_index {
            map.get(&label).copied().map(|i| &mut self.fields[i])
        } else {
            self.fields.iter_mut().find(|f| f.label == label)
        }
    }
}

/// Combines field constraints per CUE semantics:
/// `None` (regular) overrides `Required` (`!`) and `Optional` (`?`),
/// `Required` (`!`) overrides `Optional` (`?`).
#[inline]
pub const fn merge_field_constraint(a: FieldConstraint, b: FieldConstraint) -> FieldConstraint {
    match (a, b) {
        (FieldConstraint::None, _) | (_, FieldConstraint::None) => FieldConstraint::None,
        (FieldConstraint::Required, _) | (_, FieldConstraint::Required) => FieldConstraint::Required,
        (FieldConstraint::Optional, FieldConstraint::Optional) => FieldConstraint::Optional,
    }
}

/// Evaluated list representation.
#[derive(Clone, Debug, Default)]
pub struct ListData {
    /// A list with implicit length under @experiment(openlists) may be
    /// reopened after crossing a definition boundary. A #[...] may not.
    pub can_reopen: bool,
    /// Distinct from fixed length. An ordinary list literal can still
    /// become more specific when constraints are applied to its elements.
    pub closed_by_definition: bool,
    pub elems: Vec<VertexId>,
    pub is_open: bool,
    pub open_elem: Option<VertexId>,
    pub validators: SmallVec<[Arc<dyn ValidatorConstraint>; 2]>,
}

/// Target of a package/builtin symbol reference prior to invocation.
#[derive(Clone, Debug)]
pub enum BuiltinTarget {
    /// Imported standard library package namespace (e.g. `strings`).
    StdlibPkg { import_path: String },
    /// Imported external CUE package root vertex.
    CuePackage { pkg_idx: usize, root_vertex: VertexId },
    /// Specific callable/validator builtin from stdlib.
    StdlibFn(Arc<dyn BuiltinFn>),
    /// Universe builtin (`len`, `close`, `and`, `or`, `div`, `mod`, `quo`, `rem`, `error`).
    UniverseFn(UniverseSymbol),
}

impl BuiltinTarget {
    pub(crate) fn same_function(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::UniverseFn(a), Self::UniverseFn(b)) => a == b,
            (Self::StdlibFn(a), Self::StdlibFn(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

/// Evaluated lattice value held inside a [`Vertex`].
#[derive(Clone, Debug)]
pub enum VertexValue {
    Top,
    Bottom(BottomPayload),
    Null,
    Bool(Option<bool>),
    Int {
        concrete: Option<CueInt>,
        bounds: Vec<BoundConstraint>,
        validators: Vec<Arc<dyn ValidatorConstraint>>,
    },
    Float {
        concrete: Option<CueFloat>,
        bounds: Vec<BoundConstraint>,
        validators: Vec<Arc<dyn ValidatorConstraint>>,
    },
    Number {
        bounds: Vec<BoundConstraint>,
        validators: Vec<Arc<dyn ValidatorConstraint>>,
    },
    String {
        concrete: Option<String>,
        bounds: Vec<BoundConstraint>,
        validators: Vec<Arc<dyn ValidatorConstraint>>,
    },
    Bytes {
        concrete: Option<Vec<u8>>,
        bounds: Vec<BoundConstraint>,
        validators: Vec<Arc<dyn ValidatorConstraint>>,
    },
    Struct(Arc<StructData>),
    List(Arc<ListData>),
    Bound(Box<BoundData>),
    Disjunction(Arc<DisjunctionData>),
    Validator(Vec<Arc<dyn ValidatorConstraint>>),
    Builtin(BuiltinTarget),
}

impl VertexValue {
    #[inline]
    pub fn struct_val(st: StructData) -> Self {
        Self::Struct(Arc::new(st))
    }

    #[inline]
    pub fn list_val(list: ListData) -> Self {
        Self::List(Arc::new(list))
    }

    #[inline]
    pub fn disj_val(disj: DisjunctionData) -> Self {
        Self::Disjunction(Arc::new(disj))
    }

    #[inline]
    pub fn bound_val(bound: BoundData) -> Self {
        Self::Bound(Box::new(bound))
    }

    #[inline]
    pub fn into_struct_owned(arc: Arc<StructData>) -> StructData {
        Arc::try_unwrap(arc).unwrap_or_else(|a| (*a).clone())
    }

    #[inline]
    pub fn into_disjunction_owned(arc: Arc<DisjunctionData>) -> DisjunctionData {
        Arc::try_unwrap(arc).unwrap_or_else(|a| (*a).clone())
    }

    #[inline]
    pub fn bottom(kind: BottomKind, message: impl Into<String>, span: Span) -> Self {
        Self::Bottom(BottomPayload::new(kind, message, span))
    }

    #[inline]
    pub fn int_type() -> Self {
        Self::Int {
            concrete: None,
            bounds: Vec::new(),
            validators: Vec::new(),
        }
    }

    #[inline]
    pub fn int(v: CueInt) -> Self {
        Self::Int {
            concrete: Some(v),
            bounds: Vec::new(),
            validators: Vec::new(),
        }
    }

    #[inline]
    pub fn float_type() -> Self {
        Self::Float {
            concrete: None,
            bounds: Vec::new(),
            validators: Vec::new(),
        }
    }

    #[inline]
    pub fn float(v: CueFloat) -> Self {
        Self::Float {
            concrete: Some(v),
            bounds: Vec::new(),
            validators: Vec::new(),
        }
    }

    #[inline]
    pub fn number_type() -> Self {
        Self::Number {
            bounds: Vec::new(),
            validators: Vec::new(),
        }
    }

    #[inline]
    pub fn string_type() -> Self {
        Self::String {
            concrete: None,
            bounds: Vec::new(),
            validators: Vec::new(),
        }
    }

    #[inline]
    pub fn string(v: impl Into<String>) -> Self {
        Self::String {
            concrete: Some(v.into()),
            bounds: Vec::new(),
            validators: Vec::new(),
        }
    }

    #[inline]
    pub fn bytes_type() -> Self {
        Self::Bytes {
            concrete: None,
            bounds: Vec::new(),
            validators: Vec::new(),
        }
    }

    #[inline]
    pub fn bytes(v: impl Into<Vec<u8>>) -> Self {
        Self::Bytes {
            concrete: Some(v.into()),
            bounds: Vec::new(),
            validators: Vec::new(),
        }
    }

    #[inline]
    pub fn is_bottom(&self) -> bool {
        matches!(self, Self::Bottom(_))
    }

    #[inline]
    pub fn is_hard_bottom(&self) -> bool {
        matches!(self, Self::Bottom(b) if b.is_hard_error())
    }

    #[inline]
    pub fn is_top(&self) -> bool {
        matches!(self, Self::Top)
    }

    /// Returns `true` if `self` is a concrete scalar (not incomplete/type/bound).
    #[inline]
    pub fn is_concrete_scalar(&self) -> bool {
        matches!(
            self,
            Self::Null
                | Self::Bool(Some(_))
                | Self::Int {
                    concrete: Some(_),
                    ..
                }
                | Self::Float {
                    concrete: Some(_),
                    ..
                }
                | Self::String {
                    concrete: Some(_),
                    ..
                }
                | Self::Bytes {
                    concrete: Some(_),
                    ..
                }
        )
    }
}

pub const MAT_REGULAR: u8 = 1 << 0;
pub const MAT_FULL: u8 = 1 << 1;
pub const MAT_NO_HARD_BOTTOM: u8 = 1 << 2;

/// A demand-driven, memoized CUE evaluation node in [`EvalArena`].
#[derive(Clone, Debug)]
pub struct Vertex {
    pub conjuncts: SmallVec<[Conjunct; 1]>,
    pub state: EvalState,
    pub value: VertexValue,
    pub span: Span,
    /// Optional HIR struct identity for structural cycle detection across ancestors.
    pub origin_structs: SmallVec<[HirStructId; 2]>,
    /// `true` if this vertex represents an explicitly optional field (`?`).
    pub is_optional_field: bool,
    pub is_definition: bool,
    /// `true` if this vertex represents a required field (`!`) without a concrete/non-required value.
    pub is_required_field: bool,
    /// `true` if a `PostfixOpen` (`expr...`) opened this vertex's top-level struct.
    pub postfix_opened: bool,
    /// Outermost reference-site span propagated from a cross-file struct reference (for CUE toposort).
    pub ref_span: Option<Span>,
    /// `true` when this vertex directly evaluates an explicit `&` conjunction (`A & B`).
    pub is_explicit_unify: bool,
    /// `true` when this vertex represents a lazily deferred list-element unification `(ea, eb)`.
    pub lazy_list_pair: bool,
    /// Materialization bitmask (`MAT_REGULAR`, `MAT_FULL`) cleared on reset/mutation.
    pub mat_flags: u8,
    /// Monotonic mutation epoch incremented on reset or conjunct append to prevent stale memoization.
    pub epoch: u32,
}

impl Vertex {
    pub fn new(span: Span) -> Self {
        Self {
            conjuncts: SmallVec::new(),
            state: EvalState::Unstarted,
            value: VertexValue::Top,
            span,
            origin_structs: SmallVec::new(),
            is_optional_field: false,
            is_definition: false,
            is_required_field: false,
            postfix_opened: false,
            ref_span: None,
            is_explicit_unify: false,
            lazy_list_pair: false,
            mat_flags: 0,
            epoch: 0,
        }
    }

    pub fn with_value(value: VertexValue, span: Span) -> Self {
        Self {
            conjuncts: SmallVec::new(),
            state: EvalState::Evaluated,
            value,
            span,
            origin_structs: SmallVec::new(),
            is_optional_field: false,
            is_definition: false,
            is_required_field: false,
            postfix_opened: false,
            ref_span: None,
            is_explicit_unify: false,
            lazy_list_pair: false,
            mat_flags: 0,
            epoch: 0,
        }
    }

    #[inline]
    pub fn reset_unstarted(&mut self) {
        self.state = EvalState::Unstarted;
        self.value = VertexValue::Top;
        self.mat_flags = 0;
        self.epoch = self.epoch.wrapping_add(1);
    }

    /// Appends a conjunct and invalidates memoized evaluation, preserving any standalone
    /// materialized value (from `alloc_val`) as an explicit `ConjunctSource::Value` conjunct.
    pub fn push_conjunct(&mut self, c: Conjunct) {
        if self.state == EvalState::Evaluated {
            if self.conjuncts.is_empty() && !matches!(self.value, VertexValue::Top) {
                let prev = std::mem::replace(&mut self.value, VertexValue::Top);
                self.conjuncts.push(Conjunct {
                    env: c.env,
                    source: ConjunctSource::Value(Arc::new(prev)),
                    close_mode: CloseMode::Open,
                    span: self.span,
                    caller_env: None,
                });
            }
            self.reset_unstarted();
        } else {
            self.epoch = self.epoch.wrapping_add(1);
        }
        self.conjuncts.push(c);
    }

    /// Invalidates memoized evaluation when a comprehension or pattern appends a new conjunct.
    pub fn reset_for_conjunct(&mut self) {
        if self.state == EvalState::Evaluated {
            self.reset_unstarted();
        }
    }
}

/// Metadata for a compiled package registered inside the evaluation session.
#[derive(Clone, Debug)]
pub struct EvalPackageEntry {
    pub canonical_key: String,
    pub pkg_id: PkgId,
    pub hir_pkg: HirPackageId,
    pub root_vertex: VertexId,
    pub root_env: EnvId,
    pub allow_embedding_siblings: bool,
    /// Mapping from raw import string in `ImportRef` (including `:pkg` qualifier) to target.
    pub import_targets: FxHashMap<String, ResolvedImportEntry>,
}

/// Resolved import target for an [`rscue_hir::ImportRef`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolvedImportEntry {
    Stdlib(String),
    Package(usize),
}

/// Central contiguous arena storing all vertices, environment frames, and regex cache.
#[derive(Debug, Default)]
pub struct EvalArena {
    pub vertices: VecArena<VertexId, Vertex>,
    pub envs: VecArena<EnvId, EnvFrame>,
    pub regex_cache: RegexCache,
    /// Schema checks currently evaluating a subject, for cycle detection.
    pub(crate) active_matches: SmallVec<[crate::schema_match::ActiveMatch; 4]>,
}

impl Clone for EvalArena {
    fn clone(&self) -> Self {
        Self {
            vertices: self.vertices.clone(),
            envs: self.envs.clone(),
            regex_cache: RegexCache::new(),
            active_matches: SmallVec::new(),
        }
    }
}

impl EvalArena {
    pub fn new() -> Self {
        Self {
            vertices: VecArena::with_capacity(256),
            envs: VecArena::with_capacity(128),
            regex_cache: RegexCache::new(),
            active_matches: SmallVec::new(),
        }
    }

    pub fn with_capacity_hint(hir_expr_count: usize) -> Self {
        Self {
            vertices: VecArena::with_capacity(hir_expr_count.clamp(256, 4096)),
            envs: VecArena::with_capacity((hir_expr_count / 2).clamp(128, 2048)),
            regex_cache: RegexCache::new(),
            active_matches: SmallVec::new(),
        }
    }

    #[inline]
    pub fn alloc_vertex(&mut self, v: Vertex) -> VertexId {
        self.vertices.alloc(v)
    }

    #[inline]
    pub fn alloc_val(&mut self, value: VertexValue, span: Span) -> VertexId {
        self.vertices.alloc(Vertex::with_value(value, span))
    }

    #[inline]
    pub fn alloc_conjunct(&mut self, conjunct: Conjunct) -> VertexId {
        let mut v = Vertex::new(conjunct.span);
        v.conjuncts.push(conjunct);
        self.vertices.alloc(v)
    }

    #[inline]
    pub fn vertex(&self, id: VertexId) -> &Vertex {
        self.vertices.get(id)
    }

    #[inline]
    pub fn vertex_mut(&mut self, id: VertexId) -> &mut Vertex {
        self.vertices.get_mut(id)
    }

    #[inline]
    pub fn alloc_env(&mut self, frame: EnvFrame) -> EnvId {
        self.envs.alloc(frame)
    }

    #[inline]
    pub fn env(&self, id: EnvId) -> &EnvFrame {
        self.envs.get(id)
    }

    #[inline]
    pub fn env_mut(&mut self, id: EnvId) -> &mut EnvFrame {
        self.envs.get_mut(id)
    }
}

#[test]
fn complete_cross_file_chains_preserve_source_or_sort_a_cycle() {
    use rscue_core::{FileId, FxInterner, Interner, LabelKind};
    let mut names = FxInterner::default();
    let labels = ["z", "a", "m"].map(|s| names.intern_label(s, LabelKind::Regular, None));
    let mut st = StructData::default();
    for label in labels {
        st.ensure_field(label, FieldConstraint::None, || VertexId::from_raw(0));
    }
    for file in [1, 2] {
        st.field_chains.push(FieldChain {
            file: FileId::new(file),
            pos: 0,
            is_explicit: false,
            is_comp: false,
            is_for: false,
            labels: labels.into_iter().collect(),
        });
    }
    assert!(st.compute_export_order(&names).is_empty());
    st.field_chains[1].labels.reverse();
    assert_eq!(st.compute_export_order(&names), [1, 2, 0]);
    st.field_chains[1].labels.pop();
    assert!(st.compute_export_order(&names).is_empty());
}
