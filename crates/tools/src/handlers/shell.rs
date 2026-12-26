use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use async_trait::async_trait;
use openo1_apply_patch::is_within_allowed_roots;
use openo1_protocol::ApprovalPolicy;
use openo1_protocol::CapabilityKind;
use openo1_protocol::PermissionTier;
use openo1_protocol::SandboxPolicy;
use serde::Deserialize;
use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::context::ToolContext;
use crate::context::ToolError;
use crate::context::ToolInvocation;
use crate::locks::ConcurrencyDomain;
use crate::locks::MutationDomain;
use crate::locks::resolve_effective_workdir;
use crate::orchestrator::ApprovalRequirement;
use crate::registry::ToolHandler;
use crate::spec::FunctionToolSpec;
use crate::spec::ToolPayload;
use crate::spec::ToolResult;
use crate::spec::ToolSpec;
use crate::verification_policy::WorkspaceCleanlinessSnapshot;

const MIN_TIMEOUT_MS: u64 = 100;
const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const MAX_TIMEOUT_MS: u64 = 120_000;
const DEFAULT_SHELL: &str = if cfg!(windows) {
    "powershell.exe"
} else {
    "/bin/sh"
};

fn shell_description() -> String {
    format!(
        "Runs a host command and returns its exit code, wall time and output. \
         The default shell is {DEFAULT_SHELL}. Use its native syntax. \
         Command chains and pipelines may require approval."
    )
}

fn normalize_timeout_ms(timeout: Option<u64>) -> u64 {
    timeout
        .unwrap_or(DEFAULT_TIMEOUT_MS)
        .clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS)
}

// The parser accepts all unsigned values. The effective timeout range is
// applied after choosing timeout_ms over its exec_command fallback.
fn timeout_schema(usage: &str) -> serde_json::Value {
    json!({
        "type": "integer",
        "minimum": 0,
        "description": format!(
            "{usage} Defaults to {DEFAULT_TIMEOUT_MS} ms when no timeout is supplied. \
             Values are clamped to {MIN_TIMEOUT_MS}–{MAX_TIMEOUT_MS} ms."
        )
    })
}

fn output_tokens_schema() -> serde_json::Value {
    json!({
        "type": "integer",
        "minimum": 0,
        "description": "Requested output token budget. Defaults to and is capped by session policy."
    })
}

pub struct ExecCommandHandler;
pub struct ShellCommandHandler;

#[derive(Deserialize)]
struct ExecCommandArgs {
    cmd: String,
    #[serde(default)]
    workdir: Option<String>,
    #[serde(default)]
    yield_time_ms: Option<u64>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    max_output_tokens: Option<usize>,
    #[serde(default)]
    shell: Option<String>,
    #[serde(default)]
    login: Option<bool>,
}

#[derive(Deserialize)]
struct ShellCommandArgs {
    command: String,
    #[serde(default)]
    workdir: Option<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    max_output_tokens: Option<usize>,
}

struct NormalizedShellArgs {
    command: String,
    workdir: Option<String>,
    timeout_ms: u64,
    max_output_tokens: Option<usize>,
    shell: Option<String>,
    login: Option<bool>,
}

impl NormalizedShellArgs {
    fn workdir(&self, ctx: &ToolContext) -> std::path::PathBuf {
        self.workdir
            .as_deref()
            .map_or_else(|| ctx.cwd.clone(), |raw| ctx.resolve_path(raw))
    }
}

