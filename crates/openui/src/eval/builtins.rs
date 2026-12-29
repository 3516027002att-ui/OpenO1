use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::eval::value::{js_round, loose_eq, to_number, to_string_js, Val};
use crate::{Diagnostic, ErrorCode};

/// All 14 built-in OpenUI Lang functions (`lang-core@1.4.2` `builtins.ts`).
pub const BUILTIN_FUNCTIONS: &[&str] = &[
    "@Count", "@First", "@Last", "@Sum", "@Avg", "@Min", "@Max", "@Sort", "@Filter", "@Round",
    "@Abs", "@Floor", "@Ceil", "@Each",
];

/// All 5 built-in OpenUI Lang actions.
pub const BUILTIN_ACTIONS: &[&str] = &["@Run", "@ToAssistant", "@OpenUrl", "@Set", "@Reset"];

/// Pluggable string collation hook for `@Sort`. Defaults to zero-`icu_*`
/// [`DefaultCollator`]; downstream callers may enable locale collation without
/// bloating the core crate dependency tree.
pub trait CollationHook: Send + Sync {
    fn cmp_str(&self, a: &str, b: &str) -> Ordering;
}

/// Default zero-dependency collator (case-insensitive ASCII ordering with
/// deterministic UTF-8 scalar tie-break).
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultCollator;

impl CollationHook for DefaultCollator {
    fn cmp_str(&self, a: &str, b: &str) -> Ordering {
        let mut ca = a.chars();
        let mut cb = b.chars();
        let mut secondary = Ordering::Equal;
        let mut tertiary = Ordering::Equal;
        loop {
            match (ca.next(), cb.next()) {
                (Some(x), Some(y)) => {
                    let bx = fold_latin_base(x);
                    let by = fold_latin_base(y);
                    let p = bx.cmp(&by);
                    if p != Ordering::Equal {
                        return p;
                    }
                    if secondary == Ordering::Equal {
                        let lx = x.to_ascii_lowercase();
                        let ly = y.to_ascii_lowercase();
                        secondary = lx.cmp(&ly);
                    }
                    if tertiary == Ordering::Equal {
                        // `localeCompare` orders lowercase before uppercase (`b` < `B`).
                        let ox = (x.is_ascii_uppercase() as u8, x);
                        let oy = (y.is_ascii_uppercase() as u8, y);
                        tertiary = ox.cmp(&oy);
                    }
                }
                (None, Some(_)) => return Ordering::Less,
                (Some(_), None) => return Ordering::Greater,
                (None, None) => {
                    if secondary != Ordering::Equal {
                        return secondary;
                    }
                    return tertiary;
                }
            }
        }
    }
}

/// Lightweight Latin-1 diacritic folding for zero-`icu_*` `localeCompare`-style
/// ordering (e.g. `é` groups with `e` before `Z`).
fn fold_latin_base(c: char) -> char {
    match c {
        'à'..='å' | 'À'..='Å' => 'a',
        'ç' | 'Ç' => 'c',
        'è'..='ë' | 'È'..='Ë' => 'e',
        'ì'..='ï' | 'Ì'..='Ï' => 'i',
        'ñ' | 'Ñ' => 'n',
        'ò'..='ö' | 'ø' | 'Ò'..='Ö' | 'Ø' => 'o',
        'ù'..='ü' | 'Ù'..='Ü' => 'u',
        'ý' | 'ÿ' | 'Ý' => 'y',
        other => other.to_ascii_lowercase(),
    }
}

/// Immutable linked-list environment frame for lazy `@Each` loops and deferred
/// `Action` closures. Cloning an `Arc<EnvFrame>` is O(1) — zero AST deep copies.
#[derive(Debug, Clone)]
pub struct EnvFrame {
    pub parent: Option<Arc<EnvFrame>>,
    pub var: String,
    pub val: Val,
}

impl EnvFrame {
    pub fn extend(parent: Option<Arc<EnvFrame>>, var: impl Into<String>, val: Val) -> Arc<Self> {
        Arc::new(Self {
            parent,
            var: var.into(),
            val,
        })
    }

