//! Lexer, strict `export const meta` literal validator, and recursive-descent
//! parser for pure deterministic JavaScript workflow scripts.

use std::collections::BTreeMap;

use serde_json::Value;

use super::{
    MAX_FUNCTION_PARAMS, MAX_SCRIPT_BYTES, WorkflowMeta, WorkflowPhaseMeta,
};

const MAX_PARSE_DEPTH: usize = 64;

#[derive(Debug, Clone)]
pub struct ParsedWorkflow {
    pub meta: WorkflowMeta,
    pub body: Vec<Stmt>,
}

#[derive(Debug, Clone)]
pub enum Pattern {
    Ident(String),
    Object(Vec<(String, String)>), // (prop_key, local_binding)
    Array(Vec<Option<String>>),
}

#[derive(Debug, Clone)]
pub struct FuncParam {
    pub pattern: Pattern,
    pub default: Option<Expr>,
}

#[derive(Debug, Clone)]
pub enum Stmt {
    VarDecl {
        is_const: bool,
        decls: Vec<(Pattern, Option<Expr>)>,
    },
    FuncDecl {
        name: String,
        params: Vec<FuncParam>,
        body: Vec<Stmt>,
    },
    If {
        cond: Expr,
        then_branch: Vec<Stmt>,
        else_branch: Option<Vec<Stmt>>,
    },
    ForOf {
        pattern: Pattern,
        iter: Expr,
        body: Vec<Stmt>,
    },
    ForC {
        init: Option<Box<Stmt>>,
        cond: Option<Expr>,
        update: Option<Expr>,
        body: Vec<Stmt>,
    },
    While {
        cond: Expr,
        body: Vec<Stmt>,
    },
    Try {
        body: Vec<Stmt>,
        catch_param: Option<String>,
        catch_body: Option<Vec<Stmt>>,
        finally_body: Option<Vec<Stmt>>,
    },
    Return(Option<Expr>),
    Throw(Expr),
    Break,
    Continue,
    Block(Vec<Stmt>),
    Expr(Expr),
    Empty,
}

#[derive(Debug, Clone)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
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

#[derive(Debug, Clone)]
pub enum UnaryOp {
    Not,
    Neg,
    Pos,
    Typeof,
}

#[derive(Debug, Clone)]
pub enum AssignOp {
    Assign,
    AddAssign,
    SubAssign,
    MulAssign,
    DivAssign,
}

#[derive(Debug, Clone)]
pub enum ObjEntry {
    Prop { key: String, value: Expr },
    Spread(Expr),
}

#[derive(Debug, Clone)]
pub enum ArrayItem {
    Expr(Expr),
    Spread(Expr),
}

#[derive(Debug, Clone)]
pub enum CallArg {
    Expr(Expr),
    Spread(Expr),
}

#[derive(Debug, Clone)]
pub enum TemplatePart {
    Text(String),
    Expr(Expr),
}

#[derive(Debug, Clone)]
pub enum Expr {
    Undefined,
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Template(Vec<TemplatePart>),
    Ident(String),
    Array(Vec<ArrayItem>),
    Object(Vec<ObjEntry>),
    Arrow {
        params: Vec<FuncParam>,
        body: ArrowBody,
    },
    Member {
        object: Box<Expr>,
        prop: String,
        optional: bool,
    },
    Index {
        object: Box<Expr>,
        index: Box<Expr>,
        optional: bool,
    },
    Call {
        callee: Box<Expr>,
        args: Vec<CallArg>,
        optional: bool,
    },
    New {
        name: String,
        args: Vec<CallArg>,
    },
    Await(Box<Expr>),
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    Update {
        target: Box<Expr>,
        increment: bool,
        prefix: bool,
    },
    Binary {
        op: BinOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Ternary {
        cond: Box<Expr>,
        then_expr: Box<Expr>,
        else_expr: Box<Expr>,
    },
    Assign {
        op: AssignOp,
        target: Box<Expr>,
        value: Box<Expr>,
    },
}

#[derive(Debug, Clone)]
pub enum ArrowBody {
    Expr(Box<Expr>),
    Block(Vec<Stmt>),
}

/// Reject control characters and invisible formatting characters that could hide
/// malicious code inside review/approval surfaces.
pub fn reject_hidden_characters(src: &str, kind: &str) -> Result<(), String> {
    for (idx, ch) in src.char_indices() {
        let forbidden_ctrl = ch.is_control() && !matches!(ch, '\n' | '\r' | '\t');
        let forbidden_invisible = matches!(
            ch,
            '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202F}'
                | '\u{2060}'..='\u{206F}'
                | '\u{FEFF}'
        );
        if forbidden_ctrl || forbidden_invisible {
            return Err(format!(
                "{kind} contains control characters that would be hidden in review dialogs (at byte {idx}, U+{:04X})",
                ch as u32
            ));
        }
    }
    Ok(())
}

pub fn parse_workflow_script(src: &str) -> Result<ParsedWorkflow, String> {
    if src.len() > MAX_SCRIPT_BYTES {
        return Err(format!(
            "workflow script exceeds maximum size ({} bytes > {MAX_SCRIPT_BYTES} bytes)",
            src.len()
        ));
    }
    reject_hidden_characters(src, "script")?;
    let tokens = tokenize(src)?;
    let mut p = Parser {
        tokens,
        pos: 0,
        depth: 0,
    };
    let meta = p.parse_meta_header()?;
    let mut body = Vec::new();
    while !p.at_eof() {
        body.push(p.parse_stmt()?);
    }
    Ok(ParsedWorkflow { meta, body })
}

// ---------------------------------------------------------------------------
// Lexer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum TokKind {
    Ident(String),
    Number(f64),
    Str(String),
    Template(Vec<RawTemplatePart>),
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Comma,
    Colon,
    Semicolon,
    Dot,
    QDot,
    Spread,
    Question,
    Arrow,
    Assign,
    PlusAssign,
    MinusAssign,
    MulAssign,
    DivAssign,
    PlusPlus,
    MinusMinus,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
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
    Bang,
    Eof,
}

#[derive(Debug, Clone, PartialEq)]
enum RawTemplatePart {
    Text(String),
    Code(String),
}

#[derive(Debug, Clone)]
struct Token {
    kind: TokKind,
    line: usize,
    newline_before: bool,
}