fn parse_exec_args(payload: &ToolPayload) -> Result<NormalizedShellArgs, ToolError> {
    let ToolPayload::Function { arguments } = payload else {
        return Err(ToolError::RespondToModel(
            "exec_command expects JSON function arguments".to_string(),
        ));
    };
    let args: ExecCommandArgs = serde_json::from_str(arguments).map_err(|err| {
        ToolError::RespondToModel(format!("failed to parse exec_command arguments: {err}"))
    })?;
    if args.cmd.trim().is_empty() {
        return Err(ToolError::RespondToModel(
            "exec_command `cmd` must not be empty".to_string(),
        ));
    }
    Ok(NormalizedShellArgs {
        command: args.cmd,
        workdir: args.workdir,
        timeout_ms: normalize_timeout_ms(args.timeout_ms.or(args.yield_time_ms)),
        max_output_tokens: args.max_output_tokens,
        shell: args.shell,
        login: args.login,
    })
}

fn parse_shell_args(payload: &ToolPayload) -> Result<NormalizedShellArgs, ToolError> {
    let ToolPayload::Function { arguments } = payload else {
        return Err(ToolError::RespondToModel(
            "shell_command expects JSON function arguments".to_string(),
        ));
    };
    let args: ShellCommandArgs = serde_json::from_str(arguments).map_err(|err| {
        ToolError::RespondToModel(format!("failed to parse shell_command arguments: {err}"))
    })?;
    if args.command.trim().is_empty() {
        return Err(ToolError::RespondToModel(
            "shell_command `command` must not be empty".to_string(),
        ));
    }
    Ok(NormalizedShellArgs {
        command: args.command,
        workdir: args.workdir,
        timeout_ms: normalize_timeout_ms(args.timeout_ms),
        max_output_tokens: args.max_output_tokens,
        shell: None,
        login: None,
    })
}

/// Conservative classifier for pure read-only commands without shell chaining or redirection.
pub fn is_known_safe_read_only_command(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }

    // Reject redirection, command chaining, pipes, subshells, script blocks, and multiline scripts.
    let forbidden_chars = [
        '>', '<', ';', '|', '&', '`', '(', ')', '{', '}', '\n', '\r', '\0',
    ];
    if trimmed.chars().any(|c| forbidden_chars.contains(&c)) {
        return false;
    }
    if trimmed.contains("$(") || trimmed.contains("${") {
        return false;
    }

    let tokens = split_simple_words(trimmed);
    let Some(first) = tokens.first() else {
        return false;
    };
    let cmd = first
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(first)
        .trim_end_matches(".exe")
        .to_ascii_lowercase();

    match cmd.as_str() {
        "ls" | "dir" | "pwd" | "cat" | "head" | "tail" | "wc" | "rg" | "grep" | "findstr"
        | "echo" | "which" | "where" | "whoami" | "hostname" | "date" | "type"
        | "get-childitem" | "get-content" | "select-string" | "get-location" | "test-path" => {
            // Disallow PowerShell/tool flags known to write files or execute arbitrary expressions.
            !tokens[1..].iter().any(|arg| {
                let lower = arg.to_ascii_lowercase();
                lower == "--output" || lower.starts_with("--output=") || lower == "-o"
            })
        }
        "git" => {
            let Some(sub) = tokens.get(1).map(|s| s.to_ascii_lowercase()) else {
                return true;
            };
            if matches!(
                sub.as_str(),
                "status" | "log" | "diff" | "show" | "rev-parse" | "ls-files"
            ) {
                !tokens[2..].iter().any(|arg| {
                    let lower = arg.to_ascii_lowercase();
                    lower == "--output"
                        || lower.starts_with("--output=")
                        || lower == "--ext-diff"
                        || lower.starts_with("--exec")
                })
            } else if sub == "branch" {
                tokens[2..].iter().all(|a| {
                    let l = a.to_ascii_lowercase();
                    matches!(
                        l.as_str(),
                        "-a" | "--all"
                            | "-r"
                            | "--remotes"
                            | "-v"
                            | "-vv"
                            | "--list"
                            | "--show-current"
                    )
                })
            } else {
                false
            }
        }
        _ => false,
    }
}

