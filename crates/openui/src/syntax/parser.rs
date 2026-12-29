use std::collections::BTreeSet;
use std::sync::Arc;

use crate::syntax::ast::{
    BinaryOp, ExprArena, ExprKind, NodeId, Span, Stmt, StmtId, StmtKind, UnaryOp,
};
use crate::{Diagnostic, ErrorCode, MAX_AST_NODES, MAX_EXPR_DEPTH};

#[derive(Debug, Clone, PartialEq)]
enum TokKind {
    Ident(String),
    StateIdent(String),
    BuiltinIdent(String),
    Str(String),
    Num(f64),
    Bool(bool),
    Null,
    Eq,         // =
    EqEq,       // ==
    NotEq,      // !=
    StrictEq,   // ===
    StrictNotEq,// !==
    Lt,
    Lte,
    Gt,
    Gte,
    And,        // &&
    Or,         // ||
    Nullish,    // ??
    Bang,       // !
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Question,
    Colon,
    Comma,
    Dot,
    Semi,
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Eof,
}

#[derive(Debug, Clone)]
struct Tok {
    kind: TokKind,
    span: Span,
}

struct Lexer<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    base: u32,
}

impl<'a> Lexer<'a> {
    fn new(src: &'a str, base: u32) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
            base,
        }
    }

    fn span(&self, start: usize, end: usize) -> Span {
        Span::new(
            self.base.saturating_add(u32::try_from(start).unwrap_or(u32::MAX)),
            self.base.saturating_add(u32::try_from(end).unwrap_or(u32::MAX)),
        )
    }

    fn skip_ws_and_comments(&mut self) {
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b.is_ascii_whitespace() {
                self.pos += 1;
            } else if b == b'#' {
                self.pos += 1;
                while self.pos < self.bytes.len() && self.bytes[self.pos] != b'\n' {
                    self.pos += 1;
                }
            } else if b == b'/' && self.bytes.get(self.pos + 1) == Some(&b'/') {
                self.pos += 2;
                while self.pos < self.bytes.len() && self.bytes[self.pos] != b'\n' {
                    self.pos += 1;
                }
            } else if b == b'/' && self.bytes.get(self.pos + 1) == Some(&b'*') {
                self.pos += 2;
                while self.pos + 1 < self.bytes.len()
                    && !(self.bytes[self.pos] == b'*' && self.bytes[self.pos + 1] == b'/')
                {
                    self.pos += 1;
                }
                self.pos = (self.pos + 2).min(self.bytes.len());
            } else {
                break;
            }
        }
    }

    fn next_token(&mut self) -> Result<Tok, Diagnostic> {
        self.skip_ws_and_comments();
        if self.pos >= self.bytes.len() {
            let sp = self.span(self.pos, self.pos);
            return Ok(Tok { kind: TokKind::Eof, span: sp });
        }
        let start = self.pos;
        let b = self.bytes[self.pos];
        let next = self.bytes.get(self.pos + 1).copied();
        let next2 = self.bytes.get(self.pos + 2).copied();

        let single = |pos: &mut usize, kind: TokKind| {
            *pos += 1;
            kind
        };
        let two = |pos: &mut usize, kind: TokKind| {
            *pos += 2;
            kind
        };

        let kind = match b {
            b'=' if next == Some(b'=') && next2 == Some(b'=') => {
                self.pos += 3;
                TokKind::StrictEq
            }
            b'!' if next == Some(b'=') && next2 == Some(b'=') => {
                self.pos += 3;
                TokKind::StrictNotEq
            }
            b'=' if next == Some(b'=') => two(&mut self.pos, TokKind::EqEq),
            b'!' if next == Some(b'=') => two(&mut self.pos, TokKind::NotEq),
            b'<' if next == Some(b'=') => two(&mut self.pos, TokKind::Lte),
            b'>' if next == Some(b'=') => two(&mut self.pos, TokKind::Gte),
            b'&' if next == Some(b'&') => two(&mut self.pos, TokKind::And),
            b'|' if next == Some(b'|') => two(&mut self.pos, TokKind::Or),
            b'?' if next == Some(b'?') => two(&mut self.pos, TokKind::Nullish),
            b'=' => single(&mut self.pos, TokKind::Eq),
            b'!' => single(&mut self.pos, TokKind::Bang),
            b'<' => single(&mut self.pos, TokKind::Lt),
            b'>' => single(&mut self.pos, TokKind::Gt),
            b'+' => single(&mut self.pos, TokKind::Plus),
            b'-' => single(&mut self.pos, TokKind::Minus),
            b'*' => single(&mut self.pos, TokKind::Star),
            b'/' => single(&mut self.pos, TokKind::Slash),
            b'%' => single(&mut self.pos, TokKind::Percent),
            b'?' => single(&mut self.pos, TokKind::Question),
            b':' => single(&mut self.pos, TokKind::Colon),
            b',' => single(&mut self.pos, TokKind::Comma),
            b'.' => single(&mut self.pos, TokKind::Dot),
            b';' => single(&mut self.pos, TokKind::Semi),
            b'(' => single(&mut self.pos, TokKind::LParen),
            b')' => single(&mut self.pos, TokKind::RParen),
            b'{' => single(&mut self.pos, TokKind::LBrace),
            b'}' => single(&mut self.pos, TokKind::RBrace),
            b'[' => single(&mut self.pos, TokKind::LBracket),
            b']' => single(&mut self.pos, TokKind::RBracket),
            b'"' | b'\'' => TokKind::Str(self.lex_string(b)?),
            b'0'..=b'9' => TokKind::Num(self.lex_number()?),
            b'$' => {
                self.pos += 1;
                let name = self.lex_ident_tail();
                TokKind::StateIdent(format!("${name}"))
            }
            b'@' => {
                self.pos += 1;
                let name = self.lex_ident_tail();
                TokKind::BuiltinIdent(format!("@{name}"))
            }
            c if is_ident_start(c) => {
                let ident = self.lex_ident_tail();
                match ident.as_str() {
                    "true" => TokKind::Bool(true),
                    "false" => TokKind::Bool(false),
                    "null" => TokKind::Null,
                    _ => TokKind::Ident(ident),
                }
            }
            _ => {
                let ch = self.src[self.pos..].chars().next().unwrap_or('?');
                self.pos += ch.len_utf8();
                return Err(Diagnostic::error(
                    ErrorCode::ParseFailed,
                    format!("unexpected character '{ch}'"),
                )
                .with_span(self.span(start, self.pos)));
            }
        };
        Ok(Tok {
            kind,
            span: self.span(start, self.pos),
        })
    }

    fn lex_ident_tail(&mut self) -> String {
        let start = self.pos;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b.is_ascii_alphanumeric() || b == b'_' {
                self.pos += 1;
            } else {
                break;
            }
        }
        self.src[start..self.pos].to_owned()
    }

    fn lex_string(&mut self, quote: u8) -> Result<String, Diagnostic> {
        let start = self.pos;
        self.pos += 1; // opening quote
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == quote {
                self.pos += 1;
                return Ok(out);
            }
            if b == b'\\' {
                self.pos += 1;
                let Some(&esc) = self.bytes.get(self.pos) else {
                    break;
                };
                self.pos += 1;
                match esc {
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'\\' => out.push('\\'),
                    b'"' => out.push('"'),
                    b'\'' => out.push('\''),
                    b'/' => out.push('/'),
                    b'u' => {
                        if let Some(hex) = self.src.get(self.pos..self.pos + 4)
                            && let Ok(code) = u32::from_str_radix(hex, 16)
                            && let Some(ch) = char::from_u32(code)
                        {
                            out.push(ch);
                            self.pos += 4;
                        } else {
                            out.push('u');
                        }
                    }
                    other => out.push(other as char),
                }
            } else if b == b'\r' && self.bytes.get(self.pos + 1) == Some(&b'\n') {
                out.push('\n');
                self.pos += 2;
            } else {
                let ch = self.src[self.pos..].chars().next().unwrap_or('\0');
                out.push(ch);
                self.pos += ch.len_utf8();
            }
        }
        // Tolerate unterminated trailing string during streaming, emit parse warning via caller if finalized.
        Err(Diagnostic::error(ErrorCode::ParseFailed, "unterminated string literal")
            .with_span(self.span(start, self.pos)))
    }

    fn lex_number(&mut self) -> Result<f64, Diagnostic> {
        let start = self.pos;
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
            self.pos += 1;
        }
        if self.bytes.get(self.pos) == Some(&b'.')
            && self.bytes.get(self.pos + 1).is_some_and(u8::is_ascii_digit)
        {
            self.pos += 1;
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
        }
        if matches!(self.bytes.get(self.pos), Some(b'e' | b'E')) {
            let save = self.pos;
            self.pos += 1;
            if matches!(self.bytes.get(self.pos), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if self.bytes.get(self.pos).is_some_and(u8::is_ascii_digit) {
                while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                    self.pos += 1;
                }
            } else {
                self.pos = save;
            }
        }
        let raw = &self.src[start..self.pos];
        raw.parse::<f64>().map_err(|_| {
            Diagnostic::error(ErrorCode::ParseFailed, format!("invalid number '{raw}'"))
                .with_span(self.span(start, self.pos))
        })
    }
}

const fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

struct Parser {
    tokens: Vec<Tok>,
    pos: usize,
    arena: ExprArena,
    stmt_name: String,
    node_budget: usize,
    comp_seq: u32,
    deps_stmts: BTreeSet<String>,
    deps_state: BTreeSet<String>,
    called_components: Vec<(String, Span)>,
    uses_run_action: bool,
}

impl Parser {
    fn new(tokens: Vec<Tok>, stmt_name: String, node_budget: usize) -> Self {
        Self {
            tokens,
            pos: 0,
            arena: ExprArena::default(),
            stmt_name,
            node_budget,
            comp_seq: 0,
            deps_stmts: BTreeSet::new(),
            deps_state: BTreeSet::new(),
            called_components: Vec::new(),
            uses_run_action: false,
        }
    }

    fn peek(&self) -> &Tok {
        self.tokens
            .get(self.pos)
            .unwrap_or_else(|| self.tokens.last().expect("EOF token"))
    }

    fn advance(&mut self) -> Tok {
        let tok = self.peek().clone();
        if self.pos + 1 < self.tokens.len() {
            self.pos += 1;
        }
        tok
    }

    fn alloc(&mut self, kind: ExprKind, span: Span) -> Result<NodeId, Diagnostic> {
        self.alloc_with_cid(kind, span, None)
    }