    pub fn lookup<'a>(mut cur: Option<&'a EnvFrame>, name: &str) -> Option<&'a Val> {
        while let Some(frame) = cur {
            if frame.var == name {
                return Some(&frame.val);
            }
            cur = frame.parent.as_deref();
        }
        None
    }
}

pub fn is_builtin_function(name: &str) -> bool {
    BUILTIN_FUNCTIONS.contains(&name)
}

pub fn is_builtin_action(name: &str) -> bool {
    BUILTIN_ACTIONS.contains(&name)
}

/// Evaluates the 13 eager built-in functions (`@Each` is handled lazily by `DagEvaluator`).
pub fn eval_builtin_fn(
    name: &str,
    args: &[Val],
    collator: &dyn CollationHook,
) -> Result<Val, Diagnostic> {
    let first_arr = || -> &[Val] {
        args.first().and_then(Val::as_array).unwrap_or(&[])
    };
    let field_val = |item: &Val, field: Option<&str>| -> Val {
        match (item, field) {
            (Val::Obj(map), Some(f)) => map.get(f).cloned().unwrap_or(Val::Null),
            _ => item.clone(),
        }
    };

    match name {
        "@Count" => {
            let len = match args.first() {
                Some(Val::Arr(a)) => a.len(),
                Some(Val::Str(s)) => s.chars().count(),
                Some(Val::Obj(m)) => m.len(),
                Some(Val::Null) | None => 0,
                _ => 1,
            };
            Ok(Val::Num(len as f64))
        }
        "@First" => Ok(first_arr().first().cloned().unwrap_or(Val::Null)),
        "@Last" => Ok(first_arr().last().cloned().unwrap_or(Val::Null)),
        "@Sum" => {
            let field = args.get(1).and_then(Val::as_str);
            let sum = first_arr().iter().fold(0.0, |acc, item| {
                let n = to_number(&field_val(item, field));
                if n.is_finite() { acc + n } else { acc }
            });
            Ok(Val::Num(sum))
        }
        "@Avg" => {
            let field = args.get(1).and_then(Val::as_str);
            let mut sum = 0.0;
            let mut count = 0usize;
            for item in first_arr() {
                let n = to_number(&field_val(item, field));
                if n.is_finite() {
                    sum += n;
                    count += 1;
                }
            }
            Ok(if count == 0 {
                Val::Num(0.0)
            } else {
                Val::Num(sum / count as f64)
            })
        }
        "@Min" => {
            let field = args.get(1).and_then(Val::as_str);
            let mut best: Option<f64> = None;
            for item in first_arr() {
                let n = to_number(&field_val(item, field));
                if n.is_finite() {
                    best = Some(best.map_or(n, |cur| cur.min(n)));
                }
            }
            Ok(best.map_or(Val::Null, Val::Num))
        }
        "@Max" => {
            let field = args.get(1).and_then(Val::as_str);
            let mut best: Option<f64> = None;
            for item in first_arr() {
                let n = to_number(&field_val(item, field));
                if n.is_finite() {
                    best = Some(best.map_or(n, |cur| cur.max(n)));
                }
            }
            Ok(best.map_or(Val::Null, Val::Num))
        }
        "@Sort" => {
            // Spec §3.4: a non-array is returned unchanged.
            let Some(slice) = args.first().and_then(Val::as_array) else {
                return Ok(args.first().cloned().unwrap_or(Val::Null));
            };
            let mut items = slice.to_vec();
            let field = args
                .get(1)
                .and_then(Val::as_str)
                .filter(|s| !s.is_empty());
            let desc = args
                .get(2)
                .and_then(Val::as_str)
                .is_some_and(|d| d.eq_ignore_ascii_case("desc"));
            items.sort_by(|a, b| {
                let va = field_val(a, field);
                let vb = field_val(b, field);
                let ord = compare_vals(&va, &vb, collator);
                if desc { ord.reverse() } else { ord }
            });
            Ok(Val::Arr(items.into()))
        }
        "@Filter" => {
            // @Filter(arr, field, op, target) OR @Filter(arr, field, target)
            let arr = first_arr();
            let field = args.get(1).and_then(Val::as_str);
            let (op, target) = if args.len() >= 4 {
                (args.get(2).and_then(Val::as_str).unwrap_or("=="), args.get(3).unwrap_or(&Val::Null))
            } else {
                ("==", args.get(2).unwrap_or(&Val::Null))
            };
            let mut out = Vec::new();
            for item in arr {
                let lhs = field_val(item, field);
                let matched = match op {
                    "==" => loose_eq(&lhs, target),
                    "!=" => !loose_eq(&lhs, target),
                    "===" => crate::eval::value::strict_eq(&lhs, target),
                    "!==" => !crate::eval::value::strict_eq(&lhs, target),
                    ">" => compare_numeric(&lhs, target, |a, b| a > b),
                    "<" => compare_numeric(&lhs, target, |a, b| a < b),
                    ">=" => compare_numeric(&lhs, target, |a, b| a >= b),
                    "<=" => compare_numeric(&lhs, target, |a, b| a <= b),
                    "contains" => to_string_js(&lhs)
                        .to_ascii_lowercase()
                        .contains(&to_string_js(target).to_ascii_lowercase()),
                    "startsWith" => to_string_js(&lhs)
                        .to_ascii_lowercase()
                        .starts_with(&to_string_js(target).to_ascii_lowercase()),
                    "endsWith" => to_string_js(&lhs)
                        .to_ascii_lowercase()
                        .ends_with(&to_string_js(target).to_ascii_lowercase()),
                    _ => false,
                };
                if matched {
                    out.push(item.clone());
                }
            }
            Ok(Val::Arr(out.into()))
        }
        "@Round" => {
            let decimals = args.get(1).map(|v| to_number(v) as i32).unwrap_or(0);
            let target = args.first().unwrap_or(&Val::Null);
            Ok(map_math_val(target, |n| js_round(n, decimals)))
        }
        "@Abs" => {
            let target = args.first().unwrap_or(&Val::Null);
            Ok(map_math_val(target, f64::abs))
        }
        "@Floor" => {
            let target = args.first().unwrap_or(&Val::Null);
            Ok(map_math_val(target, f64::floor))
        }
        "@Ceil" => {
            let target = args.first().unwrap_or(&Val::Null);
            Ok(map_math_val(target, f64::ceil))
        }
        _ => Err(Diagnostic::error(
            ErrorCode::UnknownFunction,
            format!("unknown built-in function '{name}'"),
        )),
    }
}

