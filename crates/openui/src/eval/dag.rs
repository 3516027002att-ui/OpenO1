//! Incremental reactive DAG evaluator with dirty-cone propagation.
//!
//! Avoids `@openuidev/lang-core` `runtime.ts:160-163`'s full-tree re-evaluation
//! on every `$state` or `Query` update:
//! - Maintains compact `BitSet` dirty flags + reverse dependency edges
//!   (`$state -> StmtIdx`, `Query -> StmtIdx`, `StmtIdx -> StmtIdx`).
//! - Performs DFS cycle detection emitting `ErrorCode::QueryCycle`.
//! - Evaluates `@Each` lazily via immutable `Arc<EnvFrame>` linked lists (zero
//!   template AST deep clones). Deferred `Action` nodes capture `Arc<EnvFrame>`
//!   so loop variables freeze while `$state` resolves live.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;

use crate::eval::builtins::{eval_builtin_fn, CollationHook, DefaultCollator, EnvFrame};
use crate::eval::validate::check_component_props;
use crate::eval::value::{
    canonical_query_key, loose_eq, strict_eq, to_boolean, to_num_finite, to_number, to_string_js,
    ActionCall, ActionVal, ComponentNode, Val,
};
use crate::library::LibrarySpec;
use crate::runtime::{Profile, QueryManager, StateStore};
use crate::syntax::ast::{BinaryOp, DataSources, ExprKind, NodeId, Stmt, UnaryOp};
use crate::{Diagnostic, ErrorCode, MAX_EVAL_DEPTH, MAX_EVAL_STEPS};

/// Compact dense bitset for O(1) dirty-cone tracking across statements.
#[derive(Debug, Default, Clone)]
struct BitSet {
    words: Vec<u64>,
}

impl BitSet {
    fn resize(&mut self, bits: usize) {
        let needed = bits.div_ceil(64);
        if self.words.len() != needed {
            self.words.resize(needed, 0);
        }
    }

    fn clear_all(&mut self) {
        self.words.fill(0);
    }

    fn set(&mut self, idx: usize) -> bool {
        let w = idx / 64;
        let b = 1u64 << (idx % 64);
        if w >= self.words.len() {
            self.words.resize(w + 1, 0);
        }
        let prev = self.words[w];
        self.words[w] |= b;
        prev != self.words[w]
    }

    fn is_set(&self, idx: usize) -> bool {
        self.words
            .get(idx / 64)
            .is_some_and(|w| (*w & (1u64 << (idx % 64))) != 0)
    }
}

#[derive(Debug, Clone, Default)]
pub struct PatchSet {
    pub changed_stmts: Vec<String>,
    pub changed_components: Vec<String>,
    pub root_changed: bool,
    pub diagnostics: Vec<Diagnostic>,
}

pub struct DagEvaluator {
    stmts: Vec<Arc<Stmt>>,
    name_to_idx: HashMap<String, usize>,
    state_deps: HashMap<String, Vec<usize>>,
    query_deps: HashMap<String, Vec<usize>>,
    stmt_rdeps: Vec<Vec<usize>>,
    values: Vec<Val>,
    dropped_stmts: Vec<bool>,
    sources: Vec<DataSources>,
    dirty: BitSet,
    topo_order: Vec<usize>,
    in_cycle: Vec<bool>,
    blocked_queries: Vec<bool>,
    root_name: Option<String>,
    /// Tracks `query_stmt_name -> canonical cache key` so host knows what to fetch.
    query_keys: HashMap<String, String>,
}

impl Default for DagEvaluator {
    fn default() -> Self {
        Self::new()
    }
}

impl DagEvaluator {
    pub fn new() -> Self {
        Self {
            stmts: Vec::new(),
            name_to_idx: HashMap::new(),
            state_deps: HashMap::new(),
            query_deps: HashMap::new(),
            stmt_rdeps: Vec::new(),
            values: Vec::new(),
            dropped_stmts: Vec::new(),
            sources: Vec::new(),
            dirty: BitSet::default(),
            topo_order: Vec::new(),
            in_cycle: Vec::new(),
            blocked_queries: Vec::new(),
            root_name: None,
            query_keys: HashMap::new(),
        }
    }

