//! Schema validation aligned with `@openuidev/lang-core@1.4.2` (`validation.ts:285-299`).
//!
//! Key semantics:
//! - Required **nullable** prop with explicit `null` is **allowed**.
//! - Optional / defaulted **nullable** prop preserves explicit `null` instead of coercing to default.
//! - Missing explicit `root` falls back to first non-state statement with `no-root` **warning**.

use std::sync::Arc;

use crate::eval::builtins::{is_builtin_action, is_builtin_function};
use crate::eval::value::Val;
use crate::library::{LibrarySpec, PropType};
use crate::runtime::Profile;
use crate::syntax::ast::{ExprKind, Stmt, StmtKind};
use crate::{Diagnostic, ErrorCode};

pub fn validate_program(
    stmts: &[Arc<Stmt>],
    lib: &LibrarySpec,
    profile: &Profile,
    root_name: &str,
) -> (Option<String>, Vec<Diagnostic>) {
    let mut diags = Vec::new();

    // Entry resolution per spec §2.2:
    // 1. Explicit `root` statement (never falls back even if non-component).
    // 2. First non-state value statement whose top-level expr calls `lib.root`.
    // 3. Otherwise fatal `no-root` (no entry).
    let explicit_root = stmts.iter().find(|s| s.name == root_name && !s.is_state());
    let resolved_root = if let Some(r) = explicit_root {
        Some(r.name.clone())
    } else if let Some(root_comp) = lib.root.as_deref()
        && let Some(fallback) = stmts.iter().find(|s| {
            !s.is_state()
                && !s.is_query()
                && s.kind != StmtKind::Mutation
                && matches!(&s.arena.get(s.expr).kind, ExprKind::Call { callee, .. } if callee == root_comp)
        })
    {
        diags.push(
            Diagnostic::warning(
                ErrorCode::NoRoot,
                format!("no explicit `{root_name}` statement; falling back to `{}`", fallback.name),
            )
            .with_stmt(&fallback.name)
            .with_span(fallback.span),
        );
        Some(fallback.name.clone())
    } else {
        diags.push(Diagnostic::error(
            ErrorCode::NoRoot,
            "document contains no renderable root statement",
        ));
        None
    };

    for stmt in stmts {
        // Static profile guards (read_only forbids Mutation, @Run, non-literal Query tool names).
        if stmt.kind == StmtKind::Mutation && !profile.allow_mutations {
            diags.push(
                Diagnostic::error(
                    ErrorCode::NotAllowed,
                    "Mutation(...) is disabled in read_only profile",
                )
                .with_stmt(&stmt.name)
                .with_span(stmt.span),
            );
        }
        if stmt.uses_run_action && !profile.allow_run_action {
            diags.push(
                Diagnostic::error(
                    ErrorCode::NotAllowed,
                    "@Run(...) is disabled in read_only profile",
                )
                .with_stmt(&stmt.name)
                .with_span(stmt.span),
            );
        }
        if stmt.kind == StmtKind::Query {
            if profile.require_literal_tool_name && !stmt.query_tool_is_literal {
                diags.push(
                    Diagnostic::error(
                        ErrorCode::NotAllowed,
                        "Query first argument must be a string literal tool name",
                    )
                    .with_stmt(&stmt.name)
                    .with_span(stmt.span),
                );
            } else if let Some(tool) = &stmt.query_tool
                && !profile.is_tool_allowed(tool)
            {
                diags.push(
                    Diagnostic::error(
                        ErrorCode::UnknownTool,
                        format!("Query tool '{tool}' is not in the host allowlist"),
                    )
                    .with_stmt(&stmt.name)
                    .with_span(stmt.span),
                );
            }
        }

        // Track which AST nodes sit in computed expressions (binary/unary/ternary/object/index)
        // vs direct value positions (statement RHS, array elements, component arguments).
        // Per spec §2.1, inline Query/Mutation inside a computed expression evaluates to null
        // with NO `inline-reserved` error.
        let mut computed_nodes = vec![false; stmt.arena.nodes.len()];
        mark_computed_nodes(&stmt.arena, stmt.expr, false, &mut computed_nodes);

        // Component & builtin existence checks.
        for (node_idx, expr) in stmt.arena.nodes.iter().enumerate() {
            if let ExprKind::Call { callee, args } = &expr.kind {
                if callee.starts_with('@') {
                    if !is_builtin_function(callee) && !is_builtin_action(callee) {
                        diags.push(
                            Diagnostic::error(
                                ErrorCode::UnknownFunction,
                                format!("unknown built-in '{callee}'"),
                            )
                            .with_stmt(&stmt.name)
                            .with_span(expr.span),
                        );
                    }
                    continue;
                }
                if matches!(callee.as_str(), "Query" | "Mutation") {
                    if crate::syntax::ast::NodeId(node_idx as u32) != stmt.expr
                        && !computed_nodes[node_idx]
                    {
                        diags.push(
                            Diagnostic::error(
                                ErrorCode::InlineReserved,
                                format!("'{callee}' cannot be used inline"),
                            )
                            .with_stmt(&stmt.name)
                            .with_span(expr.span),
                        );
                    }
                    continue;
                }
                if callee == "Action" {
                    continue;
                }
                let Some(def) = lib.get(callee) else {
                    diags.push(
                        Diagnostic::error(
                            ErrorCode::UnknownComponent,
                            format!("unknown component '{callee}'"),
                        )
                        .with_stmt(&stmt.name)
                        .with_span(expr.span),
                    );
                    continue;
                };
                if def.inline_reserved && crate::syntax::ast::NodeId(node_idx as u32) != stmt.expr {
                    diags.push(
                        Diagnostic::error(
                            ErrorCode::InlineReserved,
                            format!("component '{callee}' cannot be used inline"),
                        )
                        .with_stmt(&stmt.name)
                        .with_span(expr.span),
                    );
                }
                if args.len() > def.props.len() {
                    diags.push(
                        Diagnostic::error(
                            ErrorCode::ExcessArgs,
                            format!(
                                "component '{callee}' expects at most {} argument(s), got {}",
                                def.props.len(),
                                args.len()
                            ),
                        )
                        .with_stmt(&stmt.name)
                        .with_span(expr.span),
                    );
                }
                for (idx, prop) in def.props.iter().enumerate() {
                    if idx >= args.len() && prop.required && prop.default.is_none() {
                        diags.push(
                            Diagnostic::error(
                                ErrorCode::MissingRequired,
                                format!("component '{callee}' missing required prop '{}'", prop.name),
                            )
                            .with_stmt(&stmt.name)
                            .with_span(expr.span),
                        );
                    }
                }
            }
        }
    }

    (resolved_root, diags)
}

