use async_trait::async_trait;
use openo1_protocol::CapabilityKind;
use serde::Deserialize;
use serde_json::json;

use crate::context::ToolError;
use crate::context::ToolInvocation;
use crate::locks::ConcurrencyDomain;
use crate::locks::MutationDomain;
use crate::orchestrator::ApprovalRequirement;
use crate::registry::ToolHandler;
use crate::spec::FunctionToolSpec;
use crate::spec::ToolPayload;
use crate::spec::ToolResult;
use crate::spec::ToolSpec;

pub struct MathEvalHandler;

#[derive(Deserialize)]
struct MathEvalArgs {
    expression: String,
}

fn parse_args(payload: &ToolPayload) -> Result<MathEvalArgs, ToolError> {
    let ToolPayload::Function { arguments } = payload else {
        return Err(ToolError::RespondToModel(
            "math_eval expects JSON function arguments".to_string(),
        ));
    };
    serde_json::from_str(arguments).map_err(|err| {
        ToolError::RespondToModel(format!("failed to parse math_eval arguments: {err}"))
    })
}

#[async_trait]
impl ToolHandler for MathEvalHandler {
    fn name(&self) -> &'static str {
        "math_eval"
    }

    fn capability(&self) -> Option<CapabilityKind> {
        Some(CapabilityKind::Math)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "math_eval".to_string(),
            description: "Evaluates a deterministic numeric mathematical expression (supports +, -, *, /, %, ^, parentheses, pi, e, sqrt, abs, sin, cos, tan, ln, log10, exp, floor, ceil, round, min, max, pow, gcd, factorial).".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "expression": {
                        "type": "string",
                        "description": "Mathematical expression to evaluate."
                    }
                },
                "required": ["expression"],
                "additionalProperties": false
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _inv: &ToolInvocation) -> bool {
        false
    }

    fn replay_class(&self, _inv: &ToolInvocation) -> crate::registry::ReplayClass {
        crate::registry::ReplayClass::PureDeterministic
    }

    fn mutation_domain(&self, _inv: &ToolInvocation) -> MutationDomain {
        MutationDomain::InternalStateOnly
    }

    fn concurrency_domain(&self, _inv: &ToolInvocation) -> ConcurrencyDomain {
        ConcurrencyDomain::InternalStateOnly
    }

    fn approval_requirement(&self, inv: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        let _ = parse_args(&inv.payload)?;
        if !inv.context.capability_policy.allow_math {
            return Ok(ApprovalRequirement::Forbidden {
                reason: "math_eval is disabled under current CapabilityPolicy".to_string(),
            });
        }
        Ok(ApprovalRequirement::Skip)
    }

    async fn handle(&self, inv: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args = parse_args(&inv.payload)?;
        let value = eval_math_expression(&args.expression).map_err(ToolError::RespondToModel)?;
        let rendered = if value.fract() == 0.0 && value.abs() < 1e15 {
            format!("{} = {}", args.expression.trim(), value as i64)
        } else {
            format!("{} = {:.12}", args.expression.trim(), value)
                .trim_end_matches('0')
                .trim_end_matches('.')
                .to_string()
        };
        Ok(ToolResult::ok_with_metadata(
            rendered,
            json!({
                "expression": args.expression,
                "result_text": format!("{value}"),
                "is_finite": value.is_finite(),
            }),
        ))
    }
}

/// Pure-Rust recursive-descent evaluator for numeric expressions (zero dependencies).
pub fn eval_math_expression(input: &str) -> Result<f64, String> {
    let tokens = tokenize(input)?;
    let mut parser = Parser { tokens, pos: 0 };
    let val = parser.parse_expr()?;
    if parser.pos < parser.tokens.len() {
        return Err(format!(
            "unexpected trailing token at position {}",
            parser.pos
        ));
    }
    if !val.is_finite() {
        return Err("expression evaluated to non-finite value (NaN or Infinity)".to_string());
    }
    Ok(val)
}

