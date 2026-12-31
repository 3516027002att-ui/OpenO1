use std::fs;
use std::path::Path;
use std::process::Command;

fn run_with_workflow(path: &Path) -> (bool, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_openo1"))
        .env_remove("OPENAI_API_KEY")
        .arg("--workflow")
        .arg(path)
        .args(["--prompt", "test"])
        .output()
        .expect("run openo1");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn invalid_workflows_fail_with_path_before_credentials_are_required() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.json");
    let malformed = dir.path().join("malformed.json");
    let incomplete = dir.path().join("incomplete.json");
    let non_utf8 = dir.path().join("non-utf8.json");
    fs::write(&malformed, "{ not valid JSON").unwrap();
    fs::write(&incomplete, "{}").unwrap();
    fs::write(&non_utf8, [0xff]).unwrap();

    for (path, expected) in [
        (&missing, "failed to read workflow file"),
        (&malformed, "invalid workflow definition"),
        (&incomplete, "invalid workflow definition"),
        (&non_utf8, "failed to read workflow file"),
    ] {
        let (success, stderr) = run_with_workflow(path);
        assert!(!success, "unexpected success for {}", path.display());
        assert!(stderr.contains(expected), "{stderr}");
        assert!(stderr.contains(&path.display().to_string()), "{stderr}");
        assert!(!stderr.contains("OPENAI_API_KEY"), "{stderr}");
    }
}

#[test]
fn swarm_rejects_conflicting_routes_before_loading_workflows_or_credentials() {
    for (args, expected) in [
        (&["--prompt", "/boost inspect"][..], "/boost"),
        (&["--prompt", " /plan inspect"], "/plan"),
        (&["--boost-route", "solo", "inspect"], "--boost-route"),
        (&["--workflow", "missing.json", "inspect"], "--workflow"),
        (&["--prompt", "/planning notes"], "OPENAI_API_KEY"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_openo1"))
            .env_remove("OPENAI_API_KEY")
            .args(["--profile", "swarm"])
            .args(args)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(stderr.contains(expected), "{stderr}");
        assert!(!stderr.contains("failed to read workflow file"), "{stderr}");
    }
}

#[test]
fn no_workflow_still_requires_provider_credentials() {
    let output = Command::new(env!("CARGO_BIN_EXE_openo1"))
        .env_remove("OPENAI_API_KEY")
        .args(["--prompt", "test"])
        .output()
        .expect("run openo1");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("OPENAI_API_KEY"));
}

/// Exercise the binary, session bridge, provider adapter and the checked-in
/// package without an external service or real provider credentials.
#[tokio::test]
async fn cli_executes_example_on_a_trivial_prompt_and_checks_real_citations() {
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::time::{Duration, timeout};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let package = dir.path().join("source-review.json");
    fs::write(
        &package,
        include_str!("../../../examples/workflows/source-review.json"),
    )
    .unwrap();
    fs::write(dir.path().join("fact.txt"), "local evidence\n").unwrap();
    let server = tokio::spawn(async move {
        let mut requests = vec![];
        for step in 0..5 {
            let (socket, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(socket);
            let mut size = 0;
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    size = n.trim().parse().unwrap();
                }
            }
            let mut buf = vec![0; size];
            reader.read_exact(&mut buf).await.unwrap();
            let req: serde_json::Value = serde_json::from_slice(&buf).unwrap();
            requests.push(req);
            let call = |name: &str, args: serde_json::Value| {
                json!({"tool_calls":[{
                    "id":format!("call_{step}"),"type":"function","function":{"name":name,"arguments":args.to_string()}
                }]})
            };
            let message = match step {
                0 => call(
                    "submit_problem_map",
                    json!({"objectives":["inspect"],"unknowns":[],
                    "hypotheses":[],"evidence_needs":["file"],"verification_needs":["citation"],
                    "single_branch_justification":"one file"}),
                ),
                1 => call(
                    "submit_worker_report",
                    json!({"summary":"first-pass","remaining_gaps":["find fact"]}),
                ),
                2 => call(
                    "submit_worker_report",
                    json!({"summary":"nested-result","remaining_gaps":[]}),
                ),
                3 => call(
                    "submit_worker_report",
                    json!({"summary":"review-result","remaining_gaps":[],
                    "evidence":[{"evidence_id":"line-1","kind":{"kind":"file_line_citation",
                        "path":"fact.txt","start_line":1,"end_line":1,"excerpt_sha256":""},"summary":"local evidence"}]}),
                ),
                _ => json!({"content":"answer-after-independent-check"}),
            };
            let body = json!({"choices":[{"message":message}]}).to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            reader
                .into_inner()
                .write_all(response.as_bytes())
                .await
                .unwrap();
        }
        requests
    });
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_openo1"));
    cmd.kill_on_drop(true)
        .env("OPENAI_API_KEY", "local-fixture")
        .arg("--workflow")
        .arg(package)
        .arg("--cwd")
        .arg(dir.path())
        .args([
            "--prompt",
            "inspect",
            "--sandbox",
            "read-only",
            "--wire-api",
            "chat",
            "--base-url",
            &base_url,
        ]);
    let result = timeout(Duration::from_secs(30), cmd.output())
        .await
        .unwrap()
        .unwrap();
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(result.status.success(), "{stderr}");
    assert!(String::from_utf8_lossy(&result.stdout).contains("answer-after-independent-check"));
    assert!(
        stderr.contains("[gate:termination_gate] passed=true"),
        "{stderr}"
    );
    let requests = timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
    assert!(
        requests[1]["messages"]
            .to_string()
            .contains("SourceReviewer")
    );
    assert!(requests[2]["messages"].to_string().contains("first-pass"));
    assert!(
        requests[3]["messages"]
            .to_string()
            .contains("nested-result")
    );
    assert!(
        requests[4]["messages"]
            .to_string()
            .contains("review-result")
    );
    assert!(
        !requests[4]["messages"]
            .to_string()
            .contains("nested-result")
    );
}