    pub fn query_keys(&self) -> &HashMap<String, String> {
        &self.query_keys
    }

    pub fn value_of(&self, name: &str) -> Option<&Val> {
        self.name_to_idx.get(name).and_then(|&i| self.values.get(i))
    }

    pub fn root_value(&self) -> Option<&Val> {
        let name = self.root_name.as_deref()?;
        self.value_of(name)
    }

    pub fn data_sources_of(&self, name: &str) -> Option<&DataSources> {
        self.name_to_idx.get(name).and_then(|&i| self.sources.get(i))
    }

    pub fn stmt_kind(&self, name: &str) -> Option<&crate::syntax::ast::StmtKind> {
        self.name_to_idx.get(name).map(|&i| &self.stmts[i].kind)
    }

    pub fn stmt_query_tool(&self, name: &str) -> Option<&str> {
        self.name_to_idx
            .get(name)
            .and_then(|&i| self.stmts[i].query_tool.as_deref())
    }

    /// Rebuilds the dependency graph when statements change, initializing `$state`
    /// defaults in `state_store` without clobbering existing user state.
    pub fn load_program(
        &mut self,
        stmts: Vec<Arc<Stmt>>,
        root_name: Option<String>,
        state_store: &mut StateStore,
    ) -> Vec<Diagnostic> {
        self.load_program_with_profile(stmts, root_name, state_store, &Profile::read_only())
    }