fn split_simple_words(input: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in input.chars() {
        match (quote, ch) {
            (Some(q), c) if c == q => {
                quote = None;
            }
            (Some(_), c) => current.push(c),
            (None, '\'' | '"') => {
                quote = Some(ch);
            }
            (None, c) if c.is_whitespace() => {
                if !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                }
            }
            (None, c) => current.push(c),
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

// Host-controlled verification has a separate command list, scratch
// environment and before/after workspace checks. Ordinary shells never
// acquire those permissions through user or session approval.
fn ordinary_shell_policy(ctx: &ToolContext) -> &SandboxPolicy {
    if ctx.capability_policy.permission_tier == PermissionTier::ReadOnly {
        &SandboxPolicy::ReadOnly
    } else {
        &ctx.sandbox_policy
    }
}

fn check_read_only_shell(
    args: &NormalizedShellArgs,
    ctx: &ToolContext,
    workdir: &Path,
) -> Result<(), String> {
    if args.shell.as_deref().is_some_and(|s| !s.trim().is_empty()) {
        return Err("custom shell override is forbidden under read-only policy".into());
    }
    if args.login == Some(true) {
        return Err("login shell startup is forbidden under read-only policy".into());
    }
    if !is_known_safe_read_only_command(&args.command) {
        return Err("Command is not on the read-only shell allowlist".into());
    }
    if !is_within_allowed_roots(workdir, std::slice::from_ref(&ctx.workspace_root)) {
        return Err(format!(
            "read-only shell workdir '{}' is outside allowed workspace",
            workdir.display()
        ));
    }
    Ok(())
}

fn shell_authorized(ctx: &ToolContext) -> bool {
    ctx.capability_policy.allow_shell
        && (!ctx.work_project
            || ctx.verification_shell_policy.is_some()
            || (ctx.capability_policy.permission_tier == PermissionTier::FullAccess
                && matches!(ctx.sandbox_policy, SandboxPolicy::DangerFullAccess)))
}

fn evaluate_shell_approval(
    args: &NormalizedShellArgs,
    ctx: &ToolContext,
) -> Result<ApprovalRequirement, ToolError> {
    if !shell_authorized(ctx) {
        return Ok(ApprovalRequirement::Forbidden {
            reason: "当前任务未授权执行主机命令。Work 项目需开启全局修改并允许终端。".into(),
        });
    }
    if let Some(policy) = &ctx.verification_shell_policy {
        if args.shell.as_deref().is_some_and(|s| !s.trim().is_empty()) {
            return Ok(ApprovalRequirement::Forbidden {
                reason: "custom shell override is forbidden under VerificationShellPolicy"
                    .to_string(),
            });
        }
        if args.login == Some(true) {
            return Ok(ApprovalRequirement::Forbidden {
                reason: "login shell startup is forbidden under VerificationShellPolicy"
                    .to_string(),
            });
        }
        if let Err(reason) = policy.is_allowed_verification_command(&args.command) {
            return Ok(ApprovalRequirement::Forbidden { reason });
        }
        if let Some(raw_dir) = &args.workdir {
            let resolved = ctx.resolve_path(raw_dir);
            if !ctx.is_read_allowed(&resolved) {
                return Ok(ApprovalRequirement::Forbidden {
                    reason: format!(
                        "verification shell workdir '{}' is outside allowed workspace",
                        resolved.display()
                    ),
                });
            }
        }
        return if ctx.approval_policy == ApprovalPolicy::UnlessTrusted {
            Ok(ApprovalRequirement::NeedsApproval {
                key: format!("verify_shell:{}", args.command),
                reason: "Untrusted approval policy requires confirmation".to_string(),
                summary: args.command.clone(),
            })
        } else {
            Ok(ApprovalRequirement::Skip)
        };
    }

    match ordinary_shell_policy(ctx) {
        SandboxPolicy::ReadOnly => {
            if let Err(reason) = check_read_only_shell(args, ctx, &args.workdir(ctx)) {
                return Ok(ApprovalRequirement::Forbidden { reason });
            }
            if ctx.approval_policy == ApprovalPolicy::UnlessTrusted {
                Ok(ApprovalRequirement::NeedsApproval {
                    key: format!("shell:{}", args.command),
                    reason: "Approval policy requires confirmation".to_string(),
                    summary: args.command.clone(),
                })
            } else {
                Ok(ApprovalRequirement::Skip)
            }
        }
        SandboxPolicy::WorkspaceWrite { .. } => {
            if let Some(raw_dir) = &args.workdir {
                let resolved = ctx.resolve_path(raw_dir);
                if !ctx.is_read_allowed(&resolved) {
                    return Ok(ApprovalRequirement::NeedsApproval {
                        key: format!("shell:workdir:{}", resolved.display()),
                        reason: format!(
                            "Working directory '{}' is outside workspace",
                            resolved.display()
                        ),
                        summary: format!("shell in {} -> {}", resolved.display(), args.command),
                    });
                }
            }
            if is_known_safe_read_only_command(&args.command) {
                if ctx.approval_policy == ApprovalPolicy::UnlessTrusted {
                    Ok(ApprovalRequirement::NeedsApproval {
                        key: format!("shell:{}", args.command),
                        reason: "Untrusted approval policy requires confirmation".to_string(),
                        summary: args.command.clone(),
                    })
                } else {
                    Ok(ApprovalRequirement::Skip)
                }
            } else {
                match ctx.approval_policy {
                    ApprovalPolicy::Never | ApprovalPolicy::OnFailure => {
                        Ok(ApprovalRequirement::Skip)
                    }
                    ApprovalPolicy::OnRequest | ApprovalPolicy::UnlessTrusted => {
                        Ok(ApprovalRequirement::NeedsApproval {
                            key: format!("shell:{}", args.command),
                            reason: "Shell command may modify workspace state".to_string(),
                            summary: args.command.clone(),
                        })
                    }
                }
            }
        }
        SandboxPolicy::DangerFullAccess => match ctx.approval_policy {
            ApprovalPolicy::Never | ApprovalPolicy::OnFailure => Ok(ApprovalRequirement::Skip),
            ApprovalPolicy::OnRequest => {
                if is_known_safe_read_only_command(&args.command) {
                    Ok(ApprovalRequirement::Skip)
                } else {
                    Ok(ApprovalRequirement::NeedsApproval {
                        key: format!("shell:{}", args.command),
                        reason: "Full-access shell execution requires approval".to_string(),
                        summary: args.command.clone(),
                    })
                }
            }
            ApprovalPolicy::UnlessTrusted => Ok(ApprovalRequirement::NeedsApproval {
                key: format!("shell:{}", args.command),
                reason: "Untrusted approval policy requires confirmation".to_string(),
                summary: args.command.clone(),
            }),
        },
    }
}

fn build_shell_command(args: &NormalizedShellArgs, workdir: &Path) -> Command {
    let shell_bin = args
        .shell
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let login = args.login.unwrap_or(false);

    let mut cmd = if let Some(bin) = shell_bin {
        let lower = bin
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(bin)
            .to_ascii_lowercase();
        let mut c = Command::new(bin);
        if lower == "cmd" || lower == "cmd.exe" {
            c.args(["/C", &args.command]);
        } else if lower.contains("powershell") || lower == "pwsh" || lower == "pwsh.exe" {
            if !login {
                c.arg("-NoProfile");
            }
            c.args(["-NonInteractive", "-Command", &args.command]);
        } else if login {
            c.args(["-lc", &args.command]);
        } else {
            c.args(["-c", &args.command]);
        }
        c
    } else if cfg!(windows) {
        let mut c = Command::new(DEFAULT_SHELL);
        if !login {
            c.arg("-NoProfile");
        }
        c.args(["-NonInteractive", "-Command", &args.command]);
        c
    } else {
        let mut c = Command::new(DEFAULT_SHELL);
        c.args(["-c", &args.command]);
        c
    };

    cmd.current_dir(workdir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }
    cmd
}

struct ProcessTreeGuard {
    pid: Option<u32>,
}

impl ProcessTreeGuard {
    fn new(pid: Option<u32>) -> Self {
        Self { pid }
    }

    fn disarm(&mut self) {
        self.pid = None;
    }
}

impl Drop for ProcessTreeGuard {
    fn drop(&mut self) {
        let Some(pid) = self.pid.take() else {
            return;
        };
        #[cfg(windows)]
        {
            let _ = std::process::Command::new("taskkill")
                .args(["/F", "/T", "/PID", &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        #[cfg(unix)]
        {
            // SAFETY: `kill` with negative pid signals the child's own process group.
            unsafe {
                let _ = libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
            }
        }
    }
}

async fn kill_process_tree(child: &mut tokio::process::Child) {
    #[cfg(windows)]
    if let Some(pid) = child.id() {
        let _ = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        // Send SIGKILL to the entire process group created via process_group(0).
        // SAFETY: `kill` with negative pid signals the child's own process group.
        unsafe {
            let _ = libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }
    let _ = child.kill().await;
}

async fn execute_shell(
    args: NormalizedShellArgs,
    ctx: &ToolContext,
) -> Result<ToolResult, ToolError> {
    if !shell_authorized(ctx) {
        return Err(ToolError::RespondToModel("当前任务未授权执行主机命令。".into()));
    }
    let workdir = args.workdir(ctx);
    // Approval and resource acquisition can both wait. Check the resolved
    // directory again before using it, including when cwd was implicit.
    if ctx.verification_shell_policy.is_none()
        && matches!(ordinary_shell_policy(ctx), SandboxPolicy::ReadOnly)
    {
        check_read_only_shell(&args, ctx, &workdir)
            .map_err(|reason| ToolError::RespondToModel(format!("Rejected: {reason}")))?;
    }
    if !workdir.is_dir() {
        return Err(ToolError::RespondToModel(format!(
            "working directory does not exist or is not a directory: {}",
            workdir.display()
        )));
    }

    let before_snapshot = if ctx.verification_shell_policy.is_some() {
        let root = ctx.workspace_root.clone();
        let snap =
            tokio::task::spawn_blocking(move || WorkspaceCleanlinessSnapshot::capture(&root))
                .await
                .map_err(|err| ToolError::Fatal(format!("snapshot task panicked: {err}")))?
                .map_err(|err| {
                    ToolError::RespondToModel(format!(
                        "failed to capture pre-verification workspace snapshot: {err}"
                    ))
                })?;
        Some(snap)
    } else {
        None
    };

    let started = Instant::now();
    let mut command = build_shell_command(&args, &workdir);
    if let Some(policy) = &ctx.verification_shell_policy {
        for (k, v) in policy.env_overrides() {
            command.env(k, v);
        }
    }
    // Verification snapshots above may take time. Never launch an old
    // command on the strength of a later permission change.
    ctx.check_permission()?;
    let mut child = command.spawn().map_err(|err| {
        ToolError::RespondToModel(format!("failed to spawn shell command: {err}"))
    })?;
    let mut tree_guard = ProcessTreeGuard::new(child.id());

    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| ToolError::Fatal("missing stdout pipe".to_string()))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| ToolError::Fatal("missing stderr pipe".to_string()))?;

    let stdout_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf).await;
        buf
    });
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf).await;
        buf
    });

    let timeout_dur = Duration::from_millis(args.timeout_ms);
    let cancel = ctx.cancel_token.clone();

    let mut timed_out = false;
    let mut revoked = false;
    let status = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            kill_process_tree(&mut child).await;
            let _ = child.wait().await;
            tree_guard.disarm();
            let _ = stdout_task.await;
            let _ = stderr_task.await;
            return Err(ToolError::Aborted("shell command interrupted".to_string()));
        }
        () = ctx.permission_changed() => {
            revoked = true;
            kill_process_tree(&mut child).await;
            let s = child.wait().await.ok();
            tree_guard.disarm();
            s
        }
        () = tokio::time::sleep(timeout_dur) => {
            timed_out = true;
            kill_process_tree(&mut child).await;
            let s = child.wait().await.ok();
            tree_guard.disarm();
            s
        }
        res = child.wait() => {
            tree_guard.disarm();
            Some(res.map_err(|err| ToolError::RespondToModel(format!("failed waiting for shell process: {err}")))?)
        }
    };

    let stdout_bytes = stdout_task.await.unwrap_or_default();
    let stderr_bytes = stderr_task.await.unwrap_or_default();
    let wall_secs = started.elapsed().as_secs_f64();

    let mut combined = String::new();
    let stdout_str = String::from_utf8_lossy(&stdout_bytes);
    let stderr_str = String::from_utf8_lossy(&stderr_bytes);
    combined.push_str(&stdout_str);
    if !stderr_str.is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&stderr_str);
    }
    if timed_out {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&format!(
            "[Command timed out after {} ms and was terminated]",
            args.timeout_ms
        ));
    }
    if revoked {
        combined.push_str("\n[Work permissions changed. The running command was interrupted. Check any partial effects before continuing.]");
    }

    let mut verified_fingerprint = None;
    let (workspace_remained_clean, workspace_dirty_paths) = if let Some(before) = before_snapshot {
        let root = ctx.workspace_root.clone();
        let after =
            tokio::task::spawn_blocking(move || WorkspaceCleanlinessSnapshot::capture(&root))
                .await
                .map_err(|err| ToolError::Fatal(format!("snapshot task panicked: {err}")))?
                .map_err(|err| {
                    ToolError::RespondToModel(format!(
                        "failed to capture post-verification workspace snapshot: {err}"
                    ))
                })?;
        let diff = before.diff(&after);
        verified_fingerprint = Some(after.fingerprint);
        let clean = diff.is_clean();
        let dirty = diff.all_changed_paths();
        if !clean {
            if !combined.is_empty() && !combined.ends_with('\n') {
                combined.push('\n');
            }
            combined.push_str(&format!(
                "[Warning: verification command modified workspace files: {}]",
                dirty.join(", ")
            ));
        }
        (Some(clean), dirty)
    } else {
        (None, Vec::new())
    };

    let exit_code = status
        .and_then(|s| s.code())
        .unwrap_or(if timed_out { -1 } else { 1 });
    // Note: Single truncation is performed centrally by ToolOrchestrator AFTER RawOutputRecorder.
    let rendered =
        format!("Exit code: {exit_code}\nWall time: {wall_secs:.2}s\nOutput:\n{combined}");
    let succeeded = !timed_out && !revoked && exit_code == 0 && workspace_remained_clean != Some(false);

    let mut metadata = json!({
        "command": args.command,
        "workdir": workdir.display().to_string(),
        "exit_code": exit_code,
        "timed_out": timed_out,
        "permission_revoked": revoked,
        "wall_time_seconds": wall_secs,
        "raw_output_bytes": combined.len(),
    });
    if let Some(max_tok) = args.max_output_tokens {
        metadata["requested_max_output_tokens"] = json!(max_tok);
    }
    if let Some(clean) = workspace_remained_clean {
        metadata["workspace_remained_clean"] = json!(clean);
        metadata["workspace_dirty_paths"] = json!(workspace_dirty_paths);
        metadata["workspace_fingerprint_after"] = json!(verified_fingerprint);
    }

    Ok(ToolResult {
        content: rendered,
        success: succeeded,
        metadata,
        attachments: Vec::new(),
    })
}

