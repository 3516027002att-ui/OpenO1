use std::collections::BTreeSet;
use serde::{Deserialize, Serialize};

/// Byte offsets into the raw OpenUI document source.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Span {
    pub start: u32,
    pub end: u32,
}

impl Span {
    pub const fn new(start: u32, end: u32) -> Self {
        Self { start, end }
    }

    pub fn slice(self, source: &str) -> Option<&str> {
        source.get(self.start as usize..self.end as usize)
    }
}

/// Dense index into a statement's flat [`ExprArena`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeId(pub u32);

/// Stable index for a top-level statement in a document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StmtId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Eq,
    Neq,
    StrictEq,
    StrictNeq,
    Lt,
    Lte,
    Gt,
    Gte,
    And,
    Or,
    Nullish,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Not,
    Neg,
    Pos,
}

#[derive(Debug, Clone)]
pub enum ExprKind {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    /// Reference to a top-level binding (`foo`), loop variable, or `$state` variable.
    Ident(String),
    /// `[a, b, ...]`
    Array(Vec<NodeId>),
    /// `{ k: v, ... }` (preserves source order)
    Object(Vec<(String, NodeId)>),
    /// `target.field`
    Member {
        target: NodeId,
        field: String,
    },
    /// `target[index]`
    Index {
        target: NodeId,
        index: NodeId,
    },
    /// Component call `Card(a, b)` or `Action([...])` or builtin `@Sum(xs)`.
    Call {
        callee: String,
        args: Vec<NodeId>,
    },
    Unary {
        op: UnaryOp,
        operand: NodeId,
    },
    Binary {
        op: BinaryOp,
        left: NodeId,
        right: NodeId,
    },
    Ternary {
        cond: NodeId,
        then_branch: NodeId,
        else_branch: NodeId,
    },
}

#[derive(Debug, Clone)]
pub struct Expr {
    pub kind: ExprKind,
    pub span: Span,
    /// Stable component/expression identifier for Visual-to-Source annotations.
    pub component_id: Option<String>,
}

/// Per-statement flat expression arena. Keeping one compact arena per `Arc<Stmt>`
/// ensures unchanged statements stay completely immutable across streaming deltas.
#[derive(Debug, Default, Clone)]
pub struct ExprArena {
    pub nodes: Vec<Expr>,
}

impl ExprArena {
    pub fn alloc(&mut self, kind: ExprKind, span: Span, component_id: Option<String>) -> NodeId {
        let id = u32::try_from(self.nodes.len()).expect("arena overflow");
        self.nodes.push(Expr {
            kind,
            span,
            component_id,
        });
        NodeId(id)
    }

    pub fn get(&self, id: NodeId) -> &Expr {
        &self.nodes[id.0 as usize]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StmtKind {
    /// Normal binding `name = expr`.
    Binding,
    /// Reactive state declaration `$var = expr`.
    State,
    /// Read-only tool query `q = Query("tool_name", args, defaults?)`.
    Query,
    /// Side-effecting mutation `m = Mutation("tool_name", args)` (rejected by `read_only` profile).
    Mutation,
}

#[derive(Debug, Clone)]
pub struct Stmt {
    pub id: StmtId,
    pub name: String,
    pub kind: StmtKind,
    pub span: Span,
    pub raw_text: String,
    pub expr: NodeId,
    pub arena: ExprArena,
    /// Static references to top-level identifiers (excluding `$` vars and builtin names).
    pub deps_stmts: BTreeSet<String>,
    /// Static references to `$state` variables read by this statement.
    pub deps_state: BTreeSet<String>,
    /// Direct query tool callee if `kind == StmtKind::Query`.
    pub query_tool: Option<String>,
    /// Whether the `Query` / `Mutation` first argument is a string literal.
    pub query_tool_is_literal: bool,
    /// Component names directly called in this statement.
    pub called_components: Vec<(String, Span)>,
    /// Whether this statement invokes `@Run` anywhere inside its AST.
    pub uses_run_action: bool,
}

impl Stmt {
    pub fn is_state(&self) -> bool {
        self.kind == StmtKind::State
    }

    pub fn is_query(&self) -> bool {
        self.kind == StmtKind::Query
    }
}

/// Provenance tracking aligned with `lang-core@1.4.2` `data-sources.ts`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataSources {
    pub queries: BTreeSet<String>,
    pub via: BTreeSet<String>,
    pub state: BTreeSet<String>,
}

impl DataSources {
    pub fn merge_from(&mut self, other: &Self) {
        self.queries.extend(other.queries.iter().cloned());
        self.via.extend(other.via.iter().cloned());
        self.state.extend(other.state.iter().cloned());
    }
}