    pub fn load_program_with_profile(
        &mut self,
        stmts: Vec<Arc<Stmt>>,
        root_name: Option<String>,
        state_store: &mut StateStore,
        profile: &Profile,
    ) -> Vec<Diagnostic> {
        let n = stmts.len();
        self.stmts = stmts;
        self.root_name = root_name;
        self.name_to_idx.clear();
        self.state_deps.clear();
        self.query_deps.clear();
        self.stmt_rdeps = vec![Vec::new(); n];
        self.values = vec![Val::Null; n];
        self.dropped_stmts = vec![false; n];
        self.sources = vec![DataSources::default(); n];
        self.dirty.clear_all();
        self.dirty.resize(n);
        self.query_keys.clear();
        self.blocked_queries = vec![false; n];

        for (idx, stmt) in self.stmts.iter().enumerate() {
            self.name_to_idx.insert(stmt.name.clone(), idx);
            if stmt.is_query() {
                let blocked = (profile.require_literal_tool_name && !stmt.query_tool_is_literal)
                    || stmt
                        .query_tool
                        .as_deref()
                        .is_none_or(|tool| !profile.is_tool_allowed(tool));
                self.blocked_queries[idx] = blocked;
            }
        }

        for (idx, stmt) in self.stmts.iter().enumerate() {
            for dep_state in &stmt.deps_state {
                self.state_deps
                    .entry(dep_state.clone())
                    .or_default()
                    .push(idx);
            }
            for dep_name in &stmt.deps_stmts {
                if let Some(&dep_idx) = self.name_to_idx.get(dep_name) {
                    self.stmt_rdeps[dep_idx].push(idx);
                    if self.stmts[dep_idx].is_query() {
                        self.query_deps
                            .entry(dep_name.clone())
                            .or_default()
                            .push(idx);
                    }
                }
            }
            self.dirty.set(idx);
        }

        // Cycle detection via Kahn + DFS marking.
        let mut diags = Vec::new();
        let mut indegree = vec![0usize; n];
        for rdeps in &self.stmt_rdeps {
            for &dst in rdeps {
                indegree[dst] += 1;
            }
        }
        let mut q = VecDeque::new();
        for (i, &deg) in indegree.iter().enumerate() {
            if deg == 0 {
                q.push_back(i);
            }
        }
        self.topo_order.clear();
        while let Some(u) = q.pop_front() {
            self.topo_order.push(u);
            for &v in &self.stmt_rdeps[u] {
                indegree[v] -= 1;
                if indegree[v] == 0 {
                    q.push_back(v);
                }
            }
        }
        self.in_cycle = vec![false; n];
        if self.topo_order.len() < n {
            for (i, &deg) in indegree.iter().enumerate() {
                if deg > 0 {
                    self.in_cycle[i] = true;
                    diags.push(
                        Diagnostic::error(
                            ErrorCode::QueryCycle,
                            format!("cyclic dependency involving '{}'", self.stmts[i].name),
                        )
                        .with_stmt(&self.stmts[i].name)
                        .with_span(self.stmts[i].span),
                    );
                }
            }
        }

        // Seed `$state` initial values in topological order.
        // Record `initial` unconditionally even if `state_store` was already hydrated
        // from `state_json`, so `@Reset($var)` restores the DSL default instead of deleting it.
        // Evaluate pure non-state/non-query upstream bindings first so `$x = helper` sees `helper`.
        let collator = DefaultCollator;
        let tmp_lib = LibrarySpec::new("tmp", "0", vec![]);
        for idx in self.topo_order.clone() {
            let stmt = Arc::clone(&self.stmts[idx]);
            if stmt.is_state() {
                let mut steps = 0usize;
                let mut ds = DataSources::default();
                let mut tmp_diags = Vec::new();
                let val = self.eval_expr(
                    &stmt,
                    stmt.expr,
                    None,
                    state_store,
                    &tmp_lib,
                    &collator,
                    0,
                    &mut steps,
                    &mut ds,
                    &mut tmp_diags,
                );
                state_store.record_initial(&stmt.name, val);
                self.values[idx] = state_store.get(&stmt.name).cloned().unwrap_or(Val::Null);
            } else if !stmt.is_query() && stmt.kind != crate::syntax::ast::StmtKind::Mutation {
                let mut steps = 0usize;
                let mut ds = DataSources::default();
                let mut tmp_diags = Vec::new();
                let val = self.eval_expr(
                    &stmt,
                    stmt.expr,
                    None,
                    state_store,
                    &tmp_lib,
                    &collator,
                    0,
                    &mut steps,
                    &mut ds,
                    &mut tmp_diags,
                );
                self.values[idx] = val;
            }
        }
        // Spec §5.1: auto-declare any referenced `$var` that had no explicit `$var = ...`
        // declaration, strictly AFTER declared state statements record their real defaults.
        for dep_state in self.state_deps.keys() {
            state_store.set_initial(dep_state, Val::Null);
        }

        diags
    }

    /// Marks the downstream cone of modified `$state` variables dirty (O(affected)).
    pub fn mark_state_dirty(&mut self, var: &str) {
        let mut queue = VecDeque::new();
        if let Some(users) = self.state_deps.get(var) {
            for &idx in users {
                if self.dirty.set(idx) {
                    queue.push_back(idx);
                }
            }
        }
        self.propagate_dirty(queue);
    }

    /// Marks the downstream cone of a completed/updated `Query` dirty (O(affected)).
    pub fn mark_query_dirty(&mut self, query_name: &str) {
        let mut queue = VecDeque::new();
        if let Some(&qidx) = self.name_to_idx.get(query_name)
            && self.dirty.set(qidx)
        {
            queue.push_back(qidx);
        }
        if let Some(users) = self.query_deps.get(query_name) {
            for &idx in users {
                if self.dirty.set(idx) {
                    queue.push_back(idx);
                }
            }
        }
        self.propagate_dirty(queue);
    }

    fn propagate_dirty(&mut self, mut queue: VecDeque<usize>) {
        while let Some(u) = queue.pop_front() {
            for &v in &self.stmt_rdeps[u] {
                if self.dirty.set(v) {
                    queue.push_back(v);
                }
            }
        }
    }

