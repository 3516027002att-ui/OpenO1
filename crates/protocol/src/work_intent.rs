use serde::{Deserialize, Serialize};

/// A command selected from the current user input by the host. Historical
/// messages, tool results and injected text must never select an intent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkIntent {
    Plan,
    Goal,
}

impl WorkIntent {
    /// Recognize an exact leading command token without allocating or changing
    /// the body. The caller decides how to handle a missing task description.
    pub fn parse(input: &str) -> Option<(Self, &str)> {
        // Preserve the submitted text, but recognize the same command on
        // paste, editing an existing message, branching and resuming a Work.
        let input = input.trim_start();
        if !input.starts_with('/') {
            return None;
        }
        let (command, body) = input.split_once(char::is_whitespace).unwrap_or((input, ""));
        let intent = match command {
            "/plan" => Self::Plan,
            "/goal" => Self::Goal,
            _ => return None,
        };
        Some((intent, body.trim_start()))
    }
}

#[cfg(test)]
mod tests {
    use super::WorkIntent::{self, Goal, Plan};

    #[test]
    fn only_exact_leading_commands_select_an_intent() {
        assert_eq!(WorkIntent::parse("/plan"), Some((Plan, "")));
        assert_eq!(WorkIntent::parse("/goal\t  "), Some((Goal, "")));
        assert_eq!(
            WorkIntent::parse("/plan\r\n整理\n文档"),
            Some((Plan, "整理\n文档"))
        );
        assert_eq!(WorkIntent::parse("/goal　修复 "), Some((Goal, "修复 ")));
        assert_eq!(
            WorkIntent::parse(" \n　/plan　说明 "),
            Some((Plan, "说明 "))
        );
        assert_eq!(WorkIntent::parse(" /plan"), Some((Plan, "")));
        for text in [
            "",
            "说明 /goal 规则",
            "/planning",
            "/goals",
            "/goal/abc",
            "/plan，",
        ] {
            assert_eq!(WorkIntent::parse(text), None, "{text:?}");
        }
    }
}