fn tokenize(src: &str) -> Result<Vec<Token>, String> {
    let bytes = src.as_bytes();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut newline_before = false;
    let mut out = Vec::new();

    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b' ' | b'\t' => {
                i += 1;
            }
            b'\r' => {
                i += 1;
            }
            b'\n' => {
                line += 1;
                newline_before = true;
                i += 1;
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                i += 2;
                let mut closed = false;
                while i + 1 < bytes.len() {
                    if bytes[i] == b'\n' {
                        line += 1;
                        newline_before = true;
                    }
                    if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        i += 2;
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    return Err(format!("unterminated block comment near line {line}"));
                }
            }
            b'\'' | b'"' => {
                let s = lex_string(src, &mut i, &mut line, b)?;
                out.push(Token {
                    kind: TokKind::Str(s),
                    line,
                    newline_before,
                });
                newline_before = false;
            }
            b'`' => {
                let parts = lex_template(src, &mut i, &mut line)?;
                out.push(Token {
                    kind: TokKind::Template(parts),
                    line,
                    newline_before,
                });
                newline_before = false;
            }
            b'0'..=b'9' => {
                let num = lex_number(src, &mut i, line)?;
                out.push(Token {
                    kind: TokKind::Number(num),
                    line,
                    newline_before,
                });
                newline_before = false;
            }
            _ => {
                let ch = src[i..].chars().next().unwrap();
                if ch.is_alphabetic() || ch == '_' || ch == '$' {
                    let start = i;
                    i += ch.len_utf8();
                    while i < bytes.len() {
                        let c = src[i..].chars().next().unwrap();
                        if c.is_alphanumeric() || c == '_' || c == '$' {
                            i += c.len_utf8();
                        } else {
                            break;
                        }
                    }
                    let ident = src[start..i].to_owned();
                    if ident.starts_with("__wRg$") {
                        return Err(format!(
                            "line {line}: identifier '{ident}' uses reserved prefix '__wRg$'"
                        ));
                    }
                    out.push(Token {
                        kind: TokKind::Ident(ident),
                        line,
                        newline_before,
                    });
                    newline_before = false;
                } else {
                    let (kind, advance) = lex_punct(bytes, i, line)?;
                    i += advance;
                    out.push(Token {
                        kind,
                        line,
                        newline_before,
                    });
                    newline_before = false;
                }
            }
        }
    }
    out.push(Token {
        kind: TokKind::Eof,
        line,
        newline_before,
    });
    Ok(out)
}

fn lex_punct(bytes: &[u8], i: usize, line: usize) -> Result<(TokKind, usize), String> {
    let rem = &bytes[i..];
    let pick = |s: &[u8]| rem.starts_with(s);
    if pick(b"===") {
        return Ok((TokKind::StrictEq, 3));
    }
    if pick(b"!==") {
        return Ok((TokKind::StrictNeq, 3));
    }
    if pick(b"...") {
        return Ok((TokKind::Spread, 3));
    }
    if pick(b"=>") {
        return Ok((TokKind::Arrow, 2));
    }
    if pick(b"==") {
        return Ok((TokKind::Eq, 2));
    }
    if pick(b"!=") {
        return Ok((TokKind::Neq, 2));
    }
    if pick(b"<=") {
        return Ok((TokKind::Lte, 2));
    }
    if pick(b">=") {
        return Ok((TokKind::Gte, 2));
    }
    if pick(b"&&") {
        return Ok((TokKind::And, 2));
    }
    if pick(b"||") {
        return Ok((TokKind::Or, 2));
    }
    if pick(b"??") {
        return Ok((TokKind::Nullish, 2));
    }
    if pick(b"?.") {
        return Ok((TokKind::QDot, 2));
    }
    if pick(b"+=") {
        return Ok((TokKind::PlusAssign, 2));
    }
    if pick(b"-=") {
        return Ok((TokKind::MinusAssign, 2));
    }
    if pick(b"*=") {
        return Ok((TokKind::MulAssign, 2));
    }
    if pick(b"/=") {
        return Ok((TokKind::DivAssign, 2));
    }
    if pick(b"++") {
        return Ok((TokKind::PlusPlus, 2));
    }
    if pick(b"--") {
        return Ok((TokKind::MinusMinus, 2));
    }
    let kind = match bytes[i] {
        b'(' => TokKind::LParen,
        b')' => TokKind::RParen,
        b'{' => TokKind::LBrace,
        b'}' => TokKind::RBrace,
        b'[' => TokKind::LBracket,
        b']' => TokKind::RBracket,
        b',' => TokKind::Comma,
        b':' => TokKind::Colon,
        b';' => TokKind::Semicolon,
        b'.' => TokKind::Dot,
        b'?' => TokKind::Question,
        b'=' => TokKind::Assign,
        b'+' => TokKind::Plus,
        b'-' => TokKind::Minus,
        b'*' => TokKind::Star,
        b'/' => TokKind::Slash,
        b'%' => TokKind::Percent,
        b'<' => TokKind::Lt,
        b'>' => TokKind::Gt,
        b'!' => TokKind::Bang,
        other => {
            return Err(format!(
                "line {line}: unexpected character '{}' in workflow script",
                other as char
            ));
        }
    };
    Ok((kind, 1))
}

fn lex_escape(src: &str, i: &mut usize, line: &mut usize) -> Result<char, String> {
    let bytes = src.as_bytes();
    if *i >= bytes.len() {
        return Err(format!("line {line}: unterminated escape sequence"));
    }
    let ch = src[*i..].chars().next().unwrap();
    *i += ch.len_utf8();
    match ch {
        'n' => Ok('\n'),
        'r' => Ok('\r'),
        't' => Ok('\t'),
        '\\' => Ok('\\'),
        '\'' => Ok('\''),
        '"' => Ok('"'),
        '`' => Ok('`'),
        '$' => Ok('$'),
        '0' => Ok('\0'),
        'u' => {
            if *i < bytes.len() && bytes[*i] == b'{' {
                *i += 1;
                let start = *i;
                while *i < bytes.len() && bytes[*i] != b'}' {
                    *i += 1;
                }
                if *i >= bytes.len() {
                    return Err(format!("line {line}: unterminated unicode escape"));
                }
                let hex = &src[start..*i];
                *i += 1;
                let code = u32::from_str_radix(hex, 16)
                    .map_err(|_| format!("line {line}: invalid unicode escape \\u{{{hex}}}"))?;
                char::from_u32(code)
                    .ok_or_else(|| format!("line {line}: invalid unicode code point \\u{{{hex}}}"))
            } else if *i + 4 <= bytes.len() {
                let hex = &src[*i..*i + 4];
                *i += 4;
                let code = u32::from_str_radix(hex, 16)
                    .map_err(|_| format!("line {line}: invalid unicode escape \\u{hex}"))?;
                char::from_u32(code)
                    .ok_or_else(|| format!("line {line}: invalid unicode code point \\u{hex}"))
            } else {
                Err(format!("line {line}: incomplete unicode escape"))
            }
        }
        other => {
            if other == '\n' {
                *line += 1;
            }
            Ok(other)
        }
    }
}