#[async_trait]
impl ToolHandler for ExecCommandHandler {
    fn name(&self) -> &'static str {
        "exec_command"
    }

    fn capability(&self) -> Option<CapabilityKind> {
        Some(CapabilityKind::Shell)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "exec_command".to_string(),
            description: shell_description(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "cmd": {
                        "type": "string",
                        "description": "Shell command to execute."
                    },
                    "workdir": {
                        "type": "string",
                        "description": "Working directory for the command. Defaults to the turn cwd."
                    },
                    "yield_time_ms": timeout_schema("Fallback command timeout used only when timeout_ms is absent."),
                    "timeout_ms": timeout_schema("Command timeout in milliseconds."),
                    "max_output_tokens": output_tokens_schema(),
                    "shell": {
                        "type": "string",
                        "description": format!("Shell binary to launch. Defaults to {DEFAULT_SHELL}.")
                    },
                    "login": {
                        "type": "boolean",
                        "description": "Login-shell startup."
                    }
                },
                "required": ["cmd"],
                "additionalProperties": false
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, invocation: &ToolInvocation) -> bool {
        parse_exec_args(&invocation.payload)
            .map(|args| !is_known_safe_read_only_command(&args.command))
            .unwrap_or(true)
    }

    fn mutation_domain(&self, invocation: &ToolInvocation) -> MutationDomain {
        if !self.is_mutating(invocation) {
            MutationDomain::ReadOnly(Vec::new())
        } else {
            MutationDomain::WorkspaceGlobal
        }
    }

    fn concurrency_domain(&self, invocation: &ToolInvocation) -> ConcurrencyDomain {
        let target_dir = parse_exec_args(&invocation.payload)
            .ok()
            .and_then(|args| args.workdir)
            .map(|raw| invocation.context.resolve_path(&raw));
        let workdir = resolve_effective_workdir(
            &invocation.context.workspace_root,
            target_dir.as_deref().or(Some(&invocation.context.cwd)),
        );
        if !self.is_mutating(invocation) {
            ConcurrencyDomain::WorkspaceRead {
                workdir,
                paths: Vec::new(),
            }
        } else {
            ConcurrencyDomain::WorkspaceGlobal { workdir }
        }
    }

    fn approval_requirement(
        &self,
        invocation: &ToolInvocation,
    ) -> Result<ApprovalRequirement, ToolError> {
        let args = parse_exec_args(&invocation.payload)?;
        evaluate_shell_approval(&args, &invocation.context)
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args = parse_exec_args(&invocation.payload)?;
        execute_shell(args, &invocation.context).await
    }
}