    fn reserve_component_id(&mut self) -> String {
        let seq = self.comp_seq;
        self.comp_seq = self.comp_seq.saturating_add(1);
        if seq == 0 {
            self.stmt_name.clone()
        } else {
            format!("{}#c{seq}", self.stmt_name)
        }
    }

    fn alloc_with_cid(
        &mut self,
        kind: ExprKind,
        span: Span,
        cid: Option<String>,
    ) -> Result<NodeId, Diagnostic> {
        if self.arena.nodes.len() >= self.node_budget {
            return Err(Diagnostic::error(
                ErrorCode::TooLarge,
                format!("AST node limit ({MAX_AST_NODES}) exceeded"),
            )
            .with_span(span));
        }
        Ok(self.arena.alloc(kind, span, cid))
    }

    fn check_depth(&self, depth: usize, span: Span) -> Result<(), Diagnostic> {
        if depth > MAX_EXPR_DEPTH {
            return Err(Diagnostic::error(
                ErrorCode::TooDeep,
                format!("expression nesting depth exceeded limit ({MAX_EXPR_DEPTH})"),
            )
            .with_span(span));
        }
        Ok(())
    }

    fn parse_ternary(&mut self, depth: usize) -> Result<NodeId, Diagnostic> {
        self.check_depth(depth, self.peek().span)?;
        let cond = self.parse_nullish_or(depth)?;
        if matches!(self.peek().kind, TokKind::Question) {
            self.advance();
            let then_branch = self.parse_ternary(depth + 1)?;
            if !matches!(self.peek().kind, TokKind::Colon) {
                return Err(Diagnostic::error(
                    ErrorCode::ParseFailed,
                    "expected ':' in ternary expression",
                )
                .with_span(self.peek().span));
            }
            self.advance();
            let else_branch = self.parse_ternary(depth + 1)?;
            let span = Span::new(
                self.arena.get(cond).span.start,
                self.arena.get(else_branch).span.end,
            );
            return self.alloc(
                ExprKind::Ternary {
                    cond,
                    then_branch,
                    else_branch,
                },
                span,
            );
        }
        Ok(cond)
    }