fn lex_string(src: &str, i: &mut usize, line: &mut usize, quote: u8) -> Result<String, String> {
    let bytes = src.as_bytes();
    *i += 1;
    let mut s = String::new();
    while *i < bytes.len() {
        let ch = src[*i..].chars().next().unwrap();
        if ch as u8 == quote && ch.is_ascii() {
            *i += 1;
            return Ok(s);
        }
        if ch == '\\' {
            *i += 1;
            s.push(lex_escape(src, i, line)?);
        } else {
            if ch == '\n' {
                return Err(format!("line {line}: unterminated string literal"));
            }
            s.push(ch);
            *i += ch.len_utf8();
        }
    }
    Err(format!("line {line}: unterminated string literal"))
}

fn lex_template(src: &str, i: &mut usize, line: &mut usize) -> Result<Vec<RawTemplatePart>, String> {
    let bytes = src.as_bytes();
    *i += 1;
    let mut parts = Vec::new();
    let mut text = String::new();
    while *i < bytes.len() {
        let ch = src[*i..].chars().next().unwrap();
        if ch == '`' {
            *i += 1;
            if !text.is_empty() {
                parts.push(RawTemplatePart::Text(text));
            }
            return Ok(parts);
        }
        if ch == '\\' {
            *i += 1;
            text.push(lex_escape(src, i, line)?);
            continue;
        }
        if ch == '$' && *i + 1 < bytes.len() && bytes[*i + 1] == b'{' {
            if !text.is_empty() {
                parts.push(RawTemplatePart::Text(std::mem::take(&mut text)));
            }
            *i += 2;
            let start = *i;
            let mut brace_depth = 1usize;
            while *i < bytes.len() && brace_depth > 0 {
                let b = bytes[*i];
                match b {
                    b'/' if *i + 1 < bytes.len() && bytes[*i + 1] == b'/' => {
                        *i += 2;
                        while *i < bytes.len() && bytes[*i] != b'\n' {
                            *i += 1;
                        }
                    }
                    b'/' if *i + 1 < bytes.len() && bytes[*i + 1] == b'*' => {
                        *i += 2;
                        let mut closed = false;
                        while *i + 1 < bytes.len() {
                            if bytes[*i] == b'\n' {
                                *line += 1;
                            }
                            if bytes[*i] == b'*' && bytes[*i + 1] == b'/' {
                                *i += 2;
                                closed = true;
                                break;
                            }
                            *i += 1;
                        }
                        if !closed {
                            return Err(format!("line {line}: unterminated block comment in template expression"));
                        }
                    }
                    b'\'' | b'"' => {
                        let _ = lex_string(src, i, line, b)?;
                    }
                    b'`' => {
                        let _ = lex_template(src, i, line)?;
                    }
                    b'{' => {
                        brace_depth += 1;
                        *i += 1;
                    }
                    b'}' => {
                        brace_depth -= 1;
                        if brace_depth == 0 {
                            let code = src[start..*i].to_owned();
                            *i += 1;
                            parts.push(RawTemplatePart::Code(code));
                        } else {
                            *i += 1;
                        }
                    }
                    b'\n' => {
                        *line += 1;
                        *i += 1;
                    }
                    _ => {
                        let c = src[*i..].chars().next().unwrap();
                        *i += c.len_utf8();
                    }
                }
            }
            if brace_depth > 0 {
                return Err(format!("line {line}: unterminated template interpolation"));
            }
            continue;
        }
        if ch == '\n' {
            *line += 1;
        }
        text.push(ch);
        *i += ch.len_utf8();
    }
    Err(format!("line {line}: unterminated template literal"))
}

fn lex_number(src: &str, i: &mut usize, line: usize) -> Result<f64, String> {
    let bytes = src.as_bytes();
    let mut raw = String::new();
    let mut has_dot = false;
    while *i < bytes.len() {
        let b = bytes[*i];
        match b {
            b'0'..=b'9' => {
                raw.push(b as char);
                *i += 1;
            }
            b'_' => {
                *i += 1;
            }
            b'.' if !has_dot && *i + 1 < bytes.len() && bytes[*i + 1].is_ascii_digit() => {
                has_dot = true;
                raw.push('.');
                *i += 1;
            }
            _ => break,
        }
    }
    raw.parse::<f64>()
        .map_err(|_| format!("line {line}: invalid numeric literal '{raw}'"))
}

// ---------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    depth: usize,
}

impl Parser {
    fn peek(&self) -> &Token {
        self.tokens
            .get(self.pos)
            .unwrap_or_else(|| self.tokens.last().expect("eof token"))
    }

    fn peek_next(&self) -> &Token {
        self.tokens
            .get(self.pos + 1)
            .unwrap_or_else(|| self.tokens.last().expect("eof token"))
    }

    fn at_eof(&self) -> bool {
        matches!(self.peek().kind, TokKind::Eof)
    }

    fn bump(&mut self) -> Token {
        let tok = self.peek().clone();
        if !matches!(tok.kind, TokKind::Eof) {
            self.pos += 1;
        }
        tok
    }

    fn is_ident(&self, kw: &str) -> bool {
        matches!(&self.peek().kind, TokKind::Ident(s) if s == kw)
    }