fn map_math_val(val: &Val, f: impl Fn(f64) -> f64 + Copy) -> Val {
    match val {
        Val::Arr(items) => {
            Val::Arr(items.iter().map(|el| map_math_val(el, f)).collect::<Vec<_>>().into())
        }
        other => Val::Num(f(to_number(other))),
    }
}

fn compare_numeric(a: &Val, b: &Val, pred: impl FnOnce(f64, f64) -> bool) -> bool {
    let na = to_number(a);
    let nb = to_number(b);
    !na.is_nan() && !nb.is_nan() && pred(na, nb)
}

fn try_numeric_sort_key(v: &Val) -> Option<f64> {
    match v {
        Val::Num(n) => Some(*n),
        Val::Str(s) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                t.parse::<f64>().ok().filter(|n| n.is_finite())
            }
        }
        _ => None,
    }
}

fn compare_vals(a: &Val, b: &Val, collator: &dyn CollationHook) -> Ordering {
    match (a, b) {
        (Val::Null, Val::Null) => Ordering::Equal,
        // Spec §3.4: null compares as "" so it sorts before non-empty strings.
        (Val::Null, _) => Ordering::Less,
        (_, Val::Null) => Ordering::Greater,
        (Val::Num(x), Val::Num(y)) => match (x.is_nan(), y.is_nan()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => x.partial_cmp(y).unwrap_or(Ordering::Equal),
        },
        _ => {
            if let (Some(nx), Some(ny)) = (try_numeric_sort_key(a), try_numeric_sort_key(b)) {
                return nx.partial_cmp(&ny).unwrap_or(Ordering::Equal);
            }
            collator.cmp_str(&to_string_js(a), &to_string_js(b))
        }
    }
}

/// Helper to build a lightweight object value from key/value pairs.
pub fn obj_val(pairs: impl IntoIterator<Item = (String, Val)>) -> Val {
    let mut map = BTreeMap::new();
    for (k, v) in pairs {
        map.insert(k, v);
    }
    Val::Obj(Arc::new(map))
}