    /// Re-evaluates ONLY dirty statements in topological order and returns a `PatchSet`.
    pub fn eval_dirty(
        &mut self,
        state_store: &StateStore,
        queries: &mut QueryManager,
        lib: &LibrarySpec,
        collator: &dyn CollationHook,
    ) -> PatchSet {
        let mut patch = PatchSet::default();
        let mut steps = 0usize;

        for idx in self.topo_order.clone() {
            if !self.dirty.is_set(idx) || self.in_cycle[idx] {
                continue;
            }
            let stmt = Arc::clone(&self.stmts[idx]);
            if stmt.is_state() {
                let val = state_store
                    .get(&stmt.name)
                    .cloned()
                    .unwrap_or(Val::Null);
                self.values[idx] = val;
                let mut ds = DataSources::default();
                ds.state.insert(stmt.name.clone());
                self.sources[idx] = ds;
                patch.changed_stmts.push(stmt.name.clone());
                continue;
            }

            let mut ds = DataSources::default();
            let mut stmt_dropped = false;
            let val = if stmt.is_query() {
                if self.blocked_queries.get(idx).copied().unwrap_or(false) {
                    Val::Null
                } else {
                    self.eval_query_stmt(
                        &stmt,
                        state_store,
                        queries,
                        lib,
                        collator,
                        &mut steps,
                        &mut ds,
                        &mut patch.diagnostics,
                    )
                }
            } else {
                self.eval_expr_inner(
                    &stmt,
                    stmt.expr,
                    None,
                    state_store,
                    lib,
                    collator,
                    0,
                    &mut steps,
                    &mut ds,
                    &mut patch.diagnostics,
                    &mut stmt_dropped,
                )
            };

            if let Val::Component(c) = &val {
                patch.changed_components.push(c.id.clone());
            }
            if self.root_name.as_deref() == Some(stmt.name.as_str()) {
                patch.root_changed = true;
            }
            self.values[idx] = val;
            self.dropped_stmts[idx] = stmt_dropped;
            self.sources[idx] = ds;
            patch.changed_stmts.push(stmt.name.clone());
        }

        self.dirty.clear_all();
        patch
    }

    #[allow(clippy::too_many_arguments)]
    fn eval_query_stmt(
        &mut self,
        stmt: &Arc<Stmt>,
        state_store: &StateStore,
        queries: &mut QueryManager,
        lib: &LibrarySpec,
        collator: &dyn CollationHook,
        steps: &mut usize,
        ds: &mut DataSources,
        diags: &mut Vec<Diagnostic>,
    ) -> Val {
        let ExprKind::Call { args, .. } = &stmt.arena.get(stmt.expr).kind else {
            return Val::Null;
        };
        let tool_val = args
            .first()
            .map(|&id| {
                self.eval_expr(stmt, id, None, state_store, lib, collator, 1, steps, ds, diags)
            })
            .unwrap_or(Val::Null);
        let arg_obj = args
            .get(1)
            .map(|&id| {
                self.eval_expr(stmt, id, None, state_store, lib, collator, 1, steps, ds, diags)
            })
            .unwrap_or_else(|| Val::Obj(Arc::new(BTreeMap::new())));
        let fallback = args
            .get(2)
            .map(|&id| {
                self.eval_expr(stmt, id, None, state_store, lib, collator, 1, steps, ds, diags)
            })
            .unwrap_or(Val::Null);

        let tool_name = to_string_js(&tool_val);
        let cache_key = canonical_query_key(&tool_name, &arg_obj);
        self.query_keys.insert(stmt.name.clone(), cache_key.clone());
        ds.queries.insert(stmt.name.clone());

        if let Some(entry) = queries.get_or_enqueue(&cache_key, &stmt.name, &tool_name, arg_obj.to_json())
        {
            return entry;
        }
        fallback
    }