    fn eat_ident(&mut self, kw: &str) -> bool {
        if self.is_ident(kw) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn expect_ident_kw(&mut self, kw: &str) -> Result<(), String> {
        if self.eat_ident(kw) {
            Ok(())
        } else {
            Err(format!(
                "line {}: expected '{kw}' (Workflow scripts must begin with `export const meta = {{ ... }}`)",
                self.peek().line
            ))
        }
    }

    fn expect_ident_name(&mut self) -> Result<String, String> {
        match self.bump() {
            Token {
                kind: TokKind::Ident(s),
                ..
            } => Ok(s),
            other => Err(format!("line {}: expected identifier, got {:?}", other.line, other.kind)),
        }
    }

    fn eat(&mut self, target: &TokKind) -> bool {
        if &self.peek().kind == target {
            self.bump();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, target: &TokKind, label: &str) -> Result<(), String> {
        if self.eat(target) {
            Ok(())
        } else {
            Err(format!(
                "line {}: expected {label}, got {:?}",
                self.peek().line,
                self.peek().kind
            ))
        }
    }

    fn enter(&mut self) -> Result<(), String> {
        self.depth += 1;
        if self.depth > MAX_PARSE_DEPTH {
            return Err("workflow script nesting exceeds maximum depth".to_string());
        }
        Ok(())
    }

    fn exit(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn eat_semi(&mut self) {
        let _ = self.eat(&TokKind::Semicolon);
    }

    // Strict pure-literal `export const meta = { name, description, whenToUse?, phases? }`
    fn parse_meta_header(&mut self) -> Result<WorkflowMeta, String> {
        self.expect_ident_kw("export")?;
        self.expect_ident_kw("const")?;
        self.expect_ident_kw("meta")?;
        self.expect(&TokKind::Assign, "'='")?;
        let val = self.parse_pure_literal()?;
        self.eat_semi();

        let Some(obj) = val.as_object() else {
            return Err("export const meta must be a plain object literal".to_string());
        };
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "meta.name must be a non-empty string literal".to_string())?
            .to_owned();
        let description = obj
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "meta.description must be a non-empty string literal".to_string())?
            .to_owned();
        let when_to_use = obj
            .get("whenToUse")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let mut phases = Vec::new();
        if let Some(raw_phases) = obj.get("phases") {
            let arr = raw_phases
                .as_array()
                .ok_or_else(|| "meta.phases must be an array of { title, detail? }".to_string())?;
            for item in arr {
                let po = item.as_object().ok_or_else(|| {
                    "each meta.phases entry must be an object literal".to_string()
                })?;
                let title = po
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        "each meta.phases entry must have a non-empty string title".to_string()
                    })?
                    .to_owned();
                let detail = po
                    .get("detail")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                phases.push(WorkflowPhaseMeta { title, detail });
            }
        }
        Ok(WorkflowMeta {
            name,
            description,
            when_to_use,
            phases,
        })
    }

    fn parse_pure_literal(&mut self) -> Result<Value, String> {
        self.enter()?;
        let res = match self.peek().kind.clone() {
            TokKind::Str(s) => {
                self.bump();
                Ok(Value::String(s))
            }
            TokKind::Number(n) => {
                self.bump();
                serde_json::Number::from_f64(n)
                    .map(Value::Number)
                    .ok_or_else(|| "meta cannot contain NaN or Infinity".to_string())
            }
            TokKind::Minus => {
                self.bump();
                match self.bump().kind {
                    TokKind::Number(n) => serde_json::Number::from_f64(-n)
                        .map(Value::Number)
                        .ok_or_else(|| "meta cannot contain NaN or Infinity".to_string()),
                    _ => Err("meta unary '-' only allows a numeric literal".to_string()),
                }
            }
            TokKind::Ident(ref s) if s == "true" => {
                self.bump();
                Ok(Value::Bool(true))
            }
            TokKind::Ident(ref s) if s == "false" => {
                self.bump();
                Ok(Value::Bool(false))
            }
            TokKind::Ident(ref s) if s == "null" => {
                self.bump();
                Ok(Value::Null)
            }
            TokKind::LBracket => {
                self.bump();
                let mut arr = Vec::new();
                while !self.eat(&TokKind::RBracket) {
                    if self.at_eof() {
                        return Err("unterminated array literal in meta".to_string());
                    }
                    if matches!(self.peek().kind, TokKind::Spread) {
                        return Err("meta must be pure literals (spreads are forbidden)".to_string());
                    }
                    arr.push(self.parse_pure_literal()?);
                    if !self.eat(&TokKind::Comma) {
                        self.expect(&TokKind::RBracket, "']'")?;
                        break;
                    }
                }
                Ok(Value::Array(arr))
            }
            TokKind::LBrace => {
                self.bump();
                let mut map = serde_json::Map::new();
                while !self.eat(&TokKind::RBrace) {
                    if self.at_eof() {
                        return Err("unterminated object literal in meta".to_string());
                    }
                    if matches!(self.peek().kind, TokKind::Spread | TokKind::LBracket) {
                        return Err(
                            "meta must be pure literals (spreads and computed keys are forbidden)"
                                .to_string(),
                        );
                    }
                    let key = match self.bump() {
                        Token {
                            kind: TokKind::Ident(k),
                            ..
                        }
                        | Token {
                            kind: TokKind::Str(k),
                            ..
                        } => k,
                        other => {
                            return Err(format!(
                                "line {}: meta object key must be an identifier or string literal, got {:?}",
                                other.line, other.kind
                            ));
                        }
                    };
                    if matches!(key.as_str(), "__proto__" | "constructor" | "prototype") {
                        return Err(format!("meta cannot contain reserved key '{key}'"));
                    }
                    if !self.eat(&TokKind::Colon) {
                        return Err(format!(
                            "line {}: meta must use pure key: literal pairs (no shorthand/methods/getters)",
                            self.peek().line
                        ));
                    }
                    let val = self.parse_pure_literal()?;
                    map.insert(key, val);
                    if !self.eat(&TokKind::Comma) {
                        self.expect(&TokKind::RBrace, "'}'")?;
                        break;
                    }
                }
                Ok(Value::Object(map))
            }
            TokKind::Template(_) => Err(
                "meta must be pure literals (template literals are forbidden)".to_string(),
            ),
            other => Err(format!(
                "line {}: meta must contain only pure literals (no variables or calls), got {:?}",
                self.peek().line,
                other
            )),
        };
        self.exit();
        res
    }

    fn parse_stmt(&mut self) -> Result<Stmt, String> {
        self.enter()?;
        let res = self.parse_stmt_inner();
        self.exit();
        res
    }

    fn parse_stmt_inner(&mut self) -> Result<Stmt, String> {
        if self.eat(&TokKind::Semicolon) {
            return Ok(Stmt::Empty);
        }
        if self.is_ident("export") {
            return Err(format!(
                "line {}: 'export' is only allowed for the leading `export const meta = {{ ... }}` header.",
                self.peek().line
            ));
        }
        if self.is_ident("with") {
            return Err("'with' statements are not supported in workflow scripts.".to_string());
        }
        if self.is_ident("using") {
            return Err("'await using' declarations are not supported in workflow scripts.".to_string());
        }
        if self.is_ident("const") {
            self.bump();
            let decls = self.parse_var_decls(true)?;
            self.eat_semi();
            return Ok(Stmt::VarDecl {
                is_const: true,
                decls,
            });
        }
        if self.is_ident("let") || self.is_ident("var") {
            self.bump();
            let decls = self.parse_var_decls(false)?;
            self.eat_semi();
            return Ok(Stmt::VarDecl {
                is_const: false,
                decls,
            });
        }
        if self.is_ident("function") || (self.is_ident("async") && matches!(&self.peek_next().kind, TokKind::Ident(s) if s == "function")) {
            let _ = self.eat_ident("async");
            self.expect_ident_kw("function")?;
            let name = self.expect_ident_name()?;
            let params = self.parse_func_params()?;
            let body = self.parse_block()?;
            return Ok(Stmt::FuncDecl { name, params, body });
        }
        if self.eat_ident("if") {
            self.expect(&TokKind::LParen, "'('")?;
            let cond = self.parse_expr()?;
            self.expect(&TokKind::RParen, "')'")?;
            let then_branch = self.parse_block_or_stmt()?;
            let else_branch = if self.eat_ident("else") {
                Some(self.parse_block_or_stmt()?)
            } else {
                None
            };
            return Ok(Stmt::If {
                cond,
                then_branch,
                else_branch,
            });
        }
        if self.eat_ident("while") {
            self.expect(&TokKind::LParen, "'('")?;
            let cond = self.parse_expr()?;
            self.expect(&TokKind::RParen, "')'")?;
            let body = self.parse_block_or_stmt()?;
            return Ok(Stmt::While { cond, body });
        }
        if self.eat_ident("for") {
            return self.parse_for();
        }
        if self.eat_ident("try") {
            let body = self.parse_block()?;
            let (catch_param, catch_body) = if self.eat_ident("catch") {
                let param = if self.eat(&TokKind::LParen) {
                    let name = self.expect_ident_name()?;
                    self.expect(&TokKind::RParen, "')'")?;
                    Some(name)
                } else {
                    None
                };
                (param, Some(self.parse_block()?))
            } else {
                (None, None)
            };
            let finally_body = if self.eat_ident("finally") {
                Some(self.parse_block()?)
            } else {
                None
            };
            return Ok(Stmt::Try {
                body,
                catch_param,
                catch_body,
                finally_body,
            });
        }
        if self.eat_ident("return") {
            let expr = if self.at_eof()
                || matches!(self.peek().kind, TokKind::Semicolon | TokKind::RBrace)
                || self.peek().newline_before
            {
                None
            } else {
                Some(self.parse_expr()?)
            };
            self.eat_semi();
            return Ok(Stmt::Return(expr));
        }
        if self.eat_ident("throw") {
            let expr = self.parse_expr()?;
            self.eat_semi();
            return Ok(Stmt::Throw(expr));
        }
        if self.eat_ident("break") {
            self.eat_semi();
            return Ok(Stmt::Break);
        }
        if self.eat_ident("continue") {
            self.eat_semi();
            return Ok(Stmt::Continue);
        }
        if matches!(self.peek().kind, TokKind::LBrace) {
            return Ok(Stmt::Block(self.parse_block()?));
        }
        let expr = self.parse_expr()?;
        self.eat_semi();
        Ok(Stmt::Expr(expr))
    }

    fn parse_for(&mut self) -> Result<Stmt, String> {
        self.expect(&TokKind::LParen, "'('")?;
        // Detect `for (const/let pat of expr)`
        if self.is_ident("const") || self.is_ident("let") || self.is_ident("var") {
            let save = self.pos;
            let is_const = self.is_ident("const");
            self.bump();
            if let Ok(pat) = self.parse_pattern()
                && self.eat_ident("of")
            {
                let iter = self.parse_expr()?;
                self.expect(&TokKind::RParen, "')'")?;
                let body = self.parse_block_or_stmt()?;
                return Ok(Stmt::ForOf {
                    pattern: pat,
                    iter,
                    body,
                });
            }
            self.pos = save;
            let _ = is_const;
        }
        let init = if self.eat(&TokKind::Semicolon) {
            None
        } else if self.is_ident("const") || self.is_ident("let") || self.is_ident("var") {
            let is_const = self.is_ident("const");
            self.bump();
            let decls = self.parse_var_decls(is_const)?;
            self.expect(&TokKind::Semicolon, "';'")?;
            Some(Box::new(Stmt::VarDecl { is_const, decls }))
        } else {
            let e = self.parse_expr()?;
            self.expect(&TokKind::Semicolon, "';'")?;
            Some(Box::new(Stmt::Expr(e)))
        };
        let cond = if self.eat(&TokKind::Semicolon) {
            None
        } else {
            let e = self.parse_expr()?;
            self.expect(&TokKind::Semicolon, "';'")?;
            Some(e)
        };
        let update = if self.eat(&TokKind::RParen) {
            None
        } else {
            let e = self.parse_expr()?;
            self.expect(&TokKind::RParen, "')'")?;
            Some(e)
        };
        let body = self.parse_block_or_stmt()?;
        Ok(Stmt::ForC {
            init,
            cond,
            update,
            body,
        })
    }

    fn parse_var_decls(&mut self, is_const: bool) -> Result<Vec<(Pattern, Option<Expr>)>, String> {
        let mut decls = Vec::new();
        loop {
            let pat = self.parse_pattern()?;
            let init = if self.eat(&TokKind::Assign) {
                Some(self.parse_expr()?)
            } else if is_const {
                return Err(format!(
                    "line {}: const declaration requires an initializer",
                    self.peek().line
                ));
            } else {
                None
            };
            decls.push((pat, init));
            if !self.eat(&TokKind::Comma) {
                break;
            }
        }
        Ok(decls)
    }

    fn parse_pattern(&mut self) -> Result<Pattern, String> {
        match self.peek().kind.clone() {
            TokKind::Ident(name) => {
                self.bump();
                Ok(Pattern::Ident(name))
            }
            TokKind::LBrace => {
                self.bump();
                let mut fields = Vec::new();
                while !self.eat(&TokKind::RBrace) {
                    if self.at_eof() {
                        return Err("unterminated object destructuring pattern".to_string());
                    }
                    let key = self.expect_ident_name()?;
                    let binding = if self.eat(&TokKind::Colon) {
                        self.expect_ident_name()?
                    } else {
                        key.clone()
                    };
                    fields.push((key, binding));
                    if !self.eat(&TokKind::Comma) {
                        self.expect(&TokKind::RBrace, "'}'")?;
                        break;
                    }
                }
                Ok(Pattern::Object(fields))
            }
            TokKind::LBracket => {
                self.bump();
                let mut items = Vec::new();
                while !self.eat(&TokKind::RBracket) {
                    if self.at_eof() {
                        return Err("unterminated array destructuring pattern".to_string());
                    }
                    if self.eat(&TokKind::Comma) {
                        items.push(None);
                        continue;
                    }
                    items.push(Some(self.expect_ident_name()?));
                    if !self.eat(&TokKind::Comma) {
                        self.expect(&TokKind::RBracket, "']'")?;
                        break;
                    }
                }
                Ok(Pattern::Array(items))
            }
            other => Err(format!(
                "line {}: expected binding pattern, got {:?}",
                self.peek().line,
                other
            )),
        }
    }

    fn parse_func_params(&mut self) -> Result<Vec<FuncParam>, String> {
        self.expect(&TokKind::LParen, "'('")?;
        let mut params = Vec::new();
        while !self.eat(&TokKind::RParen) {
            if self.at_eof() {
                return Err("unterminated parameter list".to_string());
            }
            if params.len() >= MAX_FUNCTION_PARAMS {
                return Err("A function can take 1,000 parameters at most.".to_string());
            }
            let pattern = self.parse_pattern()?;
            let default = if self.eat(&TokKind::Assign) {
                Some(self.parse_expr()?)
            } else {
                None
            };
            params.push(FuncParam { pattern, default });
            if !self.eat(&TokKind::Comma) {
                self.expect(&TokKind::RParen, "')'")?;
                break;
            }
        }
        Ok(params)
    }

    fn parse_block(&mut self) -> Result<Vec<Stmt>, String> {
        self.expect(&TokKind::LBrace, "'{'")?;
        let mut stmts = Vec::new();
        while !self.eat(&TokKind::RBrace) {
            if self.at_eof() {
                return Err("unterminated block '{'".to_string());
            }
            stmts.push(self.parse_stmt()?);
        }
        Ok(stmts)
    }

    fn parse_block_or_stmt(&mut self) -> Result<Vec<Stmt>, String> {
        if matches!(self.peek().kind, TokKind::LBrace) {
            self.parse_block()
        } else {
            Ok(vec![self.parse_stmt()?])
        }
    }

    fn parse_expr(&mut self) -> Result<Expr, String> {
        self.enter()?;
        let res = self.parse_assign();
        self.exit();
        res
    }

    fn parse_assign(&mut self) -> Result<Expr, String> {
        let lhs = self.parse_ternary()?;
        let op = match self.peek().kind {
            TokKind::Assign => Some(AssignOp::Assign),
            TokKind::PlusAssign => Some(AssignOp::AddAssign),
            TokKind::MinusAssign => Some(AssignOp::SubAssign),
            TokKind::MulAssign => Some(AssignOp::MulAssign),
            TokKind::DivAssign => Some(AssignOp::DivAssign),
            _ => None,
        };
        if let Some(op) = op {
            if is_super_member(&lhs) {
                return Err(
                    "writes to a member of super, which workflow scripts do not support."
                        .to_string(),
                );
            }
            self.bump();
            let value = self.parse_assign()?;
            return Ok(Expr::Assign {
                op,
                target: Box::new(lhs),
                value: Box::new(value),
            });
        }
        Ok(lhs)
    }

    fn parse_ternary(&mut self) -> Result<Expr, String> {
        let cond = self.parse_nullish()?;
        if self.eat(&TokKind::Question) {
            let then_expr = self.parse_assign()?;
            self.expect(&TokKind::Colon, "':'")?;
            let else_expr = self.parse_assign()?;
            Ok(Expr::Ternary {
                cond: Box::new(cond),
                then_expr: Box::new(then_expr),
                else_expr: Box::new(else_expr),
            })
        } else {
            Ok(cond)
        }
    }

    fn parse_nullish(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_or()?;
        while self.eat(&TokKind::Nullish) {
            let rhs = self.parse_or()?;
            lhs = Expr::Binary {
                op: BinOp::Nullish,
                left: Box::new(lhs),
                right: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn parse_or(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_and()?;
        while self.eat(&TokKind::Or) {
            let rhs = self.parse_and()?;
            lhs = Expr::Binary {
                op: BinOp::Or,
                left: Box::new(lhs),
                right: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn parse_and(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_eq()?;
        while self.eat(&TokKind::And) {
            let rhs = self.parse_eq()?;
            lhs = Expr::Binary {
                op: BinOp::And,
                left: Box::new(lhs),
                right: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn parse_eq(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_rel()?;
        loop {
            let op = match self.peek().kind {
                TokKind::StrictEq => BinOp::StrictEq,
                TokKind::StrictNeq => BinOp::StrictNeq,
                TokKind::Eq => BinOp::Eq,
                TokKind::Neq => BinOp::Neq,
                _ => break,
            };
            self.bump();
            let rhs = self.parse_rel()?;
            lhs = Expr::Binary {
                op,
                left: Box::new(lhs),
                right: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn parse_rel(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_add()?;
        loop {
            let op = match self.peek().kind {
                TokKind::Lt => BinOp::Lt,
                TokKind::Lte => BinOp::Lte,
                TokKind::Gt => BinOp::Gt,
                TokKind::Gte => BinOp::Gte,
                _ => break,
            };
            self.bump();
            let rhs = self.parse_add()?;
            lhs = Expr::Binary {
                op,
                left: Box::new(lhs),
                right: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn parse_add(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_mul()?;
        loop {
            let op = match self.peek().kind {
                TokKind::Plus => BinOp::Add,
                TokKind::Minus => BinOp::Sub,
                _ => break,
            };
            self.bump();
            let rhs = self.parse_mul()?;
            lhs = Expr::Binary {
                op,
                left: Box::new(lhs),
                right: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn parse_mul(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_unary()?;
        loop {
            let op = match self.peek().kind {
                TokKind::Star => BinOp::Mul,
                TokKind::Slash => BinOp::Div,
                TokKind::Percent => BinOp::Mod,
                _ => break,
            };
            self.bump();
            let rhs = self.parse_unary()?;
            lhs = Expr::Binary {
                op,
                left: Box::new(lhs),
                right: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> Result<Expr, String> {
        if self.is_ident("await") {
            self.bump();
            if self.is_ident("using") {
                return Err("'await using' declarations are not supported in workflow scripts.".to_string());
            }
            return Ok(Expr::Await(Box::new(self.parse_unary()?)));
        }
        if self.eat(&TokKind::Bang) {
            return Ok(Expr::Unary {
                op: UnaryOp::Not,
                expr: Box::new(self.parse_unary()?),
            });
        }
        if self.eat(&TokKind::Minus) {
            return Ok(Expr::Unary {
                op: UnaryOp::Neg,
                expr: Box::new(self.parse_unary()?),
            });
        }
        if self.eat(&TokKind::Plus) {
            return Ok(Expr::Unary {
                op: UnaryOp::Pos,
                expr: Box::new(self.parse_unary()?),
            });
        }
        if self.eat_ident("typeof") {
            return Ok(Expr::Unary {
                op: UnaryOp::Typeof,
                expr: Box::new(self.parse_unary()?),
            });
        }
        if self.eat(&TokKind::PlusPlus) {
            let target = self.parse_unary()?;
            if is_super_member(&target) {
                return Err(
                    "writes to a member of super, which workflow scripts do not support."
                        .to_string(),
                );
            }
            return Ok(Expr::Update {
                target: Box::new(target),
                increment: true,
                prefix: true,
            });
        }
        if self.eat(&TokKind::MinusMinus) {
            let target = self.parse_unary()?;
            if is_super_member(&target) {
                return Err(
                    "writes to a member of super, which workflow scripts do not support."
                        .to_string(),
                );
            }
            return Ok(Expr::Update {
                target: Box::new(target),
                increment: false,
                prefix: true,
            });
        }
        self.parse_postfix()
    }

    fn parse_postfix(&mut self) -> Result<Expr, String> {
        let mut expr = self.parse_primary()?;
        loop {
            match self.peek().kind {
                TokKind::Dot => {
                    self.bump();
                    let prop = self.expect_prop_name()?;
                    expr = Expr::Member {
                        object: Box::new(expr),
                        prop,
                        optional: false,
                    };
                }
                TokKind::QDot => {
                    self.bump();
                    if matches!(self.peek().kind, TokKind::LBracket) {
                        self.bump();
                        let index = self.parse_expr()?;
                        self.expect(&TokKind::RBracket, "']'")?;
                        expr = Expr::Index {
                            object: Box::new(expr),
                            index: Box::new(index),
                            optional: true,
                        };
                    } else if matches!(self.peek().kind, TokKind::LParen) {
                        let args = self.parse_call_args()?;
                        expr = Expr::Call {
                            callee: Box::new(expr),
                            args,
                            optional: true,
                        };
                    } else {
                        let prop = self.expect_prop_name()?;
                        expr = Expr::Member {
                            object: Box::new(expr),
                            prop,
                            optional: true,
                        };
                    }
                }
                TokKind::LBracket => {
                    self.bump();
                    let index = self.parse_expr()?;
                    self.expect(&TokKind::RBracket, "']'")?;
                    expr = Expr::Index {
                        object: Box::new(expr),
                        index: Box::new(index),
                        optional: false,
                    };
                }
                TokKind::LParen => {
                    let args = self.parse_call_args()?;
                    // Static determinism & sandbox checks (dot, optional, and string-indexed).
                    check_nondeterministic_call(&expr)?;
                    expr = Expr::Call {
                        callee: Box::new(expr),
                        args,
                        optional: false,
                    };
                }
                TokKind::PlusPlus if !self.peek().newline_before => {
                    self.bump();
                    if is_super_member(&expr) {
                        return Err(
                            "writes to a member of super, which workflow scripts do not support."
                                .to_string(),
                        );
                    }
                    expr = Expr::Update {
                        target: Box::new(expr),
                        increment: true,
                        prefix: false,
                    };
                }
                TokKind::MinusMinus if !self.peek().newline_before => {
                    self.bump();
                    if is_super_member(&expr) {
                        return Err(
                            "writes to a member of super, which workflow scripts do not support."
                                .to_string(),
                        );
                    }
                    expr = Expr::Update {
                        target: Box::new(expr),
                        increment: false,
                        prefix: false,
                    };
                }
                _ => break,
            }
        }
        Ok(expr)
    }

    fn expect_prop_name(&mut self) -> Result<String, String> {
        match self.bump() {
            Token {
                kind: TokKind::Ident(s),
                ..
            } => Ok(s),
            other => Err(format!(
                "line {}: expected property name after '.', got {:?}",
                other.line, other.kind
            )),
        }
    }

    fn parse_call_args(&mut self) -> Result<Vec<CallArg>, String> {
        self.expect(&TokKind::LParen, "'('")?;
        let mut args = Vec::new();
        while !self.eat(&TokKind::RParen) {
            if self.at_eof() {
                return Err("unterminated argument list '('".to_string());
            }
            if self.eat(&TokKind::Spread) {
                args.push(CallArg::Spread(self.parse_expr()?));
            } else {
                args.push(CallArg::Expr(self.parse_expr()?));
            }
            if !self.eat(&TokKind::Comma) {
                self.expect(&TokKind::RParen, "')'")?;
                break;
            }
        }
        Ok(args)
    }

    fn parse_primary(&mut self) -> Result<Expr, String> {
        // `async` arrow functions: `async () => ...`, `async x => ...`, `async (a, b) => ...`
        if self.is_ident("async") {
            let save = self.pos;
            self.bump();
            if let Some(arrow) = self.try_parse_arrow()? {
                return Ok(arrow);
            }
            self.pos = save;
        }
        if let Some(arrow) = self.try_parse_arrow()? {
            return Ok(arrow);
        }
        match self.peek().kind.clone() {
            TokKind::LParen => {
                self.bump();
                let expr = self.parse_expr()?;
                self.expect(&TokKind::RParen, "')'")?;
                Ok(expr)
            }
            TokKind::LBracket => {
                self.bump();
                let mut items = Vec::new();
                while !self.eat(&TokKind::RBracket) {
                    if self.at_eof() {
                        return Err("unterminated array literal".to_string());
                    }
                    if self.eat(&TokKind::Spread) {
                        items.push(ArrayItem::Spread(self.parse_expr()?));
                    } else {
                        items.push(ArrayItem::Expr(self.parse_expr()?));
                    }
                    if !self.eat(&TokKind::Comma) {
                        self.expect(&TokKind::RBracket, "']'")?;
                        break;
                    }
                }
                Ok(Expr::Array(items))
            }
            TokKind::LBrace => {
                self.bump();
                let mut entries = Vec::new();
                while !self.eat(&TokKind::RBrace) {
                    if self.at_eof() {
                        return Err("unterminated object literal".to_string());
                    }
                    if self.eat(&TokKind::Spread) {
                        entries.push(ObjEntry::Spread(self.parse_expr()?));
                    } else {
                        let (key, is_ident) = match self.bump() {
                            Token {
                                kind: TokKind::Ident(k),
                                ..
                            } => (k, true),
                            Token {
                                kind: TokKind::Str(k),
                                ..
                            } => (k, false),
                            other => {
                                return Err(format!(
                                    "line {}: expected object key, got {:?}",
                                    other.line, other.kind
                                ));
                            }
                        };
                        let value = if self.eat(&TokKind::Colon) {
                            self.parse_expr()?
                        } else if is_ident {
                            Expr::Ident(key.clone())
                        } else {
                            return Err(format!(
                                "line {}: expected ':' after string key '{key}'",
                                self.peek().line
                            ));
                        };
                        entries.push(ObjEntry::Prop { key, value });
                    }
                    if !self.eat(&TokKind::Comma) {
                        self.expect(&TokKind::RBrace, "'}'")?;
                        break;
                    }
                }
                Ok(Expr::Object(entries))
            }
            TokKind::Str(s) => {
                self.bump();
                Ok(Expr::String(s))
            }
            TokKind::Template(raw_parts) => {
                self.bump();
                let mut parts = Vec::with_capacity(raw_parts.len());
                for rp in raw_parts {
                    match rp {
                        RawTemplatePart::Text(t) => parts.push(TemplatePart::Text(t)),
                        RawTemplatePart::Code(code) => {
                            let inner_tokens = tokenize(&code)?;
                            let mut inner_parser = Parser {
                                tokens: inner_tokens,
                                pos: 0,
                                depth: self.depth + 1,
                            };
                            let expr = inner_parser.parse_expr()?;
                            if !inner_parser.at_eof() {
                                return Err(format!(
                                    "unexpected trailing tokens in template expression `{code}`"
                                ));
                            }
                            parts.push(TemplatePart::Expr(expr));
                        }
                    }
                }
                Ok(Expr::Template(parts))
            }
            TokKind::Number(n) => {
                self.bump();
                Ok(Expr::Number(n))
            }
            TokKind::Ident(s) => {
                self.bump();
                match s.as_str() {
                    "true" => Ok(Expr::Bool(true)),
                    "false" => Ok(Expr::Bool(false)),
                    "null" => Ok(Expr::Null),
                    "undefined" => Ok(Expr::Undefined),
                    "import" => {
                        if matches!(self.peek().kind, TokKind::LParen) {
                            Err("import() is not available in workflow scripts.".to_string())
                        } else {
                            Err("'import' is not available inside workflow scripts.".to_string())
                        }
                    }
                    "new" => {
                        let name = self.expect_ident_name()?;
                        if name == "Date" {
                            return Err("Date.now() / new Date() are unavailable in workflow scripts (breaks resume).".to_string());
                        }
                        let args = if matches!(self.peek().kind, TokKind::LParen) {
                            self.parse_call_args()?
                        } else {
                            Vec::new()
                        };
                        Ok(Expr::New { name, args })
                    }
                    _ => Ok(Expr::Ident(s)),
                }
            }
            other => Err(format!(
                "line {}: unexpected token {:?} in expression",
                self.peek().line,
                other
            )),
        }
    }

    fn try_parse_arrow(&mut self) -> Result<Option<Expr>, String> {
        let save = self.pos;
        if let TokKind::Ident(name) = self.peek().kind.clone() {
            if matches!(
                name.as_str(),
                "true" | "false" | "null" | "undefined" | "new" | "typeof" | "await" | "return"
            ) {
                return Ok(None);
            }
            if matches!(self.peek_next().kind, TokKind::Arrow) {
                self.bump();
                self.bump();
                let body = self.parse_arrow_body()?;
                return Ok(Some(Expr::Arrow {
                    params: vec![FuncParam {
                        pattern: Pattern::Ident(name),
                        default: None,
                    }],
                    body,
                }));
            }
            return Ok(None);
        }
        if matches!(self.peek().kind, TokKind::LParen) {
            match self.parse_func_params() {
                Ok(params) if self.eat(&TokKind::Arrow) => {
                    let body = self.parse_arrow_body()?;
                    return Ok(Some(Expr::Arrow { params, body }));
                }
                Err(err) if err.contains("1,000 parameters") => return Err(err),
                _ => {}
            }
        }
        self.pos = save;
        Ok(None)
    }

    fn parse_arrow_body(&mut self) -> Result<ArrowBody, String> {
        if matches!(self.peek().kind, TokKind::LBrace) {
            Ok(ArrowBody::Block(self.parse_block()?))
        } else {
            Ok(ArrowBody::Expr(Box::new(self.parse_assign()?)))
        }
    }
}

fn is_super_member(expr: &Expr) -> bool {
    match expr {
        Expr::Member { object, .. } | Expr::Index { object, .. } => {
            matches!(object.as_ref(), Expr::Ident(name) if name == "super")
        }
        _ => false,
    }
}

fn check_nondeterministic_call(expr: &Expr) -> Result<(), String> {
    let (obj_name, prop_name) = match expr {
        Expr::Member { object, prop, .. } => match object.as_ref() {
            Expr::Ident(n) => (n.as_str(), prop.as_str()),
            _ => return Ok(()),
        },
        Expr::Index { object, index, .. } => match (object.as_ref(), index.as_ref()) {
            (Expr::Ident(n), Expr::String(p)) => (n.as_str(), p.as_str()),
            _ => return Ok(()),
        },
        _ => return Ok(()),
    };
    if obj_name == "Math" && prop_name == "random" {
        return Err("Math.random() is unavailable in workflow scripts (breaks resume).".to_string());
    }
    if obj_name == "Date" && prop_name == "now" {
        return Err(
            "Date.now() / new Date() are unavailable in workflow scripts (breaks resume)."
                .to_string(),
        );
    }
    Ok(())
}

/// Convenience helper for extracting meta only (e.g. listing/validating scripts).
pub fn parse_meta_only(src: &str) -> Result<WorkflowMeta, String> {
    Ok(parse_workflow_script(src)?.meta)
}

/// Recursively collects plain property keys for static diagnostics if needed.
#[allow(dead_code)]
pub fn collect_phase_titles(meta: &WorkflowMeta) -> BTreeMap<String, Option<String>> {
    meta.phases
        .iter()
        .map(|p| (p.title.clone(), p.detail.clone()))
        .collect()
}