/// Validates evaluated props on a concrete component invocation (`lang-core@1.4.2`).
/// Returns `None` when a required prop is missing, non-nullable `null`, or mismatched
/// (so the caller drops the component instead of rendering a broken shell).
pub fn check_component_props(
    stmt_name: &str,
    comp_name: &str,
    comp_id: &str,
    args: &[Val],
    lib: &LibrarySpec,
    span: crate::syntax::ast::Span,
    diags: &mut Vec<Diagnostic>,
) -> Option<std::collections::BTreeMap<String, Val>> {
    let mut props = std::collections::BTreeMap::new();
    let def = lib.get(comp_name)?;

    for (i, pdef) in def.props.iter().enumerate() {
        let supplied = args.get(i);
        match supplied {
            Some(Val::Null) => {
                // `lang-core@1.4.2`: required nullable explicit `null` is allowed;
                // defaulted nullable preserves explicit `null` rather than overwriting with default.
                if pdef.nullable {
                    props.insert(pdef.name.clone(), Val::Null);
                } else if pdef.required {
                    if let Some(default) = &pdef.default {
                        diags.push(
                            Diagnostic::error(
                                ErrorCode::NullRequired,
                                format!("component '{comp_name}' prop '{}' cannot be null", pdef.name),
                            )
                            .with_stmt(stmt_name)
                            .with_component(comp_id)
                            .with_span(span),
                        );
                        props.insert(pdef.name.clone(), Val::from_json(default));
                    } else {
                        diags.push(
                            Diagnostic::error(
                                ErrorCode::NullRequired,
                                format!("component '{comp_name}' prop '{}' cannot be null", pdef.name),
                            )
                            .with_stmt(stmt_name)
                            .with_component(comp_id)
                            .with_span(span),
                        );
                        return None;
                    }
                } else {
                    props.insert(pdef.name.clone(), Val::Null);
                }
            }
            Some(val) => {
                if let PropType::Array { item } = &pdef.ty
                    && let Val::Arr(items) = val
                    && is_component_prop_type(item)
                {
                    let mut clean = Vec::with_capacity(items.len());
                    for el in items.iter() {
                        if el.is_null() || matches_prop_type(el, item) {
                            clean.push(el.clone());
                        } else {
                            diags.push(
                                Diagnostic::error(
                                    ErrorCode::TypeMismatch,
                                    format!(
                                        "component '{comp_name}' prop '{}' item expected {}, got {}",
                                        pdef.name,
                                        item.signature(),
                                        el.type_name()
                                    ),
                                )
                                .with_stmt(stmt_name)
                                .with_component(comp_id)
                                .with_span(span),
                            );
                        }
                    }
                    props.insert(pdef.name.clone(), Val::Arr(clean.into()));
                    continue;
                }
                if !matches_prop_type(val, &pdef.ty) {
                    diags.push(
                        Diagnostic::error(
                            ErrorCode::TypeMismatch,
                            format!(
                                "component '{comp_name}' prop '{}' expected {}, got {}",
                                pdef.name,
                                pdef.ty.signature(),
                                val.type_name()
                            ),
                        )
                        .with_stmt(stmt_name)
                        .with_component(comp_id)
                        .with_span(span),
                    );
                    if let Some(default) = &pdef.default {
                        props.insert(pdef.name.clone(), Val::from_json(default));
                    } else if pdef.required {
                        return None;
                    }
                    // Optional prop with type mismatch is omitted cleanly (`errors/007`, `errors/008`).
                } else {
                    props.insert(pdef.name.clone(), val.clone());
                }
            }
            None => {
                if let Some(default) = &pdef.default {
                    props.insert(pdef.name.clone(), Val::from_json(default));
                } else if pdef.required {
                    return None;
                }
            }
        }
    }
    Some(props)
}

