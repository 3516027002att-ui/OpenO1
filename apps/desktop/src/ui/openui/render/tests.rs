use super::*;
use openo1_openui::{OpenUiRuntimeDoc, ParseMode};
use std::sync::Arc;

fn evaluated(source: &str) -> Arc<ComponentNode> {
    let mut doc = OpenUiRuntimeDoc::new(ParseMode::OpenUiOnly);
    doc.set_source(source);
    assert!(doc.diagnostics.is_empty(), "{:?}", doc.diagnostics);
    let Some(Val::Component(node)) = doc.root_value() else {
        panic!("missing root");
    };
    node.clone()
}

#[test]
fn schema_series_are_row_fields_and_missing_samples_are_not_zero() {
    let rows = r#"[{"label":"甲","a":-4,"b":0},{"label":"乙","a":null,"b":1.5},{"label":"丙","a":"","b":null}]"#;
    for chart in ["BarChart", "LineChart", "AreaChart"] {
        let mode = if chart == "BarChart" {
            r#""stacked","#
        } else {
            ""
        };
        let node = evaluated(&format!(
            r#"root = {chart}("变化", {rows}, {mode} ["b","a"])"#
        ));
        let (labels, series) = extract_chart_series(&node).unwrap();
        assert_eq!(labels, ["甲", "乙", "丙"]);
        assert_eq!(series[0].0, "b");
        assert_eq!(series[0].1[..2], [0.0, 1.5]);
        assert!(series[0].1[2].is_nan());
        assert_eq!(series[1].0, "a");
        assert_eq!(series[1].1[0], -4.0);
        assert!(series[1].1[1..].iter().all(|v| v.is_nan()));
    }
}
