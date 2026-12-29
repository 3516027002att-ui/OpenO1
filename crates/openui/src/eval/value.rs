use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Map as JsonMap, Number as JsonNumber, Value as JsonValue};

use crate::eval::builtins::EnvFrame;
use crate::syntax::ast::{DataSources, NodeId, Span, Stmt};

#[derive(Debug, Clone)]
pub struct ComponentNode {
    pub id: String,
    pub name: String,
    pub props: BTreeMap<String, Val>,
    /// Maps prop name -> `$state` identifier when the argument was passed directly as `$var`.
    pub state_bindings: BTreeMap<String, String>,
    pub raw_args: Vec<Val>,
    pub span: Span,
    pub data_sources: DataSources,
}

#[derive(Debug, Clone)]
pub struct ActionCall {
    pub kind: String,
    pub args: Vec<Val>,
    /// Deferred statement + argument AST node IDs so `$state` resolves live at
    /// click time (and sequential `@Set` steps chain) while `@Each` loop vars
    /// stay frozen inside `ActionVal::env`.
    pub deferred: Option<(Arc<Stmt>, Vec<NodeId>)>,
}

/// Deferred action capturing an immutable `Arc<EnvFrame>` snapshot so loop
/// variables from `@Each` freeze at creation time while `$state` resolves live.
#[derive(Debug, Clone)]
pub struct ActionVal {
    pub steps: Vec<ActionCall>,
    pub env: Option<Arc<EnvFrame>>,
}

#[derive(Debug, Clone, Default)]
pub enum Val {
    #[default]
    Null,
    Bool(bool),
    Num(f64),
    Str(Arc<str>),
    Arr(Arc<[Val]>),
    Obj(Arc<BTreeMap<String, Val>>),
    Component(Arc<ComponentNode>),
    Action(Arc<ActionVal>),
    QueryRef(String),
}

impl Val {
    pub fn str(s: impl Into<String>) -> Self {
        Self::Str(Arc::from(s.into()))
    }

    pub fn from_json(v: &JsonValue) -> Self {
        match v {
            JsonValue::Null => Self::Null,
            JsonValue::Bool(b) => Self::Bool(*b),
            JsonValue::Number(n) => Self::Num(n.as_f64().unwrap_or(f64::NAN)),
            JsonValue::String(s) => Self::Str(Arc::from(s.as_str())),
            JsonValue::Array(items) => {
                Self::Arr(items.iter().map(Self::from_json).collect::<Vec<_>>().into())
            }
            JsonValue::Object(map) => {
                let mut b = BTreeMap::new();
                for (k, val) in map {
                    b.insert(k.clone(), Self::from_json(val));
                }
                Self::Obj(Arc::new(b))
            }
        }
    }

    pub fn to_json(&self) -> JsonValue {
        match self {
            Self::Null | Self::Action(_) | Self::Component(_) => JsonValue::Null,
            Self::QueryRef(name) => JsonValue::String(format!("QueryRef({name})")),
            Self::Bool(b) => JsonValue::Bool(*b),
            Self::Num(n) => JsonNumber::from_f64(*n)
                .map(JsonValue::Number)
                .unwrap_or(JsonValue::Null),
            Self::Str(s) => JsonValue::String(s.as_ref().to_owned()),
            Self::Arr(items) => JsonValue::Array(items.iter().map(Self::to_json).collect()),
            Self::Obj(map) => {
                let mut out = JsonMap::new();
                for (k, v) in map.iter() {
                    out.insert(k.clone(), v.to_json());
                }
                JsonValue::Object(out)
            }
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_ref()),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Val]> {
        match self {
            Self::Arr(items) => Some(items.as_ref()),
            _ => None,
        }
    }

    pub fn as_obj(&self) -> Option<&BTreeMap<String, Val>> {
        match self {
            Self::Obj(map) => Some(map.as_ref()),
            _ => None,
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Bool(_) => "boolean",
            Self::Num(_) => "number",
            Self::Str(_) => "string",
            Self::Arr(_) => "array",
            Self::Obj(_) => "object",
            Self::Component(_) => "component",
            Self::Action(_) => "action",
            Self::QueryRef(_) => "query",
        }
    }
}

/// ECMA-262 `ToBoolean`.
pub fn to_boolean(v: &Val) -> bool {
    match v {
        Val::Null => false,
        Val::Bool(b) => *b,
        Val::Num(n) => *n != 0.0 && !n.is_nan(),
        Val::Str(s) => !s.is_empty(),
        Val::Arr(_) | Val::Obj(_) | Val::Component(_) | Val::Action(_) | Val::QueryRef(_) => true,
    }
}

/// ECMA-262 `ToNumber`.
pub fn to_number(v: &Val) -> f64 {
    match v {
        Val::Null => 0.0,
        Val::Bool(true) => 1.0,
        Val::Bool(false) => 0.0,
        Val::Num(n) => *n,
        Val::Str(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                0.0
            } else {
                trimmed.parse::<f64>().unwrap_or(f64::NAN)
            }
        }
        Val::Arr(items) => match items.len() {
            0 => 0.0,
            1 => to_number(&items[0]),
            _ => f64::NAN,
        },
        Val::Obj(_) | Val::Component(_) | Val::Action(_) | Val::QueryRef(_) => f64::NAN,
    }
}

/// OpenUI arithmetic/comparison conversion (`spec/language.md` §3.1):
/// follows ECMA-262 `ToNumber`, mapping `NaN` to `0.0` so `NaN` never appears
/// in arithmetic or numeric comparisons (while keeping `loose_eq` ECMA-262 exact).
#[inline]
pub fn to_num_finite(v: &Val) -> f64 {
    let n = to_number(v);
    if n.is_nan() { 0.0 } else { n }
}

