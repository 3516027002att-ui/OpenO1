//! Deterministic readable-signatures prompt generator aligned with `spec/prompt.md` 1.0.

use std::fmt::Write;

use crate::eval::builtins::{BUILTIN_ACTIONS, BUILTIN_FUNCTIONS};
use crate::eval::validators::FORM_VALIDATORS;
use crate::library::LibrarySpec;

/// Generates the concise, deterministic OpenUI Lang system/tool schema prompt
/// for `lib`. Designed for lazy delivery via `ui_load_schema` so default chat
/// turns keep a clean zero-system prefix cache.
pub fn generate_prompt(lib: &LibrarySpec) -> String {
    let mut out = String::with_capacity(2048);
    let _ = writeln!(out, "# OpenUI Lang Schema (`{}@{}`)", lib.id, lib.version);
    let _ = writeln!(
        out,
        "Emit declarative UI inside ```openui-lang fences. Always define `root = ...` as the entry component. Never emit JavaScript or `openui-js` blocks."
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "### Components");

    for comp in &lib.components {
        let mut sig = String::new();
        for (i, prop) in comp.props.iter().enumerate() {
            if i > 0 {
                sig.push_str(", ");
            }
            sig.push_str(&prop.name);
            if !prop.required {
                sig.push('?');
            }
            sig.push_str(": ");
            sig.push_str(&prop.ty.signature());
            if prop.nullable {
                sig.push_str(" | null");
            }
        }
        let cat = if comp.category.is_empty() {
            ""
        } else {
            comp.category.as_str()
        };
        if cat.is_empty() {
            let _ = writeln!(out, "- {}({}) — {}", comp.name, sig, comp.description);
        } else {
            let _ = writeln!(
                out,
                "- {}({}) [{}] — {}",
                comp.name, sig, cat, comp.description
            );
        }
    }

    let _ = writeln!(out);
    let _ = writeln!(out, "### Built-in Functions");
    let _ = writeln!(out, "{}", BUILTIN_FUNCTIONS.join(", "));
    let _ = writeln!(out);
    let _ = writeln!(out, "### Actions");
    let _ = writeln!(out, "{}", BUILTIN_ACTIONS.join(", "));
    let _ = writeln!(out);
    let _ = writeln!(out, "### Form Validators");
    let _ = writeln!(out, "{}", FORM_VALIDATORS.join(", "));
    let _ = writeln!(out);
    let _ = writeln!(out, "### Safety Rules");
    let _ = writeln!(
        out,
        "- Read-only mode: `Mutation(...)` and `@Run(...)` are disabled by host policy.\n\
         - `Query(\"tool_name\", {{ ... }})` requires a string literal tool name and only invokes allowlisted read-only UI tools.\n\
         - `@OpenUrl` and `url` validators allow only `http:` or `https:` URLs.\n\
         - Declare reactive state as `$var = initialValue`; mutate via `@Set($var, next)` / `@Reset($var)`.\n\
         - Send user follow-ups via `@ToAssistant(\"message\", context?)`."
    );
    out
}