    fn parse_nullish_or(&mut self, depth: usize) -> Result<NodeId, Diagnostic> {
        let mut left = self.parse_and(depth)?;
        loop {
            let op = match self.peek().kind {
                TokKind::Or => BinaryOp::Or,
                TokKind::Nullish => BinaryOp::Nullish,
                _ => break,
            };
            self.advance();
            let right = self.parse_and(depth)?;
            let span = Span::new(self.arena.get(left).span.start, self.arena.get(right).span.end);
            left = self.alloc(ExprKind::Binary { op, left, right }, span)?;
        }
        Ok(left)
    }

    fn parse_and(&mut self, depth: usize) -> Result<NodeId, Diagnostic> {
        let mut left = self.parse_equality(depth)?;
        while matches!(self.peek().kind, TokKind::And) {
            self.advance();
            let right = self.parse_equality(depth)?;
            let span = Span::new(self.arena.get(left).span.start, self.arena.get(right).span.end);
            left = self.alloc(
                ExprKind::Binary {
                    op: BinaryOp::And,
                    left,
                    right,
                },
                span,
            )?;
        }
        Ok(left)
    }

    fn parse_equality(&mut self, depth: usize) -> Result<NodeId, Diagnostic> {
        let mut left = self.parse_relational(depth)?;
        loop {
            let op = match self.peek().kind {
                TokKind::EqEq => BinaryOp::Eq,
                TokKind::NotEq => BinaryOp::Neq,
                TokKind::StrictEq => BinaryOp::StrictEq,
                TokKind::StrictNotEq => BinaryOp::StrictNeq,
                _ => break,
            };
            self.advance();
            let right = self.parse_relational(depth)?;
            let span = Span::new(self.arena.get(left).span.start, self.arena.get(right).span.end);
            left = self.alloc(ExprKind::Binary { op, left, right }, span)?;
        }
        Ok(left)
    }

    fn parse_relational(&mut self, depth: usize) -> Result<NodeId, Diagnostic> {
        let mut left = self.parse_additive(depth)?;
        loop {
            let op = match self.peek().kind {
                TokKind::Lt => BinaryOp::Lt,
                TokKind::Lte => BinaryOp::Lte,
                TokKind::Gt => BinaryOp::Gt,
                TokKind::Gte => BinaryOp::Gte,
                _ => break,
            };
            self.advance();
            let right = self.parse_additive(depth)?;
            let span = Span::new(self.arena.get(left).span.start, self.arena.get(right).span.end);
            left = self.alloc(ExprKind::Binary { op, left, right }, span)?;
        }
        Ok(left)
    }

    fn parse_additive(&mut self, depth: usize) -> Result<NodeId, Diagnostic> {
        let mut left = self.parse_multiplicative(depth)?;
        loop {
            let op = match self.peek().kind {
                TokKind::Plus => BinaryOp::Add,
                TokKind::Minus => BinaryOp::Sub,
                _ => break,
            };
            self.advance();
            let right = self.parse_multiplicative(depth)?;
            let span = Span::new(self.arena.get(left).span.start, self.arena.get(right).span.end);
            left = self.alloc(ExprKind::Binary { op, left, right }, span)?;
        }
        Ok(left)
    }

    fn parse_multiplicative(&mut self, depth: usize) -> Result<NodeId, Diagnostic> {
        let mut left = self.parse_unary(depth)?;
        loop {
            let op = match self.peek().kind {
                TokKind::Star => BinaryOp::Mul,
                TokKind::Slash => BinaryOp::Div,
                TokKind::Percent => BinaryOp::Rem,
                _ => break,
            };
            self.advance();
            let right = self.parse_unary(depth)?;
            let span = Span::new(self.arena.get(left).span.start, self.arena.get(right).span.end);
            left = self.alloc(ExprKind::Binary { op, left, right }, span)?;
        }
        Ok(left)
    }