/// ECMA-262 string conversion.
pub fn to_string_js(v: &Val) -> String {
    match v {
        Val::Null => "null".into(),
        Val::Bool(true) => "true".into(),
        Val::Bool(false) => "false".into(),
        Val::Num(n) => {
            if n.is_nan() {
                "NaN".into()
            } else if n.is_infinite() {
                if *n > 0.0 {
                    "Infinity".into()
                } else {
                    "-Infinity".into()
                }
            } else if *n == 0.0 {
                "0".into()
            } else if n.fract() == 0.0 && n.abs() < 1e15 {
                format!("{:.0}", *n)
            } else {
                format!("{n}")
            }
        }
        Val::Str(s) => s.as_ref().to_owned(),
        Val::Arr(items) => items
            .iter()
            .map(|item| {
                if item.is_null() {
                    String::new()
                } else {
                    to_string_js(item)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Val::Obj(_) => "[object Object]".into(),
        Val::Component(c) => format!("[Component {}]", c.name),
        Val::Action(_) => "[Action]".into(),
        Val::QueryRef(name) => format!("[Query {name}]"),
    }
}

/// JavaScript `Math.round(n * factor) / factor` — rounds **toward +∞**, unlike
/// Rust's `f64::round()` which rounds halfway cases away from zero.
///
/// For example:
/// - `js_round(-1.5, 0) == -1.0` (Rust `(-1.5_f64).round() == -2.0`)
/// - `js_round(1.5, 0) == 2.0`
/// - `js_round(-0.5, 0) == 0.0` (normalizes `-0.0` to `+0.0`)
pub fn js_round(n: f64, decimals: i32) -> f64 {
    if !n.is_finite() {
        return n;
    }
    let factor = 10_f64.powi(decimals.clamp(-15, 15));
    let scaled = n * factor;
    if !scaled.is_finite() {
        return n;
    }
    // Avoid `(scaled + 0.5).floor()` precision loss on `0.49999999999999994` and
    // integers above `2^52`.
    let floor = scaled.floor();
    let rounded = if scaled - floor >= 0.5 {
        floor + 1.0
    } else {
        floor
    };
    let result = rounded / factor;
    if result == 0.0 { 0.0 } else { result }
}

/// ECMA-262 strict equality (`===`).
pub fn strict_eq(a: &Val, b: &Val) -> bool {
    match (a, b) {
        (Val::Null, Val::Null) => true,
        (Val::Bool(x), Val::Bool(y)) => x == y,
        (Val::Num(x), Val::Num(y)) => x == y, // NaN != NaN, +0.0 == -0.0
        (Val::Str(x), Val::Str(y)) => x.as_ref() == y.as_ref(),
        (Val::QueryRef(x), Val::QueryRef(y)) => x == y,
        (Val::Arr(x), Val::Arr(y)) => Arc::ptr_eq(x, y),
        (Val::Obj(x), Val::Obj(y)) => Arc::ptr_eq(x, y),
        (Val::Component(x), Val::Component(y)) => Arc::ptr_eq(x, y),
        (Val::Action(x), Val::Action(y)) => Arc::ptr_eq(x, y),
        _ => false,
    }
}

/// ECMA-262 abstract (loose) equality (`==`) used by OpenUI `@Filter` and `==`/`!=`.
pub fn loose_eq(a: &Val, b: &Val) -> bool {
    match (a, b) {
        (Val::Null, Val::Null) => true,
        (Val::Bool(x), Val::Bool(y)) => x == y,
        (Val::Num(x), Val::Num(y)) => x == y,
        (Val::Str(x), Val::Str(y)) => x.as_ref() == y.as_ref(),
        (Val::Bool(_), _) => loose_eq(&Val::Num(to_number(a)), b),
        (_, Val::Bool(_)) => loose_eq(a, &Val::Num(to_number(b))),
        (Val::Num(x), Val::Str(_)) => *x == to_number(b),
        (Val::Str(_), Val::Num(y)) => to_number(a) == *y,
        (Val::Arr(x), Val::Arr(y)) => Arc::ptr_eq(x, y) || (x.len() == y.len() && x.iter().zip(y.iter()).all(|(l, r)| loose_eq(l, r))),
        (Val::Obj(x), Val::Obj(y)) => Arc::ptr_eq(x, y),
        (Val::QueryRef(x), Val::QueryRef(y)) => x == y,
        _ => false,
    }
}

/// Deterministic canonical cache key for `Query(tool, args)`.
/// Sorts all nested object keys recursively so `{a:1,b:2}` and `{b:2,a:1}` share one slot.
pub fn canonical_query_key(tool: &str, args: &Val) -> String {
    let json = args.to_json();
    let canon = canonicalize_json(&json);
    format!(
        "{tool}::{}",
        serde_json::to_string(&canon).unwrap_or_else(|_| "null".into())
    )
}

fn canonicalize_json(v: &JsonValue) -> JsonValue {
    match v {
        JsonValue::Array(items) => {
            JsonValue::Array(items.iter().map(canonicalize_json).collect())
        }
        JsonValue::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = JsonMap::new();
            for k in keys {
                out.insert(k.clone(), canonicalize_json(&map[k]));
            }
            JsonValue::Object(out)
        }
        other => other.clone(),
    }
}

/// Serializable summary of an action effect emitted for host execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum RuntimeActionEffect {
    SetState {
        var: String,
        value: JsonValue,
    },
    ResetState {
        vars: Vec<String>,
    },
    ToAssistant {
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<JsonValue>,
    },
    OpenUrl {
        url: String,
    },
    RunQuery {
        query_name: String,
    },
}
