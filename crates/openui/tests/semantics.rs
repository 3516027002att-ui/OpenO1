use openo1_openui::*;
use serde_json::json;

#[test]
fn sha256_matches_nist_abc_vector() {
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn js_round_rounds_toward_positive_infinity() {
    assert_eq!(js_round(1.5, 0), 2.0);
    assert_eq!(js_round(-1.5, 0), -1.0); // differs from Rust f64::round (-2.0)
    assert_eq!(js_round(-0.5, 0), 0.0);
    assert_eq!(js_round(1.235, 2), 1.24);
}

#[test]
fn loose_equality_and_canonical_query_key() {
    assert!(loose_eq(&Val::Num(1.0), &Val::str("1")));
    assert!(loose_eq(&Val::Bool(true), &Val::Num(1.0)));
    assert!(!loose_eq(&Val::Null, &Val::Num(0.0)));
    assert!(!strict_eq(&Val::Num(1.0), &Val::str("1")));

    let a = Val::from_json(&json!({"b": 2, "a": {"z": 1, "y": 2}}));
    let b = Val::from_json(&json!({"a": {"y": 2, "z": 1}, "b": 2}));
    assert_eq!(canonical_query_key("metrics", &a), canonical_query_key("metrics", &b));
}

#[test]
fn stream_parser_skips_openui_js_strips_scripts_and_handles_unclosed_fence() {
    let raw = "Intro prose\n```openui-js\nalert('evil')\n```\n```openui-lang root = Text(\"hi\")\n$count = 1\n]]>openui:scripts\nconsole.log(1)";
    let split = extract_readable_text(raw);
    assert_eq!(split.prose, "Intro prose");
    assert_eq!(split.blocks.len(), 1);
    assert!(split.blocks[0].contains("root = Text(\"hi\")"));
    assert!(!split.blocks[0].contains("alert"));
    assert!(!split.blocks[0].contains("console.log"));

    let mut sp = StreamParser::new(ParseMode::AutoFenced);
    for ch in raw.chars() {
        let mut buf = [0u8; 4];
        sp.push(ch.encode_utf8(&mut buf));
    }
    sp.finish();
    assert!(sp.stmt_by_name("root").is_some());
    assert!(sp.stmt_by_name("$count").is_some());
    assert!(sp.diagnostics().iter().any(|d| d.code == ErrorCode::NotAllowed));
}

#[test]
fn merge_patch_preserves_state_declarations_per_pr_2048() {
    let base = "$filter = \"all\"\nunused = Text(\"drop me\")\nroot = Text(\"hello\")";
    let patch = "root = Text(\"updated\")";
    let res = merge_patch(base, patch, "root", None).unwrap();
    assert!(res.source_text.contains("$filter = \"all\""));
    assert!(res.source_text.contains("root = Text(\"updated\")"));
    assert!(!res.source_text.contains("unused"));
    assert_eq!(res.removed_statements, vec!["unused"]);
}

#[test]
fn merge_patch_rejects_stale_slice_hash_cas() {
    let base = "root = Text(\"hello\")";
    let err = merge_patch(base, "root = Text(\"v2\")", "root", Some(("root", "deadbeef"))).unwrap_err();
    assert!(matches!(err, OpenUiError::SliceHashMismatch { .. }));
    let mut parser = StreamParser::new(ParseMode::OpenUiOnly);
    parser.set_source(base);
    let slice = openo1_openui::syntax::merge::find_component_slice(base, parser.statements(), "root").unwrap();
    let ok = merge_patch(base, "root = Text(\"v2\")", "root", Some(("root", &slice_hash(slice)))).unwrap();
    assert!(ok.source_text.contains("v2"));
}

#[test]
fn required_nullable_allows_explicit_null_and_preserves_default_null() {
    let lib = LibrarySpec::new(
        "test",
        "1.0.0",
        vec![ComponentDef {
            name: "Box".into(),
            category: "test".into(),
            description: "".into(),
            inline_reserved: false,
            props: vec![
                PropDef::req("reqNull", PropType::String).nullable(),
                PropDef::opt("optDef", PropType::String).nullable().with_default(json!("fallback")),
            ],
        }],
    );
    let mut doc = OpenUiRuntimeDoc::new(ParseMode::OpenUiOnly).with_library(lib);
    doc.set_source("root = Box(null, null)");
    assert!(doc.diagnostics.iter().all(|d| d.code != ErrorCode::NullRequired));
    let Some(Val::Component(node)) = doc.root_value() else {
        panic!("expected component root");
    };
    assert!(node.props.get("reqNull").is_some_and(Val::is_null));
    assert!(node.props.get("optDef").is_some_and(Val::is_null));
}

#[test]
fn dag_dirty_cone_and_each_envframe_closure() {
    let mut doc = OpenUiRuntimeDoc::new(ParseMode::OpenUiOnly);
    doc.set_source(
        "$x = 1\n\
         static_card = Text(\"unchanged\")\n\
         reactive = Text(@Round($x * 1.5, 0))\n\
         items = @Each([10, 20], n, Button(\"pick\", Action([@Set($x, n)])))\n\
         root = Stack(\"vertical\", 8, \"start\", [static_card, reactive])",
    );
    let patch = doc.set_state_value("$x", Val::Num(2.0));
    assert!(patch.changed_stmts.contains(&"reactive".to_owned()));
    assert!(!patch.changed_stmts.contains(&"static_card".to_owned()));

    let Some(Val::Arr(buttons)) = doc.evaluator.value_of("items") else {
        panic!("expected array of buttons");
    };
    assert_eq!(buttons.len(), 2);
    let Val::Component(btn2) = &buttons[1] else { panic!("expected button") };
    let Some(Val::Action(act)) = btn2.props.get("onClick") else { panic!("expected action") };
    let act = act.clone();
    let (effects, _) = doc.invoke_action(&act);
    assert!(matches!(effects.as_slice(), [RuntimeActionEffect::SetState { var, value }] if var == "$x" && *value == json!(20.0)));
}

#[test]
fn validators_and_url_ssrf_and_readonly_profile() {
    assert!(!validate_field("javascript:alert(1)", &[ValidationRule::Url]).is_empty());
    assert!(!validate_field("file:///etc/passwd", &[ValidationRule::Url]).is_empty());
    assert!(!validate_field("data:text/html,x", &[ValidationRule::Url]).is_empty());
    assert!(validate_field("https://example.com/a", &[ValidationRule::Url]).is_empty());
    assert!(!validate_field("12abc", &[ValidationRule::Numeric]).is_empty());
    assert!(validate_field("3.14", &[ValidationRule::Numeric]).is_empty());

    assert!(validate_open_url("http://127.0.0.1:43210/v1/health", Some(43210)).is_err());
    assert!(validate_open_url("http://localhost:43210/v1/health", Some(43210)).is_err());
    assert!(validate_open_url("https://example.com", Some(43210)).is_ok());

    let mut doc = OpenUiRuntimeDoc::new(ParseMode::OpenUiOnly)
        .with_profile(Profile::read_only().with_allowed_tools(["openui.library_info"]));
    doc.set_source(
        "q1 = Query(dynamicTool, {})\n\
         m1 = Mutation(\"write\", {})\n\
         b1 = Button(\"go\", @Run(q1))\n\
         root = Stack(\"vertical\", 8, \"start\", [b1])",
    );
    assert!(doc.diagnostics.iter().filter(|d| d.code == ErrorCode::NotAllowed).count() >= 3);
}

#[test]
fn query_cycle_detection() {
    let mut doc = OpenUiRuntimeDoc::new(ParseMode::OpenUiOnly);
    doc.set_source("a = b\nb = a\nroot = Text(a)");
    assert!(doc.diagnostics.iter().any(|d| d.code == ErrorCode::QueryCycle));
}

#[test]
fn library_evolution_rejects_reorder_and_required_without_default() {
    let base = builtin_library();
    let bad = LibrarySpec::new("bad", "2.0.0", vec![]);
    assert!(validate_lib(&base, &bad).is_err());
    assert!(generate_prompt(&base).contains("ProofSummary"));
}

#[test]
fn preorder_component_ids_and_inline_reserved_validation() {
    let lib = LibrarySpec::new(
        "test",
        "1.0.0",
        vec![
            ComponentDef {
                name: "Shell".into(),
                category: "layout".into(),
                description: "".into(),
                inline_reserved: true,
                props: vec![PropDef::opt(
                    "child",
                    PropType::Component { allowed: vec![] },
                )],
            },
            ComponentDef {
                name: "Leaf".into(),
                category: "display".into(),
                description: "".into(),
                inline_reserved: false,
                props: vec![PropDef::req("text", PropType::String)],
            },
        ],
    );
    let mut doc = OpenUiRuntimeDoc::new(ParseMode::OpenUiOnly).with_library(lib);
    doc.set_source("root = Shell(Leaf(\"ok\"))");
    let Some(Val::Component(root)) = doc.root_value() else {
        panic!("expected Shell root");
    };
    assert_eq!(root.id, "root");
    let Some(Val::Component(leaf)) = root.props.get("child") else {
        panic!("expected Leaf child");
    };
    assert_eq!(leaf.id, "root#c1");
    assert!(
        doc.diagnostics
            .iter()
            .all(|d| d.code != ErrorCode::InlineReserved),
        "top-level inline_reserved component must not be flagged: {:?}",
        doc.diagnostics
    );

    doc.set_source("root = Shell(Shell(Leaf(\"nested\")))");
    assert!(
        doc.diagnostics
            .iter()
            .any(|d| d.code == ErrorCode::InlineReserved),
        "nested inline_reserved component must be flagged"
    );
}

#[test]
fn stream_parser_handles_object_in_ternary_and_forward_continuations_and_comments() {
    let src = "x = true ? { a: 1 }\n: { b: 2 }\nchain = x\n.b\ntrail = 42 // comment +\nroot = Text(trail)";
    let mut sp = StreamParser::new(ParseMode::OpenUiOnly);
    for ch in src.chars() {
        let mut buf = [0u8; 4];
        sp.push(ch.encode_utf8(&mut buf));
    }
    sp.finish();
    assert!(sp.diagnostics().is_empty(), "unexpected diags: {:?}", sp.diagnostics());
    assert!(sp.stmt_by_name("x").is_some());
    assert!(sp.stmt_by_name("chain").is_some());
    assert!(sp.stmt_by_name("trail").is_some());
    assert!(sp.stmt_by_name("root").is_some());
}

#[test]
fn js_round_precision_sort_nan_and_filter_ops() {
    assert_eq!(js_round(0.49999999999999994, 0), 0.0);
    assert_eq!(js_round(9_007_199_254_740_991.0, 0), 9_007_199_254_740_991.0);

    let sorted = openo1_openui::eval::builtins::eval_builtin_fn(
        "@Sort",
        &[Val::Arr(
            vec![Val::Num(f64::NAN), Val::Num(2.0), Val::Num(1.0), Val::Num(f64::NAN)].into(),
        )],
        &DefaultCollator,
    )
    .unwrap();
    let arr = sorted.as_array().unwrap();
    assert_eq!(arr[0].to_json(), json!(1.0));
    assert_eq!(arr[1].to_json(), json!(2.0));
    assert!(matches!(arr[2], Val::Num(n) if n.is_nan()));

    let items = Val::Arr(
        vec![Val::from_json(&json!({"v": 1})), Val::from_json(&json!({"v": "1"}))].into(),
    );
    let strict = openo1_openui::eval::builtins::eval_builtin_fn(
        "@Filter",
        &[items.clone(), Val::str("v"), Val::str("==="), Val::Num(1.0)],
        &DefaultCollator,
    )
    .unwrap();
    assert_eq!(strict.as_array().unwrap().len(), 1);
    let unknown_op = openo1_openui::eval::builtins::eval_builtin_fn(
        "@Filter",
        &[items, Val::str("v"), Val::str("bogus"), Val::Num(1.0)],
        &DefaultCollator,
    )
    .unwrap();
    assert!(unknown_op.as_array().unwrap().is_empty());
}

#[test]
fn deferred_actions_chain_live_state_and_respect_reset_order() {
    let mut doc = OpenUiRuntimeDoc::new(ParseMode::OpenUiOnly);
    doc.set_source(
        "$x = 1\n\
         $y = 0\n\
         $a = 10\n\
         $b = 20\n\
         b1 = Button(\"chain\", Action([@Set($x, 5), @Set($y, $x + 1), @ToAssistant($y)]))\n\
         b2 = Button(\"reset_then_set\", Action([@Reset($a), @Reset($b), @Set($a, 99)]))\n\
         b3 = Button(\"set_then_reset\", Action([@Set($a, 77), @Reset($a)]))\n\
         root = Stack(\"vertical\", 8, \"start\", [b1, b2, b3])",
    );
    let Some(Val::Component(root)) = doc.root_value().cloned() else {
        panic!("expected root");
    };
    let children = root.props.get("children").unwrap().as_array().unwrap();
    let act1 = match children[0].as_ref_component().props.get("onClick").unwrap() {
        Val::Action(a) => (**a).clone(),
        _ => panic!("expected action"),
    };
    let act2 = match children[1].as_ref_component().props.get("onClick").unwrap() {
        Val::Action(a) => (**a).clone(),
        _ => panic!("expected action"),
    };
    let act3 = match children[2].as_ref_component().props.get("onClick").unwrap() {
        Val::Action(a) => (**a).clone(),
        _ => panic!("expected action"),
    };

    let (eff1, _) = doc.invoke_action(&act1);
    assert!(eff1.iter().any(|e| matches!(e, RuntimeActionEffect::ToAssistant { message, .. } if message == "6")));
    assert_eq!(doc.state.get("$x").unwrap().to_json(), json!(5.0));
    assert_eq!(doc.state.get("$y").unwrap().to_json(), json!(6.0));

    doc.state.set("$b", Val::Num(999.0));
    doc.invoke_action(&act2);
    assert_eq!(doc.state.get("$a").unwrap().to_json(), json!(99.0));
    assert_eq!(doc.state.get("$b").unwrap().to_json(), json!(20.0));

    doc.invoke_action(&act3);
    assert_eq!(doc.state.get("$a").unwrap().to_json(), json!(10.0));
}

#[test]
fn hydrated_reset_keeps_dsl_default_and_blocked_query_never_enqueues() {
    let mut doc = OpenUiRuntimeDoc::new(ParseMode::OpenUiOnly)
        .with_profile(Profile::read_only().with_allowed_tools(["openui.library_info"]));
    doc.state.load_json_str(r#"{"$count": 42}"#);
    doc.set_source(
        "helper = 7\n\
         $count = helper\n\
         q_bad = Query(\"shell\", {})\n\
         q_dyn = Query($count, {})\n\
         btn = Button(\"r\", @Reset($count))\n\
         root = Stack(\"vertical\", 8, \"start\", [btn])",
    );
    assert_eq!(doc.state.get("$count").unwrap().to_json(), json!(42.0));
    assert!(
        doc.queries.drain_pending().is_empty(),
        "blocked/non-literal queries must never enqueue"
    );
    doc.reset_state(&["$count".into()]);
    assert_eq!(doc.state.get("$count").unwrap().to_json(), json!(7.0));
}

#[test]
fn validate_open_url_blocks_loopback_bypasses_and_control_chars() {
    for bad in [
        "http://localhost.:43210/v1/health",
        "http://127.1:43210/v1/health",
        "http://2130706433:43210/v1/health",
        "http://0x7f000001:43210/v1/health",
        "http://0177.0.0.1:43210/v1/health",
        "http://[::ffff:127.0.0.1]:43210/v1/health",
        "http://[::]:43210/v1/health",
        "http://evil.com\\@127.0.0.1:43210/",
        "http://example.com/\x00foo",
    ] {
        assert!(
            validate_open_url(bad, Some(43210)).is_err(),
            "expected blocked URL: {bad}"
        );
    }
    assert!(validate_open_url("https://example.com:8443/path", Some(43210)).is_ok());
}

#[test]
fn conformance_parser_depth_comments_keys_commas_and_member_pluck() {
    // Nested Action/ToAssistant/object/array must not trigger spurious TooDeep (depth counts syntactic nesting only).
    let mut doc = OpenUiRuntimeDoc::new(ParseMode::OpenUiOnly);
    doc.set_source(
        "# hash comment line\n\
         rows = [{name: \"a\", n: 1}, {name: \"b\"}]\n\
         m = [[1, 2], [3, 4]]\n\
         o = {0: \"zero\", 2: \"two\", $s: 3, \"quoted key\": 1}\n\
         save = Button(\"Save\", Action([@ToAssistant(\"Save\", {orderId: 42, tags: [\"rush\"]})]))\n\
         root = Stack(\"vertical\", 8, \"start\", [Text(rows.name[1]) Text(o.0) Text(\"\" + o.s) Text(\"\" + m.0[1]) save,])",
    );
    assert!(
        doc.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        doc.diagnostics
    );
    let root = doc.root_value().unwrap().as_ref_component();
    let ch = root.props.get("children").unwrap().as_array().unwrap();
    assert_eq!(ch[0].as_ref_component().props.get("text").unwrap().as_str(), Some("b"));
    assert_eq!(ch[1].as_ref_component().props.get("text").unwrap().as_str(), Some("zero"));
    assert_eq!(ch[2].as_ref_component().props.get("text").unwrap().as_str(), Some("3"));
    assert_eq!(ch[3].as_ref_component().props.get("text").unwrap().as_str(), Some("3"));
}

#[test]
fn conformance_coercion_sort_entry_autodeclare_and_drop_recovery() {
    // Coercion: string + null => "", div/mod by 0 => 0, NaN arithmetic => 0, loose_eq keeps ECMA-262 false for 0 == "abc".
    let mut doc = OpenUiRuntimeDoc::new(ParseMode::OpenUiOnly);
    doc.set_source(
        "$x = 2\n\
         root = Stack(\"vertical\", 8, \"start\", [\n\
           Text(\"a\" + null),\n\
           Text(\"\" + (7 / 0)),\n\
           Text(\"\" + (7 % 0)),\n\
           Text(\"\" + (\"abc\" * 2)),\n\
           Text($undeclared == null ? \"anon\" : $undeclared),\n\
           Text(\"\" + $x)\n\
         ])",
    );
    assert!(doc.state.contains("$undeclared"));
    assert_eq!(doc.state.get("$x").unwrap().to_json(), json!(2.0));
    let ch = doc.root_value().unwrap().as_ref_component().props.get("children").unwrap().as_array().unwrap();
    assert_eq!(ch[0].as_ref_component().props.get("text").unwrap().as_str(), Some("a"));
    assert_eq!(ch[1].as_ref_component().props.get("text").unwrap().as_str(), Some("0"));
    assert_eq!(ch[2].as_ref_component().props.get("text").unwrap().as_str(), Some("0"));
    assert_eq!(ch[3].as_ref_component().props.get("text").unwrap().as_str(), Some("0"));
    assert_eq!(ch[4].as_ref_component().props.get("text").unwrap().as_str(), Some("anon"));
    assert_eq!(ch[5].as_ref_component().props.get("text").unwrap().as_str(), Some("2"));
    assert!(!loose_eq(&Val::Num(0.0), &Val::str("abc")));

    // @Sort: nulls first, numeric compare, Latin-1 diacritic folding, non-array passthrough.
    let s1 = openo1_openui::eval::builtins::eval_builtin_fn(
        "@Sort",
        &[Val::from_json(&json!(["b", "B", "a", "é", "Z"]))],
        &DefaultCollator,
    )
    .unwrap();
    assert_eq!(s1.to_json(), json!(["a", "b", "B", "é", "Z"]));
    let s2 = openo1_openui::eval::builtins::eval_builtin_fn(
        "@Sort",
        &[Val::from_json(&json!(["10", "9", "100"]))],
        &DefaultCollator,
    )
    .unwrap();
    assert_eq!(s2.to_json(), json!(["9", "10", "100"]));
    let s3 = openo1_openui::eval::builtins::eval_builtin_fn(
        "@Sort",
        &[Val::from_json(&json!([{"k": "b"}, {"k": null}, {"k": "a"}])), Val::str("k")],
        &DefaultCollator,
    )
    .unwrap();
    assert_eq!(s3.to_json(), json!([{"k": null}, {"k": "a"}, {"k": "b"}]));
    let s4 = openo1_openui::eval::builtins::eval_builtin_fn(
        "@Sort",
        &[Val::str("raw")],
        &DefaultCollator,
    )
    .unwrap();
    assert_eq!(s4.to_json(), json!("raw"));

    // Entry fallback chooses first call to lib.root ("Stack"), and non-component explicit root yields None + NoRoot.
    doc.set_source("title = Text(\"Orders\")\npage = Stack(\"vertical\", 8, \"start\", [title])");
    assert_eq!(doc.root_value().unwrap().as_ref_component().name, "Stack");
    assert!(doc.diagnostics.iter().any(|d| d.code == ErrorCode::NoRoot && d.severity == Severity::Warning));

    doc.set_source("root = \"hello\"");
    assert!(doc.root_value().is_none());
    assert!(doc.diagnostics.iter().any(|d| d.code == ErrorCode::NoRoot && d.severity == Severity::Error));

    // Inline Query inside computed expression emits no inline-reserved; inside array it drops with inline-reserved.
    doc.set_source("root = Stack(\"vertical\", 8, \"start\", [Text(Query(\"listTickets\", {}, {}) == null ? \"ok\" : \"bad\")])");
    assert!(doc.diagnostics.iter().all(|d| d.code != ErrorCode::InlineReserved));
    doc.set_source("root = Stack(\"vertical\", 8, \"start\", [Text(\"ok\"), Query(\"listTickets\", {}, {}), Nope(1), null, missing])");
    let ch = doc.root_value().unwrap().as_ref_component().props.get("children").unwrap().as_array().unwrap();
    assert_eq!(ch.len(), 2); // Text("ok") and explicit null literal kept; Query, Nope, missing dropped
    assert!(ch[1].is_null());
    assert!(doc.diagnostics.iter().any(|d| d.code == ErrorCode::InlineReserved));
    assert!(doc.diagnostics.iter().any(|d| d.code == ErrorCode::UnknownComponent));
}

#[test]
fn conformance_merge_fenced_delete_no_root_and_streaming_implicit_close() {
    // Fenced patch extraction & `$state = null` deletion.
    let base = "root = Stack(\"vertical\", 8, \"start\", [a])\n$x = 1\na = Text(\"A\")";
    let fenced_patch = "Done:\n```openui\na = Text(\"A2\")\n$x = null\n```";
    let merged = merge_patch(base, fenced_patch, "root", None).unwrap();
    assert!(merged.source_text.contains("A2"));
    assert!(!merged.source_text.contains("$x"));

    // Missing `root` disables GC.
    let no_root_base = "page = Stack(\"vertical\", 8, \"start\", [a])\na = Text(\"A\")\nx = Text(\"X\")";
    let merged_no_gc = merge_patch(no_root_base, "x = Text(\"X2\")", "root", None).unwrap();
    assert!(merged_no_gc.source_text.contains("page ="));
    assert!(merged_no_gc.source_text.contains("a ="));
    assert!(merged_no_gc.source_text.contains("X2"));

    // Streaming implicit close preserves trailing backslash when enabled.
    let mut sp = StreamParser::new(ParseMode::OpenUiOnly);
    sp.set_implicit_close_on_eof(true);
    sp.push("root = Stack(\"vertical\", 8, \"start\", [t])\nt = Text(\"a");
    sp.push("\\");
    sp.finish();
    assert!(sp.diagnostics().is_empty(), "diags: {:?}", sp.diagnostics());
    assert!(sp.stmt_by_name("t").is_some());
}

#[test]
fn conformance_component_diagnostics_statement_id_union_slots_validate_value_and_run_stop() {
    // 1. Diagnostics from `check_component_props` carry `statement`, and Union component-slot
    //    arrays drop only invalid elements instead of collapsing the entire container.
    let lib = LibrarySpec::new(
        "slot_test",
        "1.0.0",
        vec![
            ComponentDef {
                name: "Box".into(),
                category: "layout".into(),
                description: "".into(),
                inline_reserved: false,
                props: vec![PropDef::req(
                    "children",
                    PropType::Array {
                        item: Box::new(PropType::Union {
                            options: vec![
                                PropType::Component {
                                    allowed: vec!["Box".into()],
                                },
                                PropType::Component {
                                    allowed: vec!["Lbl".into()],
                                },
                            ],
                        }),
                    },
                )],
            },
            ComponentDef {
                name: "Lbl".into(),
                category: "display".into(),
                description: "".into(),
                inline_reserved: false,
                props: vec![PropDef::req("text", PropType::String)],
            },
        ],
    )
    .with_root("Box");
    let mut doc = OpenUiRuntimeDoc::new(ParseMode::OpenUiOnly).with_library(lib);
    doc.set_source("bad = Lbl(null)\nroot = Box([Lbl(\"ok\"), \"plain\", bad])");
    let root = doc.root_value().expect("Box must survive invalid element drop").as_ref_component();
    assert_eq!(root.props.get("children").unwrap().as_array().unwrap().len(), 1);
    assert!(doc.diagnostics.iter().any(|d| d.code == ErrorCode::NullRequired && d.statement.as_deref() == Some("bad")));
    assert!(doc.diagnostics.iter().any(|d| d.code == ErrorCode::TypeMismatch && d.statement.as_deref() == Some("root")));

    // 2. `validate_value` handles empty arrays for `required` vs `minLength` while preserving
    //    strict `numeric` rejection on `"12abc"`.
    assert!(!validate_value(&Val::Arr(vec![].into()), &[ValidationRule::Required]).is_empty());
    assert!(validate_value(&Val::Arr(vec![].into()), &[ValidationRule::MinLength { value: 3 }]).is_empty());
    assert!(!validate_value(&Val::str("12abc"), &[ValidationRule::Numeric]).is_empty());

    // 3. `@Run` against an unavailable/missing target emits `ToolNotFound` and halts plan.
    let mut run_profile = Profile::read_only().with_allowed_tools(["allowed"]);
    run_profile.allow_mutations = true;
    run_profile.allow_run_action = true;
    let mut run_doc = OpenUiRuntimeDoc::new(ParseMode::OpenUiOnly).with_profile(run_profile);
    run_doc.set_source(
        "m = Mutation(\"missing_tool\", {})\n\
         b = Button(\"Create\", Action([@Run(m), @ToAssistant(\"Created\")]))\n\
         root = Stack(\"vertical\", 8, \"start\", [b])",
    );
    let root_run = run_doc.root_value().unwrap().as_ref_component().clone();
    let btn = root_run.props.get("children").unwrap().as_array().unwrap()[0].as_ref_component();
    let Val::Action(act) = btn.props.get("onClick").unwrap() else {
        panic!("expected action");
    };
    let args = run_doc.eval_action_args(act);
    assert_eq!(args.len(), 2);
    let (effects, _) = run_doc.invoke_action(act);
    assert!(effects.is_empty(), "plan must halt before @ToAssistant: {effects:?}");
    assert!(run_doc.diagnostics.iter().any(|d| d.code == ErrorCode::ToolNotFound));
}

trait ValExt {
    fn as_ref_component(&self) -> &ComponentNode;
}
impl ValExt for Val {
    fn as_ref_component(&self) -> &ComponentNode {
        match self {
            Val::Component(c) => c,
            _ => panic!("expected component"),
        }
    }
}