    fn parse_unary(&mut self, depth: usize) -> Result<NodeId, Diagnostic> {
        self.check_depth(depth, self.peek().span)?;
        let op = match self.peek().kind {
            TokKind::Bang => Some(UnaryOp::Not),
            TokKind::Minus => Some(UnaryOp::Neg),
            TokKind::Plus => Some(UnaryOp::Pos),
            _ => None,
        };
        if let Some(op) = op {
            let start = self.advance().span.start;
            let operand = self.parse_unary(depth + 1)?;
            let span = Span::new(start, self.arena.get(operand).span.end);
            return self.alloc(ExprKind::Unary { op, operand }, span);
        }
        self.parse_postfix(depth)
    }

    fn parse_postfix(&mut self, depth: usize) -> Result<NodeId, Diagnostic> {
        let mut expr = self.parse_primary(depth)?;
        loop {
            match self.peek().kind {
                TokKind::Dot => {
                    self.advance();
                    let field_tok = self.advance();
                    let field = match field_tok.kind {
                        TokKind::Ident(s) | TokKind::StateIdent(s) => s,
                        TokKind::Num(n) => format_num_key(n),
                        TokKind::Bool(true) => "true".into(),
                        TokKind::Bool(false) => "false".into(),
                        TokKind::Null => "null".into(),
                        _ => {
                            return Err(Diagnostic::error(
                                ErrorCode::ParseFailed,
                                "expected property name after '.'",
                            )
                            .with_span(field_tok.span));
                        }
                    };
                    let span = Span::new(self.arena.get(expr).span.start, field_tok.span.end);
                    expr = self.alloc(ExprKind::Member { target: expr, field }, span)?;
                }
                TokKind::LBracket => {
                    self.advance();
                    let index = self.parse_ternary(depth + 1)?;
                    let end = if matches!(self.peek().kind, TokKind::RBracket) {
                        self.advance().span.end
                    } else {
                        return Err(Diagnostic::error(
                            ErrorCode::ParseFailed,
                            "expected ']' after index expression",
                        )
                        .with_span(self.peek().span));
                    };
                    let span = Span::new(self.arena.get(expr).span.start, end);
                    expr = self.alloc(ExprKind::Index { target: expr, index }, span)?;
                }
                _ => break,
            }
        }
        Ok(expr)
    }