#[derive(Debug, Clone)]
enum Token {
    Number(f64),
    Ident(String),
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Caret,
    LParen,
    RParen,
    Comma,
}

fn tokenize(input: &str) -> Result<Vec<Token>, String> {
    let bytes = input.as_bytes();
    let mut i = 0usize;
    let mut out = Vec::new();
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        match b {
            b'+' => {
                out.push(Token::Plus);
                i += 1;
            }
            b'-' => {
                out.push(Token::Minus);
                i += 1;
            }
            b'*' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                    out.push(Token::Caret);
                    i += 2;
                } else {
                    out.push(Token::Star);
                    i += 1;
                }
            }
            b'/' => {
                out.push(Token::Slash);
                i += 1;
            }
            b'%' => {
                out.push(Token::Percent);
                i += 1;
            }
            b'^' => {
                out.push(Token::Caret);
                i += 1;
            }
            b'(' => {
                out.push(Token::LParen);
                i += 1;
            }
            b')' => {
                out.push(Token::RParen);
                i += 1;
            }
            b',' => {
                out.push(Token::Comma);
                i += 1;
            }
            b'0'..=b'9' | b'.' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                    i += 1;
                }
                if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
                    i += 1;
                    if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
                        i += 1;
                    }
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                let raw = &input[start..i];
                let num = raw
                    .parse::<f64>()
                    .map_err(|e| format!("invalid number '{raw}': {e}"))?;
                out.push(Token::Number(num));
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                out.push(Token::Ident(input[start..i].to_ascii_lowercase()));
            }
            _ => {
                return Err(format!(
                    "unexpected character '{}' in math expression",
                    input[i..].chars().next().unwrap_or('?')
                ));
            }
        }
    }
    if out.is_empty() {
        return Err("empty math expression".to_string());
    }
    Ok(out)
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<Token> {
        let tok = self.tokens.get(self.pos).cloned();
        if tok.is_some() {
            self.pos += 1;
        }
        tok
    }

    fn parse_expr(&mut self) -> Result<f64, String> {
        let mut lhs = self.parse_term()?;
        loop {
            match self.peek() {
                Some(Token::Plus) => {
                    self.next();
                    lhs += self.parse_term()?;
                }
                Some(Token::Minus) => {
                    self.next();
                    lhs -= self.parse_term()?;
                }
                _ => break,
            }
        }
        Ok(lhs)
    }

    fn parse_term(&mut self) -> Result<f64, String> {
        let mut lhs = self.parse_power()?;
        loop {
            match self.peek() {
                Some(Token::Star) => {
                    self.next();
                    lhs *= self.parse_power()?;
                }
                Some(Token::Slash) => {
                    self.next();
                    let rhs = self.parse_power()?;
                    if rhs == 0.0 {
                        return Err("division by zero".to_string());
                    }
                    lhs /= rhs;
                }
                Some(Token::Percent) => {
                    self.next();
                    let rhs = self.parse_power()?;
                    if rhs == 0.0 {
                        return Err("modulo by zero".to_string());
                    }
                    lhs %= rhs;
                }
                _ => break,
            }
        }
        Ok(lhs)
    }

    fn parse_power(&mut self) -> Result<f64, String> {
        let base = self.parse_unary()?;
        if matches!(self.peek(), Some(Token::Caret)) {
            self.next();
            let exp = self.parse_power()?;
            Ok(base.powf(exp))
        } else {
            Ok(base)
        }
    }

    fn parse_unary(&mut self) -> Result<f64, String> {
        match self.peek() {
            Some(Token::Plus) => {
                self.next();
                self.parse_unary()
            }
            Some(Token::Minus) => {
                self.next();
                Ok(-self.parse_unary()?)
            }
            _ => self.parse_primary(),
        }
    }

    fn parse_primary(&mut self) -> Result<f64, String> {
        match self.next() {
            Some(Token::Number(n)) => Ok(n),
            Some(Token::LParen) => {
                let v = self.parse_expr()?;
                match self.next() {
                    Some(Token::RParen) => Ok(v),
                    _ => Err("missing closing parenthesis ')'".to_string()),
                }
            }
            Some(Token::Ident(name)) => {
                if matches!(self.peek(), Some(Token::LParen)) {
                    self.next();
                    let mut args = Vec::new();
                    if !matches!(self.peek(), Some(Token::RParen)) {
                        loop {
                            args.push(self.parse_expr()?);
                            if matches!(self.peek(), Some(Token::Comma)) {
                                self.next();
                            } else {
                                break;
                            }
                        }
                    }
                    if !matches!(self.next(), Some(Token::RParen)) {
                        return Err(format!("missing ')' after function '{name}'"));
                    }
                    eval_function(&name, &args)
                } else {
                    match name.as_str() {
                        "pi" => Ok(std::f64::consts::PI),
                        "e" => Ok(std::f64::consts::E),
                        "tau" => Ok(std::f64::consts::TAU),
                        other => Err(format!("unknown math identifier '{other}'")),
                    }
                }
            }
            _ => Err("unexpected end of math expression".to_string()),
        }
    }
}