    /// Evaluates a single AST node against live `state_store` + frozen `env` snapshot.
    /// Used by `OpenUiRuntimeDoc::invoke_action` so deferred actions observe live `$state`
    /// and sequential `@Set`/`@Reset` mutations while keeping `@Each` loop variables frozen.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn eval_expr_live(
        &self,
        stmt: &Arc<Stmt>,
        node_id: NodeId,
        env: Option<&Arc<EnvFrame>>,
        state_store: &StateStore,
        lib: &LibrarySpec,
        collator: &dyn CollationHook,
        diags: &mut Vec<Diagnostic>,
    ) -> Val {
        let mut steps = 0usize;
        let mut ds = DataSources::default();
        self.eval_expr(
            stmt, node_id, env, state_store, lib, collator, 0, &mut steps, &mut ds, diags,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn eval_expr(
        &self,
        stmt: &Arc<Stmt>,
        node_id: NodeId,
        env: Option<&Arc<EnvFrame>>,
        state_store: &StateStore,
        lib: &LibrarySpec,
        collator: &dyn CollationHook,
        depth: usize,
        steps: &mut usize,
        ds: &mut DataSources,
        diags: &mut Vec<Diagnostic>,
    ) -> Val {
        let mut dropped = false;
        self.eval_expr_inner(
            stmt,
            node_id,
            env,
            state_store,
            lib,
            collator,
            depth,
            steps,
            ds,
            diags,
            &mut dropped,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn eval_expr_inner(
        &self,
        stmt: &Arc<Stmt>,
        node_id: NodeId,
        env: Option<&Arc<EnvFrame>>,
        state_store: &StateStore,
        lib: &LibrarySpec,
        collator: &dyn CollationHook,
        depth: usize,
        steps: &mut usize,
        ds: &mut DataSources,
        diags: &mut Vec<Diagnostic>,
        dropped: &mut bool,
    ) -> Val {
        *steps = steps.saturating_add(1);
        if *steps > MAX_EVAL_STEPS {
            diags.push(
                Diagnostic::error(
                    ErrorCode::RuntimeError,
                    format!("evaluation step limit ({MAX_EVAL_STEPS}) exceeded"),
                )
                .with_stmt(&stmt.name),
            );
            return Val::Null;
        }
        if depth > MAX_EVAL_DEPTH {
            diags.push(
                Diagnostic::error(
                    ErrorCode::TooDeep,
                    format!("evaluation depth limit ({MAX_EVAL_DEPTH}) exceeded"),
                )
                .with_stmt(&stmt.name),
            );
            return Val::Null;
        }

        let expr = stmt.arena.get(node_id);
        match &expr.kind {
            ExprKind::Null => Val::Null,
            ExprKind::Bool(b) => Val::Bool(*b),
            ExprKind::Num(n) => Val::Num(*n),
            ExprKind::Str(s) => Val::Str(Arc::from(s.as_str())),
            ExprKind::Ident(name) => {
                if name.starts_with('$') {
                    ds.state.insert(name.clone());
                    return state_store.get(name).cloned().unwrap_or(Val::Null);
                }
                if let Some(bound) = EnvFrame::lookup(env.map(Arc::as_ref), name) {
                    return bound.clone();
                }
                if let Some(&idx) = self.name_to_idx.get(name) {
                    if self.stmts[idx].is_query() {
                        ds.queries.insert(name.clone());
                    } else {
                        ds.via.insert(name.clone());
                        ds.merge_from(&self.sources[idx]);
                    }
                    if self.dropped_stmts.get(idx).copied().unwrap_or(false) {
                        *dropped = true;
                    }
                    return self.values[idx].clone();
                }
                // Unresolved bare statement reference: null in expressions, dropped in arrays.
                *dropped = true;
                Val::Null
            }
            ExprKind::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                for &id in items {
                    let mut item_dropped = false;
                    let val = self.eval_expr_inner(
                        stmt,
                        id,
                        env,
                        state_store,
                        lib,
                        collator,
                        depth + 1,
                        steps,
                        ds,
                        diags,
                        &mut item_dropped,
                    );
                    if !item_dropped {
                        out.push(val);
                    }
                }
                Val::Arr(out.into())
            }
            ExprKind::Object(entries) => {
                let mut map = BTreeMap::new();
                for (k, id) in entries {
                    let v = self.eval_expr(
                        stmt, *id, env, state_store, lib, collator, depth + 1, steps, ds, diags,
                    );
                    map.insert(k.clone(), v);
                }
                Val::Obj(Arc::new(map))
            }
            ExprKind::Member { target, field } => {
                let tgt = self.eval_expr(
                    stmt, *target, env, state_store, lib, collator, depth + 1, steps, ds, diags,
                );
                match tgt {
                    Val::Obj(map) => map.get(field).cloned().unwrap_or(Val::Null),
                    Val::Arr(items) if field == "length" => Val::Num(items.len() as f64),
                    // Spec §3.3: `a.b` on an array plucks `b` (or numeric index) from each element.
                    Val::Arr(items) => {
                        let num_idx = field.parse::<usize>().ok();
                        let plucked: Vec<Val> = items
                            .iter()
                            .map(|el| match el {
                                Val::Obj(map) => map.get(field).cloned().unwrap_or(Val::Null),
                                Val::Arr(sub) => num_idx
                                    .and_then(|i| sub.get(i))
                                    .cloned()
                                    .unwrap_or(Val::Null),
                                _ => Val::Null,
                            })
                            .collect();
                        Val::Arr(plucked.into())
                    }
                    Val::Str(s) if field == "length" => Val::Num(s.chars().count() as f64),
                    _ => Val::Null,
                }
            }
            ExprKind::Index { target, index } => {
                let tgt = self.eval_expr(
                    stmt, *target, env, state_store, lib, collator, depth + 1, steps, ds, diags,
                );
                let idx_val = self.eval_expr(
                    stmt, *index, env, state_store, lib, collator, depth + 1, steps, ds, diags,
                );
                match tgt {
                    Val::Arr(items) => {
                        let i = to_number(&idx_val);
                        if i.is_finite() && i >= 0.0 && i.fract() == 0.0 {
                            items.get(i as usize).cloned().unwrap_or(Val::Null)
                        } else {
                            Val::Null
                        }
                    }
                    Val::Obj(map) => {
                        if idx_val.is_null() {
                            Val::Null
                        } else {
                            let key = to_string_js(&idx_val);
                            map.get(&key).cloned().unwrap_or(Val::Null)
                        }
                    }
                    _ => Val::Null,
                }
            }
            ExprKind::Unary { op, operand } => {
                let v = self.eval_expr(
                    stmt, *operand, env, state_store, lib, collator, depth + 1, steps, ds, diags,
                );
                match op {
                    UnaryOp::Not => Val::Bool(!to_boolean(&v)),
                    UnaryOp::Neg => {
                        let n = -to_num_finite(&v);
                        Val::Num(if n == 0.0 { 0.0 } else { n })
                    }
                    UnaryOp::Pos => Val::Num(to_num_finite(&v)),
                }
            }
            ExprKind::Binary { op, left, right } => {
                // Short-circuit logical operators.
                let lv = self.eval_expr(
                    stmt, *left, env, state_store, lib, collator, depth + 1, steps, ds, diags,
                );
                match op {
                    BinaryOp::And => {
                        return if !to_boolean(&lv) {
                            lv
                        } else {
                            self.eval_expr(
                                stmt, *right, env, state_store, lib, collator, depth + 1, steps,
                                ds, diags,
                            )
                        };
                    }
                    BinaryOp::Or => {
                        return if to_boolean(&lv) {
                            lv
                        } else {
                            self.eval_expr(
                                stmt, *right, env, state_store, lib, collator, depth + 1, steps,
                                ds, diags,
                            )
                        };
                    }
                    BinaryOp::Nullish => {
                        return if !lv.is_null() {
                            lv
                        } else {
                            self.eval_expr(
                                stmt, *right, env, state_store, lib, collator, depth + 1, steps,
                                ds, diags,
                            )
                        };
                    }
                    _ => {}
                }
                let rv = self.eval_expr(
                    stmt, *right, env, state_store, lib, collator, depth + 1, steps, ds, diags,
                );
                eval_binary(*op, &lv, &rv)
            }
            ExprKind::Ternary {
                cond,
                then_branch,
                else_branch,
            } => {
                let cv = self.eval_expr(
                    stmt, *cond, env, state_store, lib, collator, depth + 1, steps, ds, diags,
                );
                let branch = if to_boolean(&cv) {
                    *then_branch
                } else {
                    *else_branch
                };
                self.eval_expr(
                    stmt, branch, env, state_store, lib, collator, depth + 1, steps, ds, diags,
                )
            }
            ExprKind::Call { callee, args } => {
                // Lazy `@Each(items, varName, bodyExpr)` using immutable `Arc<EnvFrame>`.
                if callee == "@Each" {
                    let Some(&items_id) = args.first() else {
                        return Val::Arr(Arc::from([]));
                    };
                    let var_name = args
                        .get(1)
                        .and_then(|&id| match &stmt.arena.get(id).kind {
                            ExprKind::Ident(s) | ExprKind::Str(s) => Some(s.clone()),
                            _ => None,
                        })
                        .unwrap_or_else(|| "item".into());
                    let Some(&body_id) = args.get(2) else {
                        return Val::Arr(Arc::from([]));
                    };
                    let items = self.eval_expr(
                        stmt, items_id, env, state_store, lib, collator, depth + 1, steps, ds,
                        diags,
                    );
                    let Some(slice) = items.as_array() else {
                        return Val::Arr(Arc::from([]));
                    };
                    let mut out = Vec::with_capacity(slice.len());
                    for item in slice {
                        let frame = EnvFrame::extend(env.cloned(), var_name.clone(), item.clone());
                        out.push(self.eval_expr(
                            stmt,
                            body_id,
                            Some(&frame),
                            state_store,
                            lib,
                            collator,
                            depth + 1,
                            steps,
                            ds,
                            diags,
                        ));
                    }
                    return Val::Arr(out.into());
                }

                // Deferred `Action([@Set(...), @ToAssistant(...)])` captures `Arc<EnvFrame>` in O(1)
                // and keeps AST handles so `$state` resolves live at click time.
                if callee == "Action" {
                    let mut action_steps = Vec::new();
                    if let Some(&first_id) = args.first() {
                        match &stmt.arena.get(first_id).kind {
                            ExprKind::Array(list) => {
                                for &step_id in list {
                                    if let Some(call) = Self::capture_action_step(stmt, step_id) {
                                        action_steps.push(call);
                                    }
                                }
                            }
                            _ => {
                                if let Some(call) = Self::capture_action_step(stmt, first_id) {
                                    action_steps.push(call);
                                }
                            }
                        }
                    }
                    return Val::Action(Arc::new(ActionVal {
                        steps: action_steps,
                        env: env.cloned(),
                    }));
                }

                // Single action call used directly as prop (`onClick = @Set($x, 1)`).
                if callee.starts_with('@')
                    && crate::eval::builtins::is_builtin_action(callee)
                {
                    return Val::Action(Arc::new(ActionVal {
                        steps: vec![ActionCall {
                            kind: callee.clone(),
                            args: Vec::new(),
                            deferred: Some((Arc::clone(stmt), args.clone())),
                        }],
                        env: env.cloned(),
                    }));
                }

                let mut state_bindings = BTreeMap::new();
                if let Some(def) = lib.get(callee) {
                    for (i, &aid) in args.iter().enumerate() {
                        if let Some(pdef) = def.props.get(i)
                            && let ExprKind::Ident(s) = &stmt.arena.get(aid).kind
                            && s.starts_with('$')
                        {
                            state_bindings.insert(pdef.name.clone(), s.clone());
                        }
                    }
                }

                let mut evaled_args = Vec::with_capacity(args.len());
                for &aid in args {
                    evaled_args.push(self.eval_expr(
                        stmt, aid, env, state_store, lib, collator, depth + 1, steps, ds, diags,
                    ));
                }

                if callee.starts_with('@') {
                    // `validate_program` already emitted `UnknownFunction` for unknown builtins.
                    return match eval_builtin_fn(callee, &evaled_args, collator) {
                        Ok(v) => v,
                        Err(_) => Val::Null,
                    };
                }

                if matches!(callee.as_str(), "Query" | "Mutation") {
                    // Inline Query/Mutation evaluates to nothing (spec §2.1).
                    *dropped = true;
                    return Val::Null;
                }

                let comp_id = expr
                    .component_id
                    .clone()
                    .unwrap_or_else(|| stmt.name.clone());
                let Some(props) = check_component_props(
                    &stmt.name,
                    callee,
                    &comp_id,
                    &evaled_args,
                    lib,
                    expr.span,
                    diags,
                ) else {
                    *dropped = true;
                    return Val::Null;
                };
                Val::Component(Arc::new(ComponentNode {
                    id: comp_id,
                    name: callee.clone(),
                    props,
                    state_bindings,
                    raw_args: evaled_args,
                    span: expr.span,
                    data_sources: ds.clone(),
                }))
            }
        }
    }

    fn capture_action_step(stmt: &Arc<Stmt>, step_id: NodeId) -> Option<ActionCall> {
        let ExprKind::Call { callee, args } = &stmt.arena.get(step_id).kind else {
            return None;
        };
        Some(ActionCall {
            kind: callee.clone(),
            args: Vec::new(),
            deferred: Some((Arc::clone(stmt), args.clone())),
        })
    }
}

fn to_concat_str(v: &Val) -> String {
    if v.is_null() {
        String::new()
    } else {
        to_string_js(v)
    }
}

fn eval_binary(op: BinaryOp, lv: &Val, rv: &Val) -> Val {
    match op {
        BinaryOp::Add => {
            if matches!(lv, Val::Str(_)) || matches!(rv, Val::Str(_)) {
                Val::str(format!("{}{}", to_concat_str(lv), to_concat_str(rv)))
            } else {
                Val::Num(to_num_finite(lv) + to_num_finite(rv))
            }
        }
        BinaryOp::Sub => Val::Num(to_num_finite(lv) - to_num_finite(rv)),
        BinaryOp::Mul => Val::Num(to_num_finite(lv) * to_num_finite(rv)),
        BinaryOp::Div => {
            let d = to_num_finite(rv);
            if d == 0.0 {
                Val::Num(0.0)
            } else {
                Val::Num(to_num_finite(lv) / d)
            }
        }
        BinaryOp::Rem => {
            let d = to_num_finite(rv);
            if d == 0.0 {
                Val::Num(0.0)
            } else {
                Val::Num(to_num_finite(lv) % d)
            }
        }
        BinaryOp::Eq => Val::Bool(loose_eq(lv, rv)),
        BinaryOp::Neq => Val::Bool(!loose_eq(lv, rv)),
        BinaryOp::StrictEq => Val::Bool(strict_eq(lv, rv)),
        BinaryOp::StrictNeq => Val::Bool(!strict_eq(lv, rv)),
        BinaryOp::Lt => Val::Bool(to_num_finite(lv) < to_num_finite(rv)),
        BinaryOp::Lte => Val::Bool(to_num_finite(lv) <= to_num_finite(rv)),
        BinaryOp::Gt => Val::Bool(to_num_finite(lv) > to_num_finite(rv)),
        BinaryOp::Gte => Val::Bool(to_num_finite(lv) >= to_num_finite(rv)),
        BinaryOp::And | BinaryOp::Or | BinaryOp::Nullish => unreachable!("short-circuited"),
    }
}