    fn parse_primary(&mut self, depth: usize) -> Result<NodeId, Diagnostic> {
        self.check_depth(depth, self.peek().span)?;
        let tok = self.advance();
        match tok.kind {
            TokKind::Null => self.alloc(ExprKind::Null, tok.span),
            TokKind::Bool(b) => self.alloc(ExprKind::Bool(b), tok.span),
            TokKind::Num(n) => self.alloc(ExprKind::Num(n), tok.span),
            TokKind::Str(s) => self.alloc(ExprKind::Str(s), tok.span),
            TokKind::StateIdent(name) => {
                self.deps_state.insert(name.clone());
                self.alloc(ExprKind::Ident(name), tok.span)
            }
            TokKind::BuiltinIdent(name) => {
                if name == "@Run" {
                    self.uses_run_action = true;
                }
                if matches!(self.peek().kind, TokKind::LParen) {
                    let (args, end) = self.parse_arg_list(depth + 1)?;
                    let span = Span::new(tok.span.start, end);
                    self.alloc(ExprKind::Call { callee: name, args }, span)
                } else {
                    self.alloc(ExprKind::Ident(name), tok.span)
                }
            }
            TokKind::Ident(name) => {
                if matches!(self.peek().kind, TokKind::LParen) {
                    let is_component = !matches!(name.as_str(), "Query" | "Mutation" | "Action");
                    // Reserve component_id in pre-order so the outer component receives
                    // `<stmt>` and children receive `<stmt>#c1`, `<stmt>#c2`, ...
                    let cid = is_component.then(|| self.reserve_component_id());
                    let (args, end) = self.parse_arg_list(depth + 1)?;
                    let span = Span::new(tok.span.start, end);
                    if is_component {
                        self.called_components.push((name.clone(), span));
                    }
                    self.alloc_with_cid(ExprKind::Call { callee: name, args }, span, cid)
                } else {
                    self.deps_stmts.insert(name.clone());
                    self.alloc(ExprKind::Ident(name), tok.span)
                }
            }
            TokKind::LParen => {
                let inner = self.parse_ternary(depth + 1)?;
                if !matches!(self.peek().kind, TokKind::RParen) {
                    return Err(Diagnostic::error(
                        ErrorCode::ParseFailed,
                        "expected ')' after parenthesized expression",
                    )
                    .with_span(self.peek().span));
                }
                self.advance();
                Ok(inner)
            }
            TokKind::LBracket => {
                let mut items = Vec::new();
                while !matches!(self.peek().kind, TokKind::RBracket | TokKind::Eof) {
                    items.push(self.parse_ternary(depth + 1)?);
                    if matches!(self.peek().kind, TokKind::Comma) {
                        self.advance();
                    }
                }
                let end = if matches!(self.peek().kind, TokKind::RBracket) {
                    self.advance().span.end
                } else {
                    return Err(Diagnostic::error(
                        ErrorCode::ParseFailed,
                        "expected ']' closing array",
                    )
                    .with_span(self.peek().span));
                };
                self.alloc(ExprKind::Array(items), Span::new(tok.span.start, end))
            }
            TokKind::LBrace => {
                let mut entries = Vec::new();
                while !matches!(self.peek().kind, TokKind::RBrace | TokKind::Eof) {
                    let key_tok = self.advance();
                    let (key, orig_ident) = match key_tok.kind {
                        TokKind::Ident(s) => (s.clone(), s),
                        TokKind::Str(s) => (s.clone(), s),
                        TokKind::StateIdent(s) => {
                            let stripped = s.strip_prefix('$').unwrap_or(&s).to_owned();
                            (stripped, s)
                        }
                        TokKind::Num(n) => {
                            let k = format_num_key(n);
                            (k.clone(), k)
                        }
                        TokKind::Bool(true) => ("true".into(), "true".into()),
                        TokKind::Bool(false) => ("false".into(), "false".into()),
                        TokKind::Null => ("null".into(), "null".into()),
                        _ => {
                            return Err(Diagnostic::error(
                                ErrorCode::ParseFailed,
                                "expected object property key",
                            )
                            .with_span(key_tok.span));
                        }
                    };
                    let val = if matches!(self.peek().kind, TokKind::Colon) {
                        self.advance();
                        self.parse_ternary(depth + 1)?
                    } else {
                        // Shorthand `{ foo }` or `{ $foo }`
                        if orig_ident.starts_with('$') {
                            self.deps_state.insert(orig_ident.clone());
                        } else {
                            self.deps_stmts.insert(orig_ident.clone());
                        }
                        self.alloc(ExprKind::Ident(orig_ident), key_tok.span)?
                    };
                    entries.push((key, val));
                    if matches!(self.peek().kind, TokKind::Comma) {
                        self.advance();
                    }
                }
                let end = if matches!(self.peek().kind, TokKind::RBrace) {
                    self.advance().span.end
                } else {
                    return Err(Diagnostic::error(
                        ErrorCode::ParseFailed,
                        "expected '}' closing object",
                    )
                    .with_span(self.peek().span));
                };
                self.alloc(ExprKind::Object(entries), Span::new(tok.span.start, end))
            }
            other => Err(Diagnostic::error(
                ErrorCode::ParseFailed,
                format!("unexpected token {other:?} in expression"),
            )
            .with_span(tok.span)),
        }
    }