fn eval_function(name: &str, args: &[f64]) -> Result<f64, String> {
    let expect_arity = |n: usize| -> Result<(), String> {
        if args.len() != n {
            Err(format!(
                "function '{name}' expects {n} argument(s), got {}",
                args.len()
            ))
        } else {
            Ok(())
        }
    };
    match name {
        "sqrt" => {
            expect_arity(1)?;
            Ok(args[0].sqrt())
        }
        "abs" => {
            expect_arity(1)?;
            Ok(args[0].abs())
        }
        "sin" => {
            expect_arity(1)?;
            Ok(args[0].sin())
        }
        "cos" => {
            expect_arity(1)?;
            Ok(args[0].cos())
        }
        "tan" => {
            expect_arity(1)?;
            Ok(args[0].tan())
        }
        "ln" => {
            expect_arity(1)?;
            Ok(args[0].ln())
        }
        "log10" => {
            expect_arity(1)?;
            Ok(args[0].log10())
        }
        "log2" => {
            expect_arity(1)?;
            Ok(args[0].log2())
        }
        "exp" => {
            expect_arity(1)?;
            Ok(args[0].exp())
        }
        "floor" => {
            expect_arity(1)?;
            Ok(args[0].floor())
        }
        "ceil" => {
            expect_arity(1)?;
            Ok(args[0].ceil())
        }
        "round" => {
            expect_arity(1)?;
            Ok(args[0].round())
        }
        "pow" => {
            expect_arity(2)?;
            Ok(args[0].powf(args[1]))
        }
        "min" => {
            if args.is_empty() {
                return Err("min requires at least 1 argument".to_string());
            }
            Ok(args.iter().copied().fold(f64::INFINITY, f64::min))
        }
        "max" => {
            if args.is_empty() {
                return Err("max requires at least 1 argument".to_string());
            }
            Ok(args.iter().copied().fold(f64::NEG_INFINITY, f64::max))
        }
        "gcd" => {
            expect_arity(2)?;
            let mut a = args[0].round().abs() as u64;
            let mut b = args[1].round().abs() as u64;
            while b != 0 {
                let t = a % b;
                a = b;
                b = t;
            }
            Ok(a as f64)
        }
        "factorial" => {
            expect_arity(1)?;
            let n = args[0];
            if n < 0.0 || n.fract() != 0.0 || n > 170.0 {
                return Err("factorial requires an integer in 0..=170".to_string());
            }
            let mut acc = 1.0f64;
            for k in 2..=(n as u64) {
                acc *= k as f64;
            }
            Ok(acc)
        }
        other => Err(format!("unsupported math function '{other}'")),
    }
}