fn is_component_prop_type(ty: &PropType) -> bool {
    match ty {
        PropType::Component { .. } => true,
        PropType::Union { options } => {
            !options.is_empty() && options.iter().all(is_component_prop_type)
        }
        _ => false,
    }
}

fn mark_computed_nodes(
    arena: &crate::syntax::ast::ExprArena,
    node_id: crate::syntax::ast::NodeId,
    in_computed: bool,
    out: &mut [bool],
) {
    let idx = node_id.0 as usize;
    if idx >= out.len() {
        return;
    }
    if in_computed {
        out[idx] = true;
    }
    match &arena.get(node_id).kind {
        ExprKind::Array(items) => {
            for &id in items {
                mark_computed_nodes(arena, id, in_computed, out);
            }
        }
        ExprKind::Object(entries) => {
            for (_, id) in entries {
                mark_computed_nodes(arena, *id, true, out);
            }
        }
        ExprKind::Call { callee, args } => {
            let child_computed = in_computed || callee.starts_with('@') || matches!(callee.as_str(), "Query" | "Mutation");
            for &id in args {
                mark_computed_nodes(arena, id, child_computed, out);
            }
        }
        ExprKind::Member { target, .. } => mark_computed_nodes(arena, *target, true, out),
        ExprKind::Index { target, index } => {
            mark_computed_nodes(arena, *target, true, out);
            mark_computed_nodes(arena, *index, true, out);
        }
        ExprKind::Unary { operand, .. } => mark_computed_nodes(arena, *operand, true, out),
        ExprKind::Binary { left, right, .. } => {
            mark_computed_nodes(arena, *left, true, out);
            mark_computed_nodes(arena, *right, true, out);
        }
        ExprKind::Ternary {
            cond,
            then_branch,
            else_branch,
        } => {
            mark_computed_nodes(arena, *cond, true, out);
            mark_computed_nodes(arena, *then_branch, true, out);
            mark_computed_nodes(arena, *else_branch, true, out);
        }
        ExprKind::Null | ExprKind::Bool(_) | ExprKind::Num(_) | ExprKind::Str(_) | ExprKind::Ident(_) => {}
    }
}

fn matches_prop_type(val: &Val, ty: &PropType) -> bool {
    match ty {
        PropType::Any => true,
        PropType::String => matches!(val, Val::Str(_)),
        PropType::Number => matches!(val, Val::Num(_)),
        PropType::Boolean => matches!(val, Val::Bool(_)),
        PropType::Object => matches!(val, Val::Obj(_)),
        PropType::Action => matches!(val, Val::Action(_)),
        PropType::Query => matches!(val, Val::QueryRef(_)),
        PropType::Enum { values } => {
            matches!(val, Val::Str(s) if values.iter().any(|v| v == s.as_ref()))
        }
        PropType::Component { allowed } => match val {
            Val::Component(c) => allowed.is_empty() || allowed.iter().any(|a| a == &c.name),
            _ => false,
        },
        PropType::Array { item } => match val {
            Val::Arr(items) => items.iter().all(|el| el.is_null() || matches_prop_type(el, item)),
            _ => false,
        },
        PropType::Union { options } => options.iter().any(|opt| matches_prop_type(val, opt)),
    }
}