    fn parse_arg_list(&mut self, depth: usize) -> Result<(Vec<NodeId>, u32), Diagnostic> {
        self.advance(); // '('
        let mut args = Vec::new();
        while !matches!(self.peek().kind, TokKind::RParen | TokKind::Eof) {
            args.push(self.parse_ternary(depth + 1)?);
            if matches!(self.peek().kind, TokKind::Comma) {
                self.advance();
            }
        }
        let end = if matches!(self.peek().kind, TokKind::RParen) {
            self.advance().span.end
        } else {
            return Err(Diagnostic::error(
                ErrorCode::ParseFailed,
                "expected ')' closing argument list",
            )
            .with_span(self.peek().span));
        };
        Ok((args, end))
    }
}

fn format_num_key(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{:.0}", if n == 0.0 { 0.0 } else { n })
    } else {
        format!("{n}")
    }
}

/// Parses a single top-level statement (`id = expr`, `$var = expr`, `q = Query(...)`, `m = Mutation(...)`).
pub fn parse_statement(
    id: StmtId,
    raw_text: &str,
    base_offset: u32,
    remaining_node_budget: usize,
) -> Result<Arc<Stmt>, Diagnostic> {
    let trimmed = raw_text.trim();
    if trimmed.is_empty() {
        return Err(Diagnostic::error(ErrorCode::ParseFailed, "empty statement")
            .with_span(Span::new(base_offset, base_offset)));
    }
    let lead_ws = raw_text.len() - raw_text.trim_start().len();
    let adjusted_base = base_offset.saturating_add(u32::try_from(lead_ws).unwrap_or(0));

    let mut lexer = Lexer::new(trimmed, adjusted_base);
    let mut tokens = Vec::new();
    loop {
        let tok = lexer.next_token()?;
        let done = matches!(tok.kind, TokKind::Eof);
        tokens.push(tok);
        if done {
            break;
        }
    }

    let (name, is_state, start_pos) = match (&tokens[0].kind, tokens.get(1).map(|t| &t.kind)) {
        (TokKind::Ident(n), Some(TokKind::Eq)) => (n.clone(), false, 2),
        (TokKind::StateIdent(n), Some(TokKind::Eq)) => (n.clone(), true, 2),
        _ => {
            return Err(Diagnostic::error(
                ErrorCode::ParseFailed,
                "statement must start with `name = ...` or `$state = ...`",
            )
            .with_span(tokens[0].span));
        }
    };

    let mut parser = Parser::new(tokens, name.clone(), remaining_node_budget);
    parser.pos = start_pos;
    let expr = parser.parse_ternary(0)?;
    while matches!(parser.peek().kind, TokKind::Semi) {
        parser.advance();
    }
    if !matches!(parser.peek().kind, TokKind::Eof) {
        return Err(Diagnostic::error(
            ErrorCode::ParseFailed,
            "unexpected trailing tokens in statement",
        )
        .with_stmt(name)
        .with_span(parser.peek().span));
    }

    let (kind, query_tool, query_tool_is_literal) = if is_state {
        (StmtKind::State, None, false)
    } else {
        match &parser.arena.get(expr).kind {
            ExprKind::Call { callee, args } if callee == "Query" => {
                let (tool, is_lit) = match args.first().map(|id| &parser.arena.get(*id).kind) {
                    Some(ExprKind::Str(s)) => (Some(s.clone()), true),
                    Some(_) => (None, false),
                    None => (None, false),
                };
                (StmtKind::Query, tool, is_lit)
            }
            ExprKind::Call { callee, args } if callee == "Mutation" => {
                let (tool, is_lit) = match args.first().map(|id| &parser.arena.get(*id).kind) {
                    Some(ExprKind::Str(s)) => (Some(s.clone()), true),
                    _ => (None, false),
                };
                (StmtKind::Mutation, tool, is_lit)
            }
            _ => (StmtKind::Binding, None, false),
        }
    };

    let end_offset = adjusted_base.saturating_add(u32::try_from(trimmed.len()).unwrap_or(0));
    Ok(Arc::new(Stmt {
        id,
        name,
        kind,
        span: Span::new(adjusted_base, end_offset),
        raw_text: trimmed.to_owned(),
        expr,
        arena: parser.arena,
        deps_stmts: parser.deps_stmts,
        deps_state: parser.deps_state,
        query_tool,
        query_tool_is_literal,
        called_components: parser.called_components,
        uses_run_action: parser.uses_run_action,
    }))
}
