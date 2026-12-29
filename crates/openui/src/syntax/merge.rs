//! Atomic Edit Mode patch merge aligned with `@openuidev/lang-core@1.4.2`
//! (`merge.ts`, PR #2048).
//!
//! BFS reachability roots include **both** the entry root statement (e.g. `root`)
//! **and** all `$` state declarations, so reactive state variables referenced
//! solely via deferred actions or dynamic paths are never erroneously GC'd.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::hash::slice_hash;
use crate::syntax::ast::Stmt;
use crate::syntax::stream::{ParseMode, StreamParser};
use crate::{Diagnostic, OpenUiError};

#[derive(Debug, Clone)]
pub struct MergeResult {
    pub source_text: String,
    pub removed_statements: Vec<String>,
    pub updated_statements: Vec<String>,
    pub diagnostics: Vec<Diagnostic>,
}

/// Atomically merges `patch_source` into `base_source`, optionally guarding a
/// Visual-to-Source annotation with `(component_id, expected_slice_hash)` CAS.
pub fn merge_patch(
    base_source: &str,
    patch_source: &str,
    root_id: &str,
    cas_target: Option<(&str, &str)>,
) -> Result<MergeResult, OpenUiError> {
    let mut base_parser = StreamParser::new(ParseMode::OpenUiOnly);
    base_parser.set_source(base_source);

    if let Some((component_id, expected_hash)) = cas_target {
        let actual_slice = find_component_slice(base_source, base_parser.statements(), component_id);
        let actual_hash = slice_hash(actual_slice.unwrap_or(""));
        if actual_hash != expected_hash {
            return Err(OpenUiError::SliceHashMismatch {
                component_id: component_id.to_owned(),
                expected: expected_hash.to_owned(),
                actual: actual_hash,
            });
        }
    }

    let effective_patch_mode = if patch_source.contains("```") {
        let split = crate::syntax::markers::extract_readable_text(patch_source);
        if !split.blocks.is_empty() {
            ParseMode::AutoFenced
        } else {
            ParseMode::OpenUiOnly
        }
    } else {
        ParseMode::OpenUiOnly
    };
    let mut patch_parser = StreamParser::new(effective_patch_mode);
    patch_parser.set_source(patch_source);
    let mut diagnostics = patch_parser.diagnostics().to_vec();

    // Preserve deterministic declaration order using BTreeMap only for lookups + ordered Vec.
    let mut order: Vec<String> = Vec::new();
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    let mut deps: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut state_names: BTreeSet<String> = BTreeSet::new();

    for stmt in base_parser.statements() {
        if !map.contains_key(&stmt.name) {
            order.push(stmt.name.clone());
        }
        map.insert(stmt.name.clone(), stmt.raw_text.clone());
        let mut all_deps = stmt.deps_stmts.clone();
        all_deps.extend(stmt.deps_state.iter().cloned());
        deps.insert(stmt.name.clone(), all_deps);
        if stmt.is_state() || stmt.name.starts_with('$') {
            state_names.insert(stmt.name.clone());
        }
    }

    let mut updated_statements = Vec::new();
    let mut deleted_statements: BTreeSet<String> = BTreeSet::new();
    for stmt in patch_parser.statements() {
        // Spec §7: top-level `name = null` in a patch deletes the statement (including `$state`).
        if matches!(stmt.arena.get(stmt.expr).kind, crate::syntax::ast::ExprKind::Null) {
            map.remove(&stmt.name);
            deps.remove(&stmt.name);
            state_names.remove(&stmt.name);
            order.retain(|n| n != &stmt.name);
            deleted_statements.insert(stmt.name.clone());
            updated_statements.push(stmt.name.clone());
            continue;
        }
        if !map.contains_key(&stmt.name) {
            order.push(stmt.name.clone());
        }
        map.insert(stmt.name.clone(), stmt.raw_text.clone());
        let mut all_deps = stmt.deps_stmts.clone();
        all_deps.extend(stmt.deps_state.iter().cloned());
        deps.insert(stmt.name.clone(), all_deps);
        if stmt.is_state() || stmt.name.starts_with('$') {
            state_names.insert(stmt.name.clone());
        }
        updated_statements.push(stmt.name.clone());
    }

    // Spec §7 + PR #2048: only GC when explicit `root_id` exists; when it does,
    // BFS reachability keeps `root_id`, all `$state` declarations, and their deps.
    let mut reachable: BTreeSet<String> = BTreeSet::new();
    if map.contains_key(root_id) {
        let mut queue: VecDeque<String> = VecDeque::new();
        reachable.insert(root_id.to_owned());
        queue.push_back(root_id.to_owned());
        for s in &state_names {
            if reachable.insert(s.clone()) {
                queue.push_back(s.clone());
            }
        }
        while let Some(name) = queue.pop_front() {
            if let Some(children) = deps.get(&name) {
                for dep in children {
                    if map.contains_key(dep) && reachable.insert(dep.clone()) {
                        queue.push_back(dep.clone());
                    }
                }
            }
        }
    } else {
        reachable.extend(order.iter().cloned());
    }

    let mut out_lines = Vec::new();
    let mut removed_statements: Vec<String> = deleted_statements.into_iter().collect();
    for name in order {
        if reachable.contains(&name) {
            if let Some(raw) = map.get(&name) {
                out_lines.push(raw.as_str());
            }
        } else {
            removed_statements.push(name);
        }
    }

    // Validate merged output produces clean diagnostics.
    let merged = out_lines.join("\n");
    let mut verify = StreamParser::new(ParseMode::OpenUiOnly);
    verify.set_source(&merged);
    diagnostics.extend(verify.diagnostics().iter().cloned());

    Ok(MergeResult {
        source_text: merged,
        removed_statements,
        updated_statements,
        diagnostics,
    })
}

/// Finds the raw source slice for a component ID inside parsed statements.
pub fn find_component_slice<'a>(
    source: &'a str,
    stmts: &[std::sync::Arc<Stmt>],
    component_id: &str,
) -> Option<&'a str> {
    for stmt in stmts {
        for expr in &stmt.arena.nodes {
            if expr.component_id.as_deref() == Some(component_id) {
                return expr.span.slice(source);
            }
        }
    }
    None
}