#[async_trait]
impl ToolHandler for ShellCommandHandler {
    fn name(&self) -> &'static str {
        "shell_command"
    }

    fn capability(&self) -> Option<CapabilityKind> {
        Some(CapabilityKind::Shell)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "shell_command".to_string(),
            description: shell_description(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "Shell command to execute."
                    },
                    "workdir": {
                        "type": "string",
                        "description": "Working directory for the command. Defaults to the turn cwd."
                    },
                    "timeout_ms": timeout_schema("Command timeout in milliseconds."),
                    "max_output_tokens": output_tokens_schema()
                },
                "required": ["command"],
                "additionalProperties": false
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, invocation: &ToolInvocation) -> bool {
        parse_shell_args(&invocation.payload)
            .map(|args| !is_known_safe_read_only_command(&args.command))
            .unwrap_or(true)
    }

    fn mutation_domain(&self, invocation: &ToolInvocation) -> MutationDomain {
        if !self.is_mutating(invocation) {
            MutationDomain::ReadOnly(Vec::new())
        } else {
            MutationDomain::WorkspaceGlobal
        }
    }

    fn concurrency_domain(&self, invocation: &ToolInvocation) -> ConcurrencyDomain {
        let target_dir = parse_shell_args(&invocation.payload)
            .ok()
            .and_then(|args| args.workdir)
            .map(|raw| invocation.context.resolve_path(&raw));
        let workdir = resolve_effective_workdir(
            &invocation.context.workspace_root,
            target_dir.as_deref().or(Some(&invocation.context.cwd)),
        );
        if !self.is_mutating(invocation) {
            ConcurrencyDomain::WorkspaceRead {
                workdir,
                paths: Vec::new(),
            }
        } else {
            ConcurrencyDomain::WorkspaceGlobal { workdir }
        }
    }

    fn approval_requirement(
        &self,
        invocation: &ToolInvocation,
    ) -> Result<ApprovalRequirement, ToolError> {
        let args = parse_shell_args(&invocation.payload)?;
        evaluate_shell_approval(&args, &invocation.context)
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args = parse_shell_args(&invocation.payload)?;
        execute_shell(args, &invocation.context).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advertised_shell_matches_the_default_process_and_pipelines_stay_reviewable() {
        let args = parse_exec_args(&ToolPayload::Function {
            arguments: json!({"cmd": "ls -la; find . -name '*.md' | head -50"}).to_string(),
        })
        .unwrap();
        let cmd = build_shell_command(&args, Path::new("."));
        let program = cmd.as_std().get_program().to_str().unwrap();
        assert_eq!(
            program,
            if cfg!(windows) {
                "powershell.exe"
            } else {
                "/bin/sh"
            }
        );
        for spec in [ExecCommandHandler.spec(), ShellCommandHandler.spec()] {
            let ToolSpec::Function(spec) = spec else { unreachable!() };
            assert!(spec.description.contains(program));
        }
        assert!(!is_known_safe_read_only_command(&args.command));
    }

    #[test]
    fn shell_schema_matches_timeout_and_token_arguments() {
        let payload = |args: serde_json::Value| ToolPayload::Function {
            arguments: args.to_string(),
        };
        for spec in [ExecCommandHandler.spec(), ShellCommandHandler.spec()] {
            let ToolSpec::Function(spec) = spec else {
                panic!("shell tool must have function parameters");
            };
            let props = &spec.parameters["properties"];
            for key in ["timeout_ms", "yield_time_ms", "max_output_tokens"] {
                if key == "yield_time_ms" && spec.name != "exec_command" {
                    continue;
                }
                assert_eq!(props[key]["type"], "integer");
                assert_eq!(props[key]["minimum"], 0);
                assert!(props[key].get("maximum").is_none());
                if key != "max_output_tokens" {
                    let description = props[key]["description"].as_str().unwrap();
                    for ms in [MIN_TIMEOUT_MS, DEFAULT_TIMEOUT_MS, MAX_TIMEOUT_MS] {
                        assert!(
                            description
                                .split(|c: char| !c.is_ascii_digit())
                                .any(|s| s.parse() == Ok(ms))
                        );
                    }
                }
            }
        }

        let exec = |args| parse_exec_args(&payload(args)).unwrap().timeout_ms;
        let shell = |args| parse_shell_args(&payload(args)).unwrap().timeout_ms;
        assert_eq!(exec(json!({"cmd": "x"})), DEFAULT_TIMEOUT_MS);
        assert_eq!(shell(json!({"command": "x"})), DEFAULT_TIMEOUT_MS);
        assert_eq!(
            exec(json!({"cmd": "x", "yield_time_ms": 0})),
            MIN_TIMEOUT_MS
        );
        assert_eq!(
            exec(json!({"cmd": "x", "yield_time_ms": 800, "timeout_ms": 400})),
            400
        );
        assert_eq!(
            shell(json!({"command": "x", "timeout_ms": MAX_TIMEOUT_MS + 1})),
            MAX_TIMEOUT_MS
        );
        assert!(parse_shell_args(&payload(json!({"command": "x", "timeout_ms": 0.5}))).is_err());
        assert!(parse_exec_args(&payload(json!({"cmd": "x", "max_output_tokens": -1}))).is_err());
    }
}
