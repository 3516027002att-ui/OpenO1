# OpenO1 Local Daemon HTTP/SSE API Specification (`v1`)

- **Contract Version**: `v1`
- **SQLite Schema**: `v18` (`v18_model_profiles`). The HTTP routes and discovery file still use `v1`. Negotiate new features through `GET /v1/health` (§4.1).
- **Daemon Binary**: `openo1d` (`crates/daemon`)
- **Aligned PRD**: [PRD.md](./PRD.md) (§2.4, §4.1–4.3, §5.1, §6.4–6.5; complete product scope)
- **Target clients** include the native Rust + Rune desktop app, CLI (`openo1`), and approved browser and mobile clients. The desktop app uses the loopback API directly.
- **Transport**: HTTP/1.1 REST (JSON + streaming binary artifacts) + Server-Sent Events (SSE), bound strictly to loopback `127.0.0.1:<port>` (ephemeral `:0` by default).

---

## 1. Discovery, Single-Instance Lock & Lifecycle

### 1.1 Data Directory Resolution

`openo1d` resolves its home directory (`<OPENO1_HOME>`) in order:
1. `--home <PATH>` CLI flag
2. `OPENO1_HOME` environment variable
3. `%USERPROFILE%\.openo1` on Windows, or `$HOME/.openo1` on Unix

### 1.2 Single-Instance Exclusive OS Lock (`daemon.lock`)

Before binding a socket or opening SQLite, `openo1d` opens `<OPENO1_HOME>/daemon.lock` and acquires a non-blocking exclusive OS file lock (`std::fs::File::try_lock()`).
- If another `openo1d` instance already holds the lock, startup **fails fast** with a clear diagnostic referencing the running PID and `base_url` (if `daemon.json` exists).
- The OS automatically releases the lock on crash or `SIGKILL`, preventing stale lockfiles.

### 1.3 Atomic Discovery File (`daemon.json`)

After acquiring `daemon.lock` and binding `127.0.0.1:<port>`, `openo1d` generates a 256-bit cryptographically random Bearer token (`o1d_<64 lowercase hex chars>`) and atomically writes `<OPENO1_HOME>/daemon.json` (via same-directory temp file + `fsync` + OS-native atomic replace):

```json
{
  "pid": 18420,
  "base_url": "http://127.0.0.1:54123",
  "token": "o1d_9f3c7e...64hex...",
  "api_version": "v1",
  "started_at_ms": 1765965600000
}
```

On graceful shutdown (`Ctrl-C` / shutdown signal):
1. Active SSE streams close, HTTP server drains, Dream background loop and Windows global emergency-stop hotkey (`Ctrl+Alt+Esc`) stop cleanly, active Works/Chats cancel and flush checkpoints, and SQLite WAL checkpoints.
2. `daemon.json` is removed **before** `daemon.lock` is released.

---

## 2. Security, Headers & Idempotency

Every route under `/v1/*` enforces all three defenses in order:

### 2.1 `Host` Validation (Anti-DNS-Rebinding)

Every request MUST include a `Host` header targeting loopback:
- `127.0.0.1` or `127.0.0.1:<bound_port>`
- `localhost` or `localhost:<bound_port>`
- `[::1]` or `[::1]:<bound_port>`

Any other `Host` value (including arbitrary domains pointing to `127.0.0.1` via DNS rebinding) is rejected with **`403 Forbidden`** (`code: "forbidden_host"`).

### 2.2 `Origin` Allowlist & CORS (Anti-Localhost-CSRF)

- **Absent `Origin` header** (CLI, `curl`, native desktop backend HTTP clients): permitted (still requires valid `Host` and Bearer token).
- **Present `Origin` header** (browser, WebView, Electron renderer, Tauri renderer): strictly parsed as `scheme://host[:port]` (no userinfo, path, query, or fragment) and MUST match the allowlist:
  - `http://127.0.0.1[:<port>]`
  - `http://localhost[:<port>]`
  - `http://[::1][:<port>]`
  - `tauri://localhost`, `https://tauri.localhost`, `app://localhost`, `openo1://localhost`
  - Any extra origins explicitly passed via `openo1d --allow-origin <ORIGIN>`
- `Origin: null` and untrusted web origins are rejected with **`403 Forbidden`** (`code: "forbidden_origin"`).
- CORS `OPTIONS` preflight requests succeed (`204 No Content`) **only** for allowlisted origins without requiring `Authorization` on the preflight itself, returning `Vary: Origin`, `Access-Control-Allow-Origin`, `Access-Control-Allow-Methods`, `Access-Control-Allow-Headers` (`Authorization, Content-Type, Idempotency-Key, If-None-Match, Last-Event-ID, X-OpenO1-Event-Epoch, X-Artifact-Kind, X-Artifact-Name`), and `Access-Control-Expose-Headers` (including `X-OpenO1-Event-Epoch`).

### 2.3 Bearer Authentication (Constant-Time)

All `/v1/*` requests (except allowlisted CORS `OPTIONS` preflight) MUST send:

```http
Authorization: Bearer <token>
```

- Token verification compares SHA-256 digests in constant time, preventing both content and length timing leaks.
- **SSE authentication (`GET /v1/events`)**: strictly requires `Authorization: Bearer <token>` (URL query tokens like `?token=...` are intentionally **not** accepted to avoid leaking credentials into logs, browser history, or proxies). Browser/WebView/Electron/Tauri clients should consume `GET /v1/events` with `fetch()` streaming + `ReadableStream` + `Last-Event-ID` (see [§10.4](#104-recommended-sse-client-pattern-fetch-streaming)).
- Missing or invalid credentials return **`401 Unauthorized`** (`code: "unauthorized"`).

### 2.4 `Idempotency-Key` on Mutating `POST` Endpoints

All mutating `POST /v1/*` endpoints support an optional header:

```http
Idempotency-Key: <1..128 visible ASCII chars>
```

- The daemon scopes each POST key to its exact path and query string and compares SHA-256 hashes of the raw request bytes. While the entry is in flight or cached, changing the body under the same key returns `409 idempotency_conflict`.
- Identical requests wait for an in-flight operation. When a cacheable 2xx result is available, duplicates receive the stored response with `X-Idempotency-Replayed: true`. The in-memory cache has a 10-minute TTL, a 1,024-entry capacity and a 2 MiB response limit. Eviction, expiry or a daemon restart can end replay protection.
- For ordinary POSTs, the daemon caches only successful responses. A waiter can execute again if no cached result remains. **Rollback has stricter rules.** Identical waiters never take over execution. The cache retains 2xx and 5xx rollback receipts. A 4xx rejection is shared only with current waiters. When all 1,024 slots are in flight, admission fails with `429 idempotency_busy`. Keep one submission in flight per operation. An error or disconnect may follow a successful write. Read back the state or ask the user to verify the outcome before acting. Never replay a rollback that returned `work_rollback_bookkeeping_failed` or `work_rollback_partial` (§9.2).
- Reuse a key only for the same operation, daemon, target and identical body within the replay window. Changed inputs or a fresh confirmation require a new key.
- 成功删除普通或临时聊天后，服务清除该聊天的创建回执及所有子路由的 POST 回执，包括处理中的请求。归属按完整解码后的聊天 ID 判断，覆盖服务分配和客户端指定的 ID。正在等待相同回执的请求收到 `404 not_found`。客户端应停止重试旧请求，重新创建会话须使用新键。
- `POST /v1/artifacts` bypasses the 4 MiB JSON idempotency buffer to preserve streaming up to 64 MiB (and 44 MiB chunked JSON base64 uploads), because the underlying SHA-256 `ArtifactStore` is natively content-addressed idempotent.

### 2.5 PATCH field presence and clearing

Send only edited fields and any required version. For the following three endpoints, clients that distinguish omission from clearing may send a single `Content-Type: application/merge-patch+json` header. A duplicate Content-Type returns `415 unsupported_media_type`.

| PATCH target | Fields that accept an explicit clear |
| --- | --- |
| `/v1/projects/{id}` | `workspace_path`, subject to the workspace mode rules in §6 |
| `/v1/chats/{id}` | `project_id`, `reasoning_effort` |
| `/v1/memories/{id}` | `source_chat_id`, `source_node_range` |

- Omit a key to leave it unchanged. Send a concrete value to update it. Preserve `false`, `0`, empty strings and empty arrays when those values are intended and valid.
- Only the listed fields accept `null` as a clear with the merge-patch media type. Other optional fields ignore `null`. The daemon applies the typed fields as a unit, including whole policy objects.
- With `application/json`, all optional fields ignore `null` for compatibility with older clients that populated every unused field with `null`. Switch a client to merge-patch only after it omits untouched keys. Read back the response to confirm a clear when talking to an older daemon.

---

## 3. Unified Error Envelope & Status Codes

The API returns structured errors as `application/json` with `error.code`, `error.message` and optional `error.details`. Use the code and structured IDs to choose a recovery action. Never parse the message to infer ownership.

```json
{
  "error": {
    "code": "cas_conflict",
    "message": "conflict on memory 'mem_01': expected version 2, actual 3",
    "details": {
      "entity": "memory",
      "id": "mem_01"
    }
  }
}
```

| HTTP Status | Error `code` | Meaning |
| :--- | :--- | :--- |
| `400 Bad Request` | `invalid_argument`, `invalid_json`, `invalid_query`, `invalid_path`, `invalid_header`, `serialization_error` | Validation failure or malformed input |
| `401 Unauthorized` | `unauthorized` | Missing or invalid `Authorization: Bearer <token>` |
| `403 Forbidden` | `forbidden_host`, `forbidden_origin`, `policy_denied`, `capability_disabled` | Security middleware or `CapabilityPolicy` rejection |
| `404 Not Found` | `not_found`, `route_not_found` | Entity or `/v1/*` route does not exist |
| `409 Conflict` | `cas_conflict`, `chat_branch_changed`, `work_permission_changed`, `question_closed`, `work_rollback_conflict`, `work_workspace_review_required`, `work_workspace_binding_changed`, `work_workspace_read_disabled`, `work_workspace_write_disabled`, `work_checkpoint_changed`, `work_rollback_conflicts_changed`, `workspace_fingerprint_drift`, `emergency_stop_changed`, `approval_already_resolved`, `dream_already_running`, `provider_in_use`, `work_already_completed`, `work_workflow_resume_invalid`, `runtime_shutting_down`, `idempotency_conflict`, `busy`, `conflict` | Inspect the operation-specific code and details before refreshing the affected entity or asking for renewed confirmation. |
| `413 Payload Too Large` | `payload_too_large` | Upload or JSON body exceeds daemon limit (`64 MiB` for raw binary artifacts, `44 MiB` JSON base64 artifacts, `4 MiB` for standard JSON) |
| `415 Unsupported Media Type` | `unsupported_media_type` | Unsupported content type (e.g. missing `application/json`) |
| `423 Locked` | `locked`, `work_tier_locked` | A protected memory or thread cannot be edited, or the requested Work tier is locked (§9.1). |
| `429 Too Many Requests` | `idempotency_busy` | No free idempotency slot. Wait for an active operation to finish. |
| `500 Internal Server Error` | `internal_error`, `storage_error`, `work_control_error`, `io_error`, `work_rollback_bookkeeping_failed`, `work_rollback_partial`, `work_rollback_outcome_unknown` | Partial and bookkeeping failures confirm writes. An unknown outcome gives no assurance about disk changes. Inspect the corresponding receipt (§9.2). |
| `502 Bad Gateway` | `model_error` | Upstream LLM / search provider HTTP or protocol error |
| `503 Service Unavailable` | `provider_not_configured`, `service_unavailable` | No configured/enabled model provider for the requested role or engine shutting down |

---

## 4. Health, Capabilities, Settings & Model Pool

### 4.1 `GET /v1/health`

返回本机服务健康状态、版本和运行指标。`work_model_override=true` 表示支持 Work 单次模型选择（§9.1）。旧版 `v1` 服务可能忽略未知字段。该标记缺失或为 `false` 时，桌面阻止提交显式指定模型或思考强度的任务，并保留草稿。选择「按角色分配」并沿用角色强度时无需该标记。

`idle_shutdown=true` 表示服务支持按实例校验的空闲关停。缺失时不得尝试用进程号强行关停。

新客户端按当前服务实例分别检查以下标记。字段缺失与 `false` 的处理相同。

| 健康标记 | 为 `true` 时支持的操作 | 缺失时的处理 |
| --- | --- | --- |
| `work_permissions` | 新建、读取和调整 Work 权限（§9.1、§9.1.1） | 停用调权。已有明确权限选择时保留草稿，避免旧服务静默忽略限制。 |
| `work_swarm` | 创建 Swarm 任务、读取团队看板、定向追加和控制成员（§9.1、§9.1.2） | 保留 Swarm 草稿并提示更新服务，停用对应请求，不自动换档。 |
| `work_intents` | Chat 和 Work 识别 `/plan`、`/goal`（§7.6） | 保留命令草稿，禁止当作普通指令发送。Work 的 `/plan` 还要求 `work_permissions`。 |
| `user_questions` | 查询和回答 `ask_user` 问题（§7.7） | 不请求问题接口。工具审批仍走 §9.3。 |
| `panel_requests` | 接收 `show_in_panel` 的右栏展示请求（§7.8） | 不依赖服务主动打开右栏。 |
| `artifact_library` | 资料库列表与元数据更新（`GET /v1/artifacts`、`PATCH /v1/artifacts/{id}`，§5.4–§5.5） | 桌面资料库页提示更新并重启本机服务，不发起列表请求。 |
| `library_v2` | 方案 A 解耦资料库（`library_entries`、`external_file_refs`、4 层 FileId 定位、存储策略、GC、草稿与中断回合恢复，§5.6） | 桌面自动回退至 `/v1/artifacts` |
| `openui_v1` | OpenUI Lang 受控原生 UI 协议、SQLite v14 `openui_documents` 与 `/v1/openui/*` 端点（§7.9） | 不发起 `/v1/openui/*` 请求 |

`work_boost_route=true` 表示服务支持手选 Boost 路由（§9.1）。缺失或为 `false` 时，只能使用自动分流。已有手选草稿保留原选择并提示兼容性问题，避免旧服务忽略字段。

`work_history=true` 表示支持独立 Work 对话的分页历史（§9.1），旧版服务缺失时保留详情和实时视图。

`work_command_history=true` 表示服务支持按任务读取持久化命令预览（§9.1）。缺失或为 `false` 时，桌面仅展示当前订阅期间收到的 Work 命令事件。

`chat_cancel_work_ids=true` 表示编辑和撤回消息支持 `cancel_work_ids`（§7.4）。能力缺失或为 `false` 时，桌面只发送普通操作，不提供按名单取消任务的入口。

`chat_annotation_snapshots=true` 表示服务保存回复标记，并在组装模型请求时过滤批注的内部定位字段（§7.3）。标记缺失或为 `false` 时，桌面将新提交的选区、来源和回复按可读的引用文本写入 `content`，发送空的 `annotations` 数组。兼容格式不保留跳转来源的卡片，回执按实际发送文本核对。

`temporary_chat_in_memory=true` 表示支持独立内存临时会话。旧服务缺少此标记时，桌面禁止向其提交临时会话，保留草稿并提示更新。

`chat_interrupt_turn_id`、`chat_typing_lease` 和 `chat_branch_notifications` 分别声明按回合停止、可续期的输入状态和按分支筛选的通知。旧服务缺少对应标记时，桌面停用该操作。禁止把迟到的按回合停止请求降级为停止当前会话。

**Response `200 OK`**:
```json
{
  "status": "ok",
  "api_version": "v1",
  "daemon_version": "0.1.0",
  "idle_shutdown": true,
  "work_model_override": true,
  "work_permissions": true,
  "work_intents": true,
  "user_questions": true,
  "panel_requests": true,
  "work_boost_route": true,
  "work_swarm": true,
  "work_command_history": true,
  "work_history": true,
  "chat_annotation_snapshots": true,
  "chat_cancel_work_ids": true,
  "chat_interrupt_turn_id": true,
  "chat_typing_lease": true,
  "chat_branch_notifications": true,
  "temporary_chat_in_memory": true,
  "artifact_library": true,
  "library_v2": true,
  "pid": 18420,
  "uptime_ms": 48210,
  "latest_event_seq": 128,
  "active_works": 2,
  "active_chats": 1,
  "pending_approvals": 0,
  "dream_running": false,
  "providers_configured": 2,
  "desktop_lease": {
    "status": "free"
  }
}
```

#### 4.1.1 `POST /v1/system/shutdown`

仅限显式请求关闭本机服务，沿用回环地址、Host、Origin 与 Bearer 校验。JSON 只接受 `{"expected_pid":18420,"expected_started_at_ms":1798100012345}`，两项均取自本次连接对应的 `daemon.json`。

- 服务实例变化或正在退出时返回 `409`。有 Chat、Work、Dream、尚未结束的任务回调或待审批时返回 `409 busy`，继续接受新任务。等待下次检查的定时器不计为活动任务。
- 服务在同一个准入锁内确认空闲并停止接收新任务，成功返回 `200 OK` 和 `{"stopping":true,"pid":18420}`。响应表示开始关停。HTTP 和事件流结束后按序释放后台服务与数据库，移除发现文件并释放目录锁。重启须等待锁释放，重新读取连接信息并核对新服务身份。

### 4.2 `GET /v1/capabilities`

返回已挂载的 `CapabilityPackage`、浏览器和桌面后端状态、`ResourceCoordinator` 并发限制及当前 `DesktopLeaseState`。设置页结合健康检查显示版本与工具就绪状态。`available` 只反映服务就绪情况。Chat 和 Work 常驻提供权限范围内的工具，实际执行仍受项目权限、审批、桌面租约和急停约束。刷新结果不得覆盖更新的急停状态。

**Response `200 OK`**:
```json
{
  "capabilities": [
    {
      "id": "browser",
      "kind": "browser",
      "description": "Pure-Rust CDP controllable browser ...",
      "min_tier": "work_standard",
      "available": true,
      "reason": "edge detected at ...",
      "tools": ["browser_click", "browser_close_tab", "browser_dom_snapshot", "browser_navigate", "browser_open_tab", "browser_screenshot", "browser_scroll", "browser_type"]
    }
  ],
  "resource_stats": {
    "active_workdir_partitions": 1,
    "active_network_read_hosts": 2,
    "active_network_mutating_hosts": 0,
    "active_browser_tabs": 0,
    "network_read_global_limit": 24,
    "network_read_chat_reserved": 4,
    "network_read_per_host_limit": 4,
    "browser_max_tabs": 6,
    "singleflight_cached_entries": 5,
    "singleflight_in_flight": 0
  },
  "desktop_lease": {
    "status": "free"
  }
}
```

### 4.3 `GET /v1/settings` & `PUT /v1/settings`

- **`GET /v1/settings`** -> `200 OK`: `{ "settings": { "<key>": <json_value>, ... } }`
- **`PUT /v1/settings`** accepts a batch upsert in the canonical form `{ "settings": { "<key>": <json_value>, ... } }` and returns `{ "settings": { ... } }`. A flat object is also accepted. Use the wrapper to avoid ambiguity when a key is named `settings`.

这里存放通用键值，写入自定义键不会自动改变运行时行为。桌面外观、回复字号、侧栏宽度、减少动态和减少透明度保存在本机 `desktop-display.json`。临时聊天从 Chat 单独创建，是否参考记忆由本次会话决定（§7.1）。

`work_max_concurrent_agents` 控制跨 Work 共享的 Agent 并发上限。通过 `PUT /v1/settings` 写入 1 至 256 的整数即可生效，传 `null` 恢复自动值。自动值按系统可用并行度取 1 至 16，获取失败时取 4。服务启动时优先读取 SQLite，仅在该键不存在时读取 `desktop-display.json` 的同名设置。

#### 4.3.1 Work 模式和权限偏好

桌面与 Daemon 共用 `<OPENO1_HOME>/desktop-display.json` 中的四个顶层字段。两项偏好独立解析，适用于新建 Work 和 Chat 的 `spawn_work`。通过 `PUT /v1/settings` 写入同名键不会修改这些偏好。

| 请求字段 | 固定默认值 | 最近一次手选值 | 首次使用 |
| --- | --- | --- | --- |
| `execution_tier` | `work_fixed_execution_tier` | `work_execution_tier` | `standard` |
| `permission_tier` | `work_fixed_permission_tier` | `work_permission_tier` | `full_access`（完全权限） |

每项依次采用本次请求的显式值、固定值、最近一次手选值、首次使用值。省略请求字段或传 `null` 时沿用偏好。固定值为 `null` 时恢复记忆模式。旧偏好命中锁定档位时，新建任务使用 `standard`，保留固定或记忆策略。固定期间仍可临时改选，之前记住的值保留。桌面在记忆模式下保存手选值，调整运行中权限须等成功回执。项目上限、历史任务、`/plan` 临时限制和模型调权均不回写偏好。

两项都明确指定时，Daemon 跳过读取偏好文件。文件不存在时使用首次值。需要读取而文件格式无效时返回 `400 invalid_argument`，可修复设置或在本次请求中传齐两项。已创建的任务按自己的记录续跑（§9.1）。

### 4.4 Model & Search Providers (`/v1/models/providers`)

API keys are encrypted at rest with Windows DPAPI (fallback on non-Windows). `GET` responses **never** return plaintext API keys (`has_api_key` + masked `api_key_hint` only).

- **`GET /v1/models/providers`** (optional query `?kind=llm|image_gen|search`) -> `200 OK`: `{ "providers": [ ModelProviderView, ... ] }`
- **`POST /v1/models/providers`**: Create or update (`UpsertModelProvider`).
  - `id`: optional (omit to generate `prov_...`; provide to update existing).
  - `name`: string (required).
  - `kind`: `"llm"` (default) | `"image_gen"` | `"search"`.
  - `dialect`: `"open_ai_compatible"` | `"deep_seek"` | `"open_ai_responses"` | `"tavily"` | `"brave"` | `"exa"` | `"searxng"` | `"keenable"` | `"custom_http"`.
  - `auth_mode`: `"bearer"` (default) | `"x_api_key"` | `"api_key_header"` | `"query_param"` | `"none"`. 空 Key 绝不发送 `Authorization: Bearer `；`Bearer` 模式下自动去重误贴的 `Bearer ` 前缀及首尾成对引号/换行。
  - `base_url`: string (required; LLM 类型入库及客户端构造前统一剥离尾部 `/chat/completions`、`/responses` 并保留 query)。
  - `default_model` 为字符串，`models` 为字符串数组。优先使用非空默认模型，再取列表首个非空 ID。桌面新建语言模型供应商时至少填写一项。搜索无需模型。
  - `supports_vision` 与 `supports_reasoning` 为布尔值，API 省略时默认 `false`。前者声明图片输入能力，后者允许按接口指定思考强度（§4.5.1）。后者为 `false` 时省略强度参数，模型仍可能思考。
  - `supports_tools` 是兼容字段。语言模型保存和返回时始终为 `true`，包括读取旧值为 `false` 的记录。非语言模型保留原有字段语义。此字段不能关闭 Chat 或 Work 的工具，也不授予执行权限。
  - 更新时省略 `api_key` 或传 `null` 保留旧密钥，传 `""` 清除，传非空值加密替换。桌面换地址时要求更换或明确清除旧密钥，有额外请求头时须确认移除。`extra_headers` 会随供应商记录返回，禁止用于保存密钥。
  - `model_profiles`: `ModelProviderView` 附脱敏的逐模型覆盖列表（仅返回 `has_override_api_key` 与 `override_api_key_hint`，绝不回显明文密钥）。
  - `extra_headers`: `{ [k]: string }`, `search_config`: JSON object, `enabled`: bool (default `true`).
  - Returns **`200 OK`** `{ "provider": ModelProviderView }`.
- **`PUT /v1/models/providers/{id}/models/{model_id}`**（支持 URL 编码的含 `/` 模型 ID）: 新增或更新单模型独立配置 `model_profiles`（含 `display_name`、`override_base_url`、`override_api_key`、`override_extra_headers`、`auth_mode`、`dialect_override`、`reasoning_replay_mode`、`temperature_policy`、`output_token_field`、`supports_vision`、`supports_documents` 占位字段、`supports_reasoning`、`supports_tool_role_images`、`enabled`）。变更 `override_base_url` 且原记录已有独立密钥或非空自定义头时，必须显式重填/清除旧密钥与旧头，否则返回 `400 invalid_argument`；运行时在地址变更后也不会继承父供应商密钥或自定义头。返回 **`200 OK`** `{ "profile": ModelProfileView }`。
- **`DELETE /v1/models/providers/{id}/models/{model_id}`**: 删除单模型覆盖并恢复继承父供应商默认配置。返回 **`200 OK`** `{ "deleted": true, "provider_id": "...", "model_id": "..." }`。
- **`DELETE /v1/models/providers/{id}`**: Deletes a provider（`ON DELETE CASCADE` 自动清理关联 `model_profiles`）. Returns **`409 Conflict`** (`code: "provider_in_use"`) if still referenced by any model binding, **`404 Not Found`** if absent, or **`200 OK`** `{ "deleted": true, "id": "..." }`.
- **`POST /v1/models/providers/{id}/test`** 按供应商类型检查。HTTP 200 表示收到检查回执，通过与否看 `ok`。桌面只显示脱敏反馈，避免直接显示或记录上游 `message`。
  - `llm` 对默认模型发一次 `ping`，输出上限 16 个 token。无工具、无角色参数，可能计费。未配置可用模型 ID 时返回参数错误。成功不代表任何角色、多轮对话或工具调用可用。
  - `search` 向所选供应商查询 `OpenO1 Rust`，最多取一条，可能计费。当 `ok: true` 且返回 0 条结果时，`message` 明示“返回 0 条结果，可能是空响应或字段配置不匹配”。
  - **免 Key 公共搜索兜底与回执**：`/v1/settings` 支持布尔设置 `search_allow_public_fallback`（默认 `true`，`null` 恢复默认）。未配置私有或环境变量搜索源时，默认按 `Keenable Public → Exa Hosted MCP → DuckDuckGoHtml` 兜底。注意：Keenable Public 与 Exa Hosted MCP 均无 ZDR 保证，会按 IP 记录与限流查询词，关闭该开关即可停用。`web_search` 回执 `metadata.provider` 记录实际命中源；批查询混用多源时附 `providers_used`，发生降级或失败时附 `fallback_attempts`（含 `status: "cooldown" | "empty" | "rate_limited" | "error"`）。
  - `image_gen` 仅检查 `enabled` 和 `base_url` 是否为带主机的 HTTP 或 HTTPS 地址。不会连接上游、发起生图或验证密钥。响应中的 `model_used` 即使有值也只是配置的默认模型。
  - **Response `200 OK`** (`ProviderTestResult`):
    ```json
    {
      "provider_id": "prov_deepseek",
      "provider_name": "DeepSeek",
      "kind": "llm",
      "ok": true,
      "latency_ms": 142,
      "model_used": "deepseek-flash",
      "message": "connected (response: OK)"
    }
    ```

自定义搜索使用 `kind="search"`、`dialect="custom_http"`，`base_url` 填完整接口地址。`search_config` 默认值为 `{"method":"GET","query_param":"q","results_field":"results"}`。GET 把查询写入 URL 参数。POST 以 JSON 发送查询字段和 `max_results`（1 至 15），查询字段不得与 `max_results` 重名。按 `results_field` 读取顶层数组，每项需有 `url` 或 `link`。编辑时保留其他扩展字段。

### 4.5 Model Role Bindings (`/v1/models/bindings`)

标准角色包括 `chat`、`work_standard`、`boost_default`、`boost_planner`、`boost_investigator`、`boost_implementer`、`boost_verifier`、`boost_adversarial_critic`、`boost_math_prover`、`boost_synthesizer`、`dream`、`vision`、`image_gen`、`search`。Chat 与 Standard 优先使用各自绑定，缺失时互相回退。Boost 与 Swarm 共用 `boost_*` 角色，按具体角色、`boost_default`、`work_standard`、`chat` 的顺序查找。均不可用时取首个已启用且具有可用模型 ID 的语言模型供应商。Work 单次模型选择见 §9.1。

- **Complete-scope role (`ide_tab`, runtime wiring pending)**: Dedicated low-latency / native-FIM model binding slot for IDE AI-Tab (FIM ghost text + Next Edit Prediction). Never routes to heavy reasoning models; falls back to the primary provider's fast non-reasoning model when unbound.

- **`GET /v1/models/bindings`** -> `200 OK`: `{ "bindings": [ ModelBinding, ... ], "resolved": [ ResolvedBindingInfo, ... ] }`
- **`PUT /v1/models/bindings`**: Accepts `{ "bindings": [ UpsertModelBinding, ... ] }` (or a single `UpsertModelBinding` object).
  - `UpsertModelBinding` 包含字符串 `role`、`provider_id`、`model_id`，可选 `reasoning_effort`、`temperature_bps` 和 `max_output_tokens`。`search` 仅使用供应商，传 `model_id: ""`。
  - 返回 **`200 OK`** 和 `{ "bindings": [ ModelBinding, ... ], "resolved": [ ResolvedBindingInfo, ... ] }`。批量写入原子提交，`bindings` 仅按请求顺序返回本次提交的角色。按角色合并，其他绑定保持不变（遗留的 `boost_*` / `dream` / `vision` / `search` 旧库记录不会自动删除）。已提交角色省略的可选参数会清空。显式 `temperature_bps=0` 有效，`max_output_tokens=0` 无效。
- **`DELETE /v1/models/bindings/{role}`** -> `200 OK`: `{ "deleted": true, "role": "...", "resolved": [ ResolvedBindingInfo, ... ] }` (or `404`).
- `ResolvedBindingInfo` 字段：`role`、`source`（`explicit` | `fallback_role` | `auto_provider` | `unavailable`），以及可选的 `resolved_role`、`provider_id`、`provider_name`、`model_id`、`reason`；覆盖 `chat ↔ work_standard` 双向回退、停用供应商/模型配置跳过、以及未配置或供应商缺失说明。

#### 4.5.1 强度、温度与单次输出上限

`reasoning_effort` 在角色、Chat 和 Work 共用七个协议值，依次为 `none`、`minimal`、`low`、`medium`、`high`、`xhigh`、`max`。`none` 请求关闭思考，`minimal` 请求最低思考强度。省略时按各端点的继承规则处理。桌面依据接口格式、官方主机和 `supports_reasoning` 展示选项，服务按原值发送。厂商决定具体模型如何解释或拒绝某个值。详见[能力规则](../crates/protocol/src/reasoning.rs)和[厂商对照表](./MODEL_REASONING.md)。

| 语言模型接口 | 上游强度字段 | 上游输出上限字段 |
| --- | --- | --- |
| `open_ai_responses` | `reasoning.effort` | `max_output_tokens` |
| `open_ai_compatible` | `reasoning_effort` | OpenAI 推理型号用 `max_completion_tokens`，常规兼容接口用 `max_tokens` |
| `deep_seek` | `reasoning_effort` | `max_tokens` |

- `supports_reasoning=false` 时省略强度参数，模型仍可能自行思考。启用后，OpenAI 两种格式、DeepSeek、OpenCode Go 和一般兼容网关均可选择七档。`open_ai_compatible` 连接 `generativelanguage.googleapis.com` 时提供除 `max` 外的六档，连接 `api.anthropic.com` 时省略强度参数。
- 模型 ID 仍影响温度兼容性和输出上限字段。Chat 和 Work 常驻提供授权范围内的工具。遇到不兼容的组合时应改用兼容的接口、模型或强度，不得静默移除工具。
- DeepSeek Chat Completions 同时启用思考和工具时，适配器向同一活跃模型连接完整回传上下文中已有的 `reasoning_content`，包括未调用工具的正文轮次。显式关闭思考时省略该字段，不向其他模型转发。第三方 `open_ai_compatible` 网关默认**不**自动回传私有 `reasoning_content`，需通过 `model_profiles.reasoning_replay_mode = tool_history` 逐模型 opt-in；仅官方规范化后的 `https://api.deepseek.com` 或显式 `deep_seek` 自动启用 `ToolHistory`，且即便 `dialect = deep_seek`，明显非 DeepSeek 家族模型（如 `muse-ember-1.1`、`gpt-*`、`claude-*`、`gemini-*`、`qwen*` 等）也会降为 `Omit` 且不套用 `Temperature::WhenOff`。模型名或地址路径不能单独触发回传。
- `reasoning_content` 不写入聊天记录、检查点或摘要。上述请求遇到无法恢复推理的旧助手消息时，将其可见内容、调用信息和关联的工具结果标记为历史数据，以 `user` 角色引用。此转换仅作用于发往上游的请求，不创建用户消息，也不重放工具调用。
- `temperature_bps` 接受 0 到 20000 的整数，`7000` 表示温度 0.7。显式 0 有效。上游请求只在模型与当前强度允许时传温度。
- `max_output_tokens` 的通用范围为 1 到 4294967295 的整数，限制单次生成，还受上游模型限制，部分模型计入推理消耗。Work 总预算独立。`dream` 不指定强度，省略输出上限时默认 8192。新写入仅接受 1 到 16384，越界返回 `400 invalid_argument`。历史大值仍可读，执行时按 16384 封顶，实际请求还受剩余预算与输入消耗限制。`vision` 图片描述每张最多 160 个 token。`search` 和 `image_gen` 不使用语言模型生成参数。

---

## 5. Binary Artifacts (`/v1/artifacts`)

Content-addressed global SHA-256 store (`art_<64 lowercase hex chars>`) with cross-Work & cross-Chat deduplication.

### 5.1 `POST /v1/artifacts`

Supports **two** upload modes:

1. **Raw Binary Upload** (recommended for large images/files; max `64 MiB`):
   - Send the actual MIME type where possible. For missing or `application/octet-stream` types the daemon inspects the first 512 bytes (UTF-8 boundary safe). Pass `X-Artifact-Encoding: raw` or `?encoding=raw` to force raw binary streaming upload (including `.json` files with `Content-Type: application/json`), or `X-Artifact-Encoding: base64-json` / `?encoding=base64` to force the Base64 JSON envelope below. Without an explicit encoding override, `Content-Type: application/json` is treated as the Base64 envelope only when no `original_name` query parameter or `X-Artifact-Name` header is provided.
   - Optional headers are `X-Artifact-Kind`, `X-Artifact-Name`, `X-Artifact-Library` (`true`/`1`), and `X-Artifact-Encoding` (`raw`/`base64-json`). The default kind is `image` for raster images (`image/svg+xml` defaults to `upload`), `text` for `text/*`, and `upload` otherwise. Query parameters `kind` and `original_name` take precedence over their headers. Omit unknown `width` and `height` values. Supplied dimensions must be unsigned 32-bit integers.
   - Pass `library=true` (query parameter, JSON field, or `X-Artifact-Library: true` header) to explicitly include the artifact in the user library (`library_entries` is created/unarchived while keeping `artifacts` CAS provenance immutable on SHA-256 conflict). Uploads with `kind` in `upload` / `image` default to `add_to_library = true`; `raw_tool_output` and `imported_reasoning_archive` are never added to the library even if `library=true`, and internal `tool_runtime` paths stay excluded.
   - Body: raw binary bytes.
2. **JSON Base64 Upload** (`Content-Type: application/json`, 44 MiB maximum for the entire encoded body). This example uploads a one-pixel PNG.
   ```json
   {
     "base64": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
     "kind": "image",
     "mime_type": "image/png",
     "original_name": "pixel.png",
     "width": 1,
     "height": 1,
     "metadata": {}
   }
   ```

**Response `201 Created`**:
```json
{
  "artifact": {
    "artifact_id": "art_431ced6916a2a21a156e38701afe55bbd7f88969fbbfc56d7fe099d47f265460",
    "sha256": "431ced6916a2a21a156e38701afe55bbd7f88969fbbfc56d7fe099d47f265460",
    "byte_len": 68,
    "kind": "image",
    "mime_type": "image/png",
    "original_name": "pixel.png",
    "width": 1,
    "height": 1,
    "metadata": {},
    "created_at_ms": 1765965600000,
    "last_accessed_at_ms": 1765965600000
  },
  "deduplicated": false
}
```

### 5.2 `GET /v1/artifacts/{id}`

Streams the immutable blob directly from disk in 64 KiB chunks (zero full-file RAM buffering).
- Validates strict `art_<64hex>` format (`400` on invalid ID, preventing path traversal).
- Response headers:
  - `Content-Type`: stored MIME type (or magic-byte sniffed fallback)
  - `Content-Length`: exact byte length
  - `ETag`: `"art_<64hex>"`
  - `Cache-Control`: `private, max-age=31536000, immutable`
  - `X-Content-Type-Options`: `nosniff`
- Conditional request: if `If-None-Match` matches the `ETag`, returns **`304 Not Modified`** with empty body.

### 5.3 `GET /v1/artifacts/{id}/meta`

Returns `{ "artifact": ArtifactMetadata }` (`200 OK` or `404 Not Found`). `ArtifactMetadata` includes optional SQLite v5 columns (`project_id`, `source_chat_id`, `source_node_id`, `archived`, `external_source`) with serde defaults for backwards compatibility.

### 5.4 `GET /v1/artifacts`

Keyset cursor-paginated listing of user-visible library artifacts ordered by `(COALESCE(metadata.library_added_at_ms, created_at_ms) DESC, artifact_id DESC)`.
- Excludes internal `imported_reasoning_archive`, `raw_tool_output`, and `tool_runtime` images unless explicitly promoted with `in_library = true`.
- Query parameters:
  - `q`: optional case-insensitive substring match across `original_name`, `vision_caption`, and `mime_type` (wildcards escaped).
  - `category`: `all` (default) | `document` | `image`.
  - `include_archived` / `only_archived`: boolean filters (default `false`).
  - `limit`: default `50`, clamped to `1..=200`.
  - `before_ts_ms` & `before_id`: composite keyset cursor from the previous page's `next_before_ts_ms` / `next_before_id`.
- Response `200 OK`: `{ "items": [ ArtifactMetadata, ... ], "next_before_ts_ms"?: u64, "next_before_id"?: string }`.

### 5.5 `PATCH /v1/artifacts/{id}`

Updates user-managed library metadata (`original_name` and/or `archived`). Validates `art_<64hex>` format, strips control characters, and rejects an empty trimmed `original_name` (`400 invalid_argument`).
- Request body: `{ "original_name"?: string, "archived"?: bool }`
- Response `200 OK`: `{ "artifact": ArtifactMetadata }` (or `404 not_found`).

### 5.6 Schema v12: Option A Library Entries, External Refs, Recovery & GC

- **Raw `.json` disambiguation on `POST /v1/artifacts`**:
  - `X-Artifact-Encoding: raw` or `?encoding=raw` ALWAYS forces raw streaming upload (even when `Content-Type: application/json`).
  - `X-Artifact-Encoding: base64-json` or `?encoding=base64` ALWAYS selects the Base64 JSON envelope.
  - Otherwise, `application/json` is treated as Base64 JSON envelope only when neither `original_name` query nor `X-Artifact-Name` header is present.
  - Sniff buffer is 512 bytes and tolerates truncated trailing multi-byte UTF-8 sequences while rejecting NUL bytes.
- **Library entries (`/v1/library/entries`, Schema v15 latest-only dedup)**:
  - `GET /v1/library/entries?q=&category=&storage_mode=&include_archived=&only_archived=&limit=&before_ts_ms=&before_id=` -> `{ items: [LibraryEntry], next_before_ts_ms?, next_before_id? }`（按 `updated_at_ms DESC, id DESC` 游标分页；重复上传或同字节重传自动取消归档并顶到最新）
  - 逻辑文件去重优先级：强键 `(source_volume_guid, source_file_id_128)` → 规范化本机路径 `source_path_norm`（兼容原子保存更换 `FileId`）→ 弱回退键 `(project_id, base_mime, lower(trim(display_name)))`（仅吸收无路径/历史条目，不合并不同目录同名文件）。仅移除旧 `library_entries`，底层 SHA-256 `artifacts` 与历史 `chat_nodes` 引用保持完整。
  - `POST /v1/artifacts`（raw query 与 JSON envelope）均支持可选来源字段：`project_id`、`source_chat_id`、`source_node_id`、`source_work_id`、`source_path`（仅在本机无回水探测 `FileId`，不读云盘正文）。`chat_nodes` 发送/编辑/分叉及 `create_running_work` 同事务 `COALESCE` 回填 `source_chat_id` / `source_node_id` / `source_work_id`。
  - `PATCH /v1/library/entries/{id}` (`{ display_name?, archived? }`) -> `{ entry }`
  - `DELETE /v1/library/entries/{id}` -> `{ deleted: true, gc: GcReport }`（立即移除条目与引用计数，关联 Blob 仍遵循 GC 5 分钟安全宽限期）
  - `POST /v1/library/entries/{id}/pin` -> `{ entry }`（一键固定为独立 CAS 副本 `fallback_artifact_id`）
- **External local file references (`/v1/library/external-refs`)**:
  - `POST /v1/library/external-refs` (`{ path, display_name?, mime_type?, project_id?, source_chat_id?, source_node_id?, source_work_id?, add_to_library? }`) -> `201 Created` `{ external_ref, entry?, deduplicated }`（若旧 `external_file_refs` 行仍被历史会话/Work/草稿/固定副本引用，则新建 `xref_*` 而不覆写历史 `byte_len`；`mark_external_refs_modified_by_agent` 仅更新最新一条活跃引用）
  - `POST /v1/library/external-refs/{id}/verify` (`{ project_root? }`) -> `{ external_ref, layer, note? }`（4 层 Windows `FileId` 优先定位 + 云端占位符 `FILE_FLAG_NO_RECALL` 防护）
  - `POST /v1/library/external-refs/{id}/relocate` (`{ path }`) -> `{ external_ref }`
- **Storage policy, usage & GC**:
  - `GET /v1/library/storage-policy` / `PUT /v1/library/storage-policy` (`{ policy: "smart" | "always_managed" | "always_external" }`)
  - `GET /v1/library/storage-usage` -> `LibraryStorageUsage`（含 `managed_entry_count` / `managed_entry_bytes`、`internal_blob_count` / `internal_blob_bytes` 拆分；`external_ref_count` / `external_ref_bytes` 仅统计 `library_entries` 中的活跃 `external_ref` 条目；`unreferenced_blob_count` / `unreferenced_blob_bytes` 严格对齐 GC 5 分钟宽限期与 `imported_reasoning_archive` 排除规则）
- **Schema v14 `artifact_refs` 扩展**：`v14_openui_documents.sql` 在 `PRAGMA foreign_keys = OFF` 保护下原子重建 `artifact_refs`（`WITHOUT ROWID`），新增 `'openui_document'` `owner_kind` 并重建 `idx_artifact_refs_owner`，使持久 Canvas 文档可独立维持 `art_*` 引用计数（临时聊天不写入主库或共享 `artifact_refs`）。
  - `POST /v1/library/gc` -> `GcReport`（保护 `work_file_changes` 回滚链、`imported_reasoning_archive`、`chat_nodes` 的 `attachments_json`/`tool_calls_json`（如 `raw_artifact_ref`）、`openui_documents`、`work_attachments`、`work_injections`、`fallback_artifact_id`、`works.checkpoint_artifact_id`、`composer_drafts`、`manual_pin`；跳过 `created_at_ms` 或 `last_accessed_at_ms` 在最近 5 分钟宽限期内的条目；逐行使用 `SAVEPOINT` 跳过仍被外键引用的行并在磁盘删除失败时保留元数据待重试；仅在实际移除 Blob 文件时计入 `deleted_blob_files` 与 `reclaimed_bytes`）
- **Crash recovery & Work attachments/injections**:
  - `GET /v1/composer-drafts`, `PUT /v1/composer-drafts/{key}`, `DELETE /v1/composer-drafts/{key}`（临时聊天严格禁止写入）
  - `GET /v1/chats/{id}/interrupted-turn?branch_id=` -> `{ turn: ChatTurnRecord | null }`
  - `POST /v1/chats/{id}/turns/{turn_id}/continue` -> `202 Accepted`（基于原 `user_node` 续跑，不重复创建用户气泡）
  - `GET /v1/works/{id}/attachments` -> `{ attachments: [WorkAttachmentRecord] }`
  - `GET /v1/works/{id}/injections` -> `{ injections: [WorkInjectionRecord] }`

---

## 6. L1 Projects & Project Memories

Chat 和 Work 分别管理项目。按 `project_kind` 查询项目，展开时用项目 ID 请求其下的聊天（§7.1）或任务（§9.1）。同名项目可有不同 ID，客户端应按 ID 关联。旧混合项目在 SQLite v9 迁移时拆分，导入项目的外部关联保留在 Chat 一侧。

### 6.1 Projects (`/v1/projects`)

- **`GET /v1/projects`** → `200 OK`，返回 `{ "projects": [ Project, ... ] }`。可选 `project_kind=chat|work`，省略时返回两类项目。默认 `include_archived=false`。
- **`POST /v1/projects`** -> `201 Created`: `{ "project": Project }`
  - `CreateProject` 要求 `name` 非空。建议显式传 `project_kind`。兼容旧客户端时，服务在 `workspace_mode` 缺省或为 `none` 时推断为 `chat`，其他模式推断为 `work`。项目类型创建后不可更改。
  - Chat 项目示例为 `{"project_kind":"chat","name":"课题组","instructions":"回答时标注文献来源。"}`。`instructions` 默认为空字符串，更新时传 `{"instructions":""}` 清除。Chat 项目仅接受默认的 `workspace_mode="none"` 和 `permission_tier="restricted"`，不能绑定路径或自定义能力策略。更新时省略这些工作区及权限字段。
  - Work 项目示例如下。创建时省略 `instructions`，更新时不可设置该字段。
    ```json
    {
      "project_kind": "work",
      "name": "OpenO1 Backend",
      "description": "Rust local-first agent kernel",
      "workspace_mode": "bound_local_dir",
      "workspace_path": "C:\\Projects\\OpenO1",
      "permission_tier": "restricted",
      "capability_policy": null,
      "pinned": false
    }
    ```
  - Work 项目的 `workspace_mode` 可选 `bound_local_dir`（要求 `workspace_path`）、`managed_sandbox` 或 `none`。没有绑定目录或禁止读取时，任务使用仅供内部使用的临时目录，关闭文件读写、Shell 和桌面输入。其他能力和 Work 项目记忆继续按策略提供。
  - 新建 Work 项目时，API 省略 `permission_tier` 默认得到 `full_access`。显式传 `null` 无效。桌面以本机权限偏好初始化，可在创建前改选。上例显式限制为 `restricted`。已有项目保留原权限。自定义 `capability_policy.permission_tier` 可进一步收紧权限，省略嵌套档位时沿用外层档位。
  - 项目权限档、能力策略和单次 `capability_policy_override` 共同限定任务的授权范围（§9.1.1）。`read_only`（只读）可在授权范围内使用 `read_file`、`list_dir` 和 `grep_files`。`restricted`（项目内修改）在允许写入时可用 `apply_patch` 修改工作区。`full_access`（完全权限）可按策略跨目录访问。
  - 项目主机命令要求完全权限、工作区读写和 `allow_shell`，并受角色和命令策略约束。桌面输入还需单独授权并取得租约。托管目录不提供操作系统级的进程隔离。
  - 每次启动和续跑，运行时在允许读取时从实际工作区根目录读取一次 UTF-8 `AGENTS.md`（兼容 BOM）。文件缺失时跳过，其他读取错误记录警告。项目指令不能增加权限或改变核验要求。
  - 模型工具 `grep_files` 按路径分量和行号返回匹配行。`limit` 默认 100，每页最多 500。若返回 `next_cursor`，下次原样传入 `cursor`，保持 `pattern`、`path` 与 `include` 不变。游标过期时去掉它重新查询。分页不限制总匹配数，也不提供跨页文件系统快照。长行完整参与匹配，预览可能缩短。依赖前一操作结果的调用要分批发送，同批工具可并发执行。
- **`GET /v1/projects/{id}`** -> `200 OK`: `{ "project": Project }` (`404` if missing).
- **`PATCH /v1/projects/{id}`** → `200 OK`，返回 `{ "project": Project }`。解绑 Work 工作区时，传 `{"workspace_mode":"none"}` 并省略路径即可清除旧路径。保留 `bound_local_dir` 时单独清除 `workspace_path`（§2.5）会导致校验失败。
- **`DELETE /v1/projects/{id}`** -> `200 OK`: `{ "deleted": true, "id": "..." }` (`404` if missing).

### 6.2 Work Project Memories (`/v1/projects/{id}/memories`)

此组接口管理 Work 项目记忆，独立于 Chat 的个人记忆和项目 Dream。

- **`GET /v1/projects/{id}/memories`** (query `?include_inactive=false`) -> `200 OK`: `{ "memories": [ ProjectMemory, ... ] }`
- **`POST /v1/projects/{id}/memories`** -> `201 Created`: `{ "memory": ProjectMemory }`
  - Body: `{ "category"?: "architecture", "title"?: "", "content": "...", "user_locked"?: false, "source_work_id"?: null }`
- **`PATCH /v1/projects/{id}/memories/{memory_id}`** -> `200 OK`: `{ "memory": ProjectMemory }`
  - Body (`UpdateProjectMemory`): `{ "expected_version": 1, "category"?, "title"?, "content"?, "user_locked"? }`
  - Returns **`409 Conflict`** on CAS version mismatch.
- **`DELETE /v1/projects/{id}/memories/{memory_id}`** -> `200 OK`: `{ "deleted": true, "id": "..." }`
  - Query `?expected_version=<u64>` or JSON body `{ "expected_version": <u64> }`. Returns **`409 Conflict`** on CAS mismatch.

### 6.3 Chat Project Memories (`/v1/projects/{id}/chat-memories`)

- **`GET /v1/projects/{id}/chat-memories`** → `200 OK`，返回 `{ "memories": [ ChatProjectMemory, ... ] }`。每条包含 `id`、`project_id`、`title`、`content` 和 `created_at_ms`。仅返回全部来源仍有效的记忆。
- **`DELETE /v1/projects/{id}/chat-memories/{memory_id}`** → `200 OK`，返回 `{ "deleted": true, "id": "..." }`。无需版本号，删除后保留该批来源的整理进度。项目不存在、类型不符或删除的记忆不属于该项目时返回 `404 not_found`。
- 这层记忆由 Dream 生成（§8.3）。用户编写的项目指令通过 `PATCH /v1/projects/{id}` 单独维护。

---

## 7. L2 Chats & Non-Destructive Session Tree

### 7.1 Chat CRUD (`/v1/chats`)

- **`GET /v1/chats`** → `200 OK`，返回 `{ "chats": [ Chat, ... ], "next_after_id": "..." }`。
  - `project_id` 限定一个 Chat 项目。`unassigned=true` 只返回未分组聊天，同时传这两项会返回 `400 invalid_argument`。省略两项时查询所有普通聊天。默认 `include_archived=false`。临时聊天始终不进入列表。
  - `limit` 默认 100，最小为 1。先列未归档项，组内按 `pinned`、`last_message_at_ms`、`id` 降序排列。筛选条件保持不变，将 `next_after_id` 原样传给下一页的 `after_id`，直到返回 `null`。各页独立读取，游标已删除或不再符合条件时返回 `400 invalid_argument`，从第一页刷新。
  - 当前协议始终返回 `next_after_id` 字段，尾页为 `null`。缺字段的旧服务可能忽略 `unassigned`，客户端仅在首页本地筛选未分组聊天，不为其构造游标。
  - `compact=true` 用于侧栏，省略 `memory_snapshot_json` 并将 `metadata` 置为 `{}`。读取完整详情使用 `GET /v1/chats/{id}`。
- **`POST /v1/chats`** -> `201 Created`: `{ "chat": Chat }`
  - 最小请求为 `{ "title_locked": false, "pinned": false }`。可选 `id`、`project_id`、`title`、`reasoning_effort`、`temporary`、`reference_memory` 和 `do_not_remember`。普通聊天只能关联 Chat 项目。
  - 未提供标题时，普通会话返回「新对话」，临时会话返回「临时聊天」。启动时为未锁定、非导入的历史占位标题补名，按当前分支可见的用户消息取材，保留原有时间、顺序和元数据。
  - 普通聊天默认 `temporary=false`、`reference_memory=true`、`do_not_remember=false`。`reference_memory` 控制读取个人记忆和 Chat 项目记忆，`do_not_remember=true` 将该会话排除在个人和项目 Dream 整理范围外，历史仍保留。
  - 创建临时聊天可传 `{"title_locked":false,"pinned":false,"temporary":true}`。服务强制 `do_not_remember=true`，`reference_memory` 默认 `false`。指定 `reference_memory=true` 可只读参考已有个人记忆，服务按需生成快照，不在会话中保存快照副本。新分配的临时聊天 ID 使用 `chat_tmp_` 前缀，普通聊天不能占用此命名空间。仍可传自定义 ID，临时 ID 在同一守护进程内不能转作普通会话。与已有会话冲突时请使用新的 ID。
  - Clients may omit the legacy `execution_tier` field. The daemon normalizes it to `"standard"` on Chat creation. The desktop still sends that value for compatibility with older daemons. Historical Chat responses may retain other values. This field has no effect on Chat turns or Work dispatch (§9.1).
- **`GET /v1/chats/{id}`** -> `200 OK`: `{ "chat": Chat }`
- **`POST /v1/chats/{id}/fork`** -> `201 Created`: `{ "chat": Chat }`
  - 从源会话活跃分支末尾（`active_leaf_node_id`）复制为新会话，保留 `project_id`，重映射 `id` / `parent_id` / `branch_id` / `active_leaf_node_id`，跳过 `chat_turns`，清空 `external_source` 与 `external_id`，拷贝节点置 `dream_state = 'skipped'`（避免触发项目 Dream 入队）。
  - 同步克隆会话画布及该活跃分支谱系上的 `openui_documents` 与对应 `artifact_refs`（含 `owner_kind = 'openui_document'` 与 `'chat_node'`），并维护 `search_fts`。
  - 临时会话允许分叉至新的隔离内存库临时会话（`chat_tmp_*`），不写入持久库 `openo1.db`，并登记克隆后的临时 `openui_documents` 引用。
- **`PATCH /v1/chats/{id}`** → `200 OK`，返回 `{ "chat": Chat }`。`title_locked=true` 可阻止 Dream 改写标题。用 merge-patch（§2.5）提交 `{"project_id":null}` 可移出项目并保留会话思考强度。
  - 只在首条消息前选择是否参考记忆。发送首条消息后，即使撤回到空分支，改变 `reference_memory` 也返回 `400 invalid_argument`。`temporary` 创建后不可更改。临时聊天不能加入项目或将 `do_not_remember` 设为 `false`。
- **`DELETE /v1/chats/{id}`** -> `200 OK`: `{ "deleted": true, "id": "..." }`
  - 每个临时聊天使用独立的 SQLite 内存库，不写入持久库、WAL、历史列表、全文索引、审批表或事件表。桌面结束时请求删除，服务先停止当前回合，再释放连接和整棵会话树，清除相关幂等回执（§2.4）。守护进程退出时所有内存会话失效，启动清理仅用于兼容旧版残留。单独断开 HTTP 连接不会触发删除，第三方客户端应在结束时显式删除。此约定不涵盖操作系统换页、转储、用户主动保存的文件或外部服务留存。

### 7.2 Tree, Outline & Virtualized Node Window

- **`GET /v1/chats/{id}/tree`** (query `?include_reverted=false`) returns `{ chat_id, active_branch_id, active_leaf_node_id?, branches, nodes, streaming_turn_id, streaming_turn_start_seq }`. The daemon adds `streaming_turn_id` to the stored tree. A nonempty string identifies the currently streaming Chat turn. It is `null` outside that phase, including during turn preparation and cleanup. Older daemons may omit it. It cannot identify a pending request or grant permission to send. The optional `streaming_turn_start_seq` is read with the turn ID under one lock. Only a confirmed `turn_started` supplies a positive sequence. It is null while publication is pending, on failure, or without an active turn. If it exceeds the recovery target, wait for the queued start before binding deltas. Never infer ownership of an anonymous tail from a newer snapshot or a missing sequence.
- **`GET /v1/chats/{id}/outline`** accepts an optional `branch_id` and returns `{ "chat_id": "...", "items": [ ChatOutlineItem, ... ] }`. Items contain short previews for navigation.
- **`GET /v1/chats/{id}/nodes`** returns `{ chat_id, branch_id, nodes, total_in_lineage, has_more_before, has_more_after }`. The default `limit` is 30, clamped to 1–200. Use at most one unsigned 32-bit depth cursor. For example, `?branch_id=br_01&before_depth=60&limit=30` returns the nearest older nodes with depth strictly below 60. `?branch_id=br_01&after_depth=60&limit=30` returns the nearest newer nodes strictly above 60. Both cursors together produce `400 invalid_argument`. Omit both for the latest page. Depth zero is a valid boundary. Nodes are ordered from oldest to newest.

Omit `branch_id` to read the active branch. During recovery, read the tree first and pass its `active_branch_id` explicitly to both subsequent reads. An ancestor may belong to another branch. Check the parent chain, IDs, depths and leaf before accepting a page. The tree, live turn ID, outline and window have no common `as_of_seq`. Retry inconsistent reads as a group (§10.3).

### 7.3 Sending Messages & Interrupting

- **`POST /v1/chats/{id}/messages`** (supports `Idempotency-Key`) -> **`202 Accepted`** (user node persisted immediately; assistant turn streams over `GET /v1/events`):
  - Request body (`SendMessageRequest`):
    ```json
    {
      "content": "请核对图片尺寸并按备注修改第二段",
      "expected_branch_id": "br_01",
      "attachments": ["art_431ced6916a2a21a156e38701afe55bbd7f88969fbbfc56d7fe099d47f265460"],
      "annotations": [
        {
          "id": "ann_1",
          "target_node_id": "node_prev",
          "quote": "第二段结论",
          "note": "补充图片宽高"
        }
      ],
      "reasoning_effort": "medium",
      "refresh_memory_snapshot": false
    }
    ```
  - Send `content` as a string. At least one of trimmed text, attachments or annotations must be nonempty. The daemon returns `400 invalid_argument` when all three are empty.
  - `annotations` 是有序的 `InlineAnnotation` 列表。每项含 `id`、`target_node_id`、`quote` 和 `note`。选中时的原文保存在 `quote`，纯引用时 `note` 为空。可选 `reply: true` 表示直接回复该段，省略时按普通引用或批注处理。可选 `start_offset`、`end_offset` 为原文中的 UTF-8 字节半开区间，无法可靠定位时省略。`source_file` 是展示用文件名或项目相对路径，`source_line` 从 1 开始。文件版本、会话、任务或终端来源只用于定位，不能据此打开路径或取得访问权。
  - 模型接收用户正文及按顺序编码的引用快照。每项只包含 `quote`、`note` 以及可选的 `reply`、`source_file`、`source_line`、`source`。终端的公开来源为 `local_terminal` 或 `agent_command`。不发送批注 ID、目标节点或缓冲区标识及偏移。桌面选择文件片段后会移除目标草稿中同一文件的全文附件。服务仍会按下述规则展开用户另行提交的附件。
  - `attachments` 传工件 ID 数组。上传的图片在节点中表示为 `image_artifact`，其他文件为 `file_artifact`，含 `artifact_id`、`mime_type` 以及可选 `name`、`byte_len`。工件不存在时返回 `404 not_found`。
  - 普通聊天只为当前用户节点显式附加的 `kind="upload"`、MIME 为 `text/*` 的文件展开正文。按 ID 去重，校验长度、SHA-256 和 UTF-8 后，将文件 ID、名称和正文作为参考数据送入当轮请求。校验失败会中止本轮。历史附件不逐轮重新展开，其他文件的引用不代表已提取正文。
  - 桌面临时聊天仅将文本附件的名称和正文作为参考数据附在 `content`，不上传为持久工件，也不进入资料库。临时回合不会自动展开 `file_artifact`。通过 `/v1/artifacts` 单独上传的文件独立保存，删除聊天不会一并删除它们。
  - 助手回复落盘时，`chat_nodes.metadata.thinking_ms` 记录本回合从开始调用模型到完成返回的单调时钟耗时（毫秒整数），用于消息上方显示「已思考 xxx」。该字段仅为标量耗时元数据，不含任何推理原文；后台 `work_report` 节点不写入该字段。
  - Chat 回合与 Work 共享 `desktop-display.json` 设备级文件读写权限偏好（`work_fixed_permission_tier` → `work_permission_tier` → 默认 `full_access`），开放 `read_file`、`list_dir`、`grep_files`、`apply_patch`、`update_plan` 工具并继续尊重 `restricted` / `read_only` 与 `/plan` 只读约束；不开放 `shell`、`browser`、`computer_use`。偏好文件存在但 JSON 损坏时 fail-closed 报错终止回合，不静默提权。后台 `work_report` 维持严格只读。
  - The desktop sends the draft's `expected_branch_id`. Older callers may omit it. A stale branch returns `409 chat_branch_changed` before provider lookup, even when the current branch would return `503 provider_not_configured`. The append transaction checks both the branch and leaf observed by the daemon during preparation. A changed head also returns `409 chat_branch_changed`. Keep the original draft and refresh the tree. Never redirect or resend it automatically.
  - 同一 Chat 只能同时运行一个回合，冲突可返回 `409 busy`。显式 `reasoning_effort` 与用户节点在同一事务中写入会话。省略时依次沿用会话、实际角色绑定和模型默认值。用 `application/merge-patch+json` 向会话提交 `{"reasoning_effort":null}` 可清空会话默认值，传 `"none"` 则明确关闭思考（§4.5.1）。Chat 更新、发送、重试与分叉均不传 `execution_tier` 或 `model_override`。
  - 仅在本次写入为未命名的普通会话生成初始标题时，回执携带 `chat_title`。服务使用用户正文、批注或附件名称在本机命名，与消息在同一事务中提交。命令前缀、附件正文、选区原文和终端输出不参与命名。无需额外模型请求。临时聊天、已锁定、已有自定义标题或外部导入的会话不触发此操作。旧客户端可忽略此字段，客户端不得用缺少此字段的回执清空已有标题。
  - Response `202 Accepted` (`SendMessageResponse`):
    ```json
    {
      "chat_id": "chat_01",
      "turn_id": "turn_01",
      "user_node": {
        "id": "node_03", "chat_id": "chat_01", "parent_id": "node_prev",
        "branch_id": "br_01", "branch_role": "active", "visibility": "visible",
        "dream_state": "pending", "depth": 2, "seq": 3, "role": "user",
        "content_text": "请核对图片尺寸并按备注修改第二段",
        "preview_text": "请核对图片尺寸并按备注修改第二段",
        "attachments": [{
          "type": "image_artifact",
          "artifact_id": "art_431ced6916a2a21a156e38701afe55bbd7f88969fbbfc56d7fe099d47f265460",
          "mime_type": "image/png", "width": 1, "height": 1, "detail": "auto"
        }],
        "annotations": [{
          "id": "ann_1", "target_node_id": "node_prev",
          "quote": "第二段结论", "note": "补充图片宽高"
        }],
        "reactions": [], "tool_calls": [], "metadata": {},
        "created_at_ms": 1765965601000
      },
      "memory_snapshot_version": 3
    }
    ```
- **`POST /v1/chats/{id}/turns/{turn_id}/interrupt`** 用于桌面停止操作。返回 `200 OK` 和 `{"chat_id":"chat_01","turn_id":"turn_01","interrupted":true}`。仅当两个 ID 都匹配活动回合时发出取消信号并解除该回合的审批。已结束或过期的回合返回 `interrupted:false`。以终态事件和持久节点判断最终结果。
- **`POST /v1/chats/{id}/interrupt`** 保留为兼容接口，针对接收请求时的当前回合。返回 `{"chat_id":"chat_01","interrupted":true}` 或 `interrupted:false`。不要重放延迟请求。

Chat 每轮重新加载当前项目的 `instructions` 和允许参考的项目记忆。项目指令独立于 `reference_memory`，项目记忆仅作为上下文，两者均不写入锁定的个人快照。Chat 始终挂载精简的第一级 Zone 0 核心系统提示词与 `CHAT_TOOLS_TIER1_PROMPT`；当本会话 Zone 1 记忆快照非空时额外保留 `CHAT_MEMORY_GUARDRAIL_SHORT`（禁用记忆元话术/只归因用户陈述），记忆快照为空时省略该记忆护栏。可变 `skill_index` 与 `Zone 1`、`project` 均后置于固定 Zone 0 前缀之后。

工具定义采用 **方案 B（append-only 两级按需工具目录）**：Chat 第一级默认仅挂载 4 个常驻工具 `{web_search, web_fetch, loop, request_tools}`；其余工具按 `workspace`、`attachments`、`memory`、`work`、`ui_panel`、`skills`、`meta`（含 `ask_user`、`read_tool_output`）归入二级目录，调用 `request_tools({ list?, groups?, names? })` 后按组单调追加至 `req.tools` 并随 `role: "tool"` 回执返回细则（不改写 Zone 0 `instructions`）。当轮携带附件时零 RTT 自动挂载 `read_attachment`；发生截断并写入归档句柄时零 RTT 自动挂载 `read_tool_output`。`request_tools` 严格受策略与 `/plan` 模式约束（已纳入 `permits_intent_tool` 白名单），冷启动时依据分支历史恢复（优先解析配对 `request_tools` 回执的已激活清单以免 `/plan` 下未激活的写工具泄漏）。`openo1.cache_telemetry` 同步拆分 `active_tool_schema_tokens` / `total_tool_schema_tokens` 与 `active_tools_count` / `total_tools_count`。Work 端保留高频工程/执行工具集，不套用四工具一级表。

Chat 常驻工具，后台汇报给用户回合让出执行权。单次交互默认不限制模型往返次数、累计工具次数、累计 Token 或整项时长。模型上下文、单次输出配置、工具权限及审批仍生效。空答、只有思考、截断、流内错误及格式不完整的工具批次都不能产生成功终态。错误响应中的调用整批不执行。之前已执行的工具不会因此自动回滚。

附件工具的 `tool_call_end` 事件与 Chat 节点 `tool_calls[]` 可带 `display_meta`。字段只来自工具回执。缺少有效 `ref_id` 时省略整个投影，客户端只能统计调用次数。下表各可选值仅在回执提供时出现。

| 工具 | 字段 | 使用规则 |
| --- | --- | --- |
| `read_attachment`、`write_attachment` | `ref_id`，可选 `name`、`byte_len` | 按引用 ID 区分对象。文件名仅保留末段，按 UTF-8 边界截到 240 字节以内并过滤控制字符。投影不包含文件正文和本地路径。 |
| `read_attachment` | `byte_offset`、`next_byte_offset` | 以字节计，起点包含，终点排除。偏移 0 到 16 对应界面显示的 0–15 B。 |
| `write_attachment` | `changed` | 布尔值表示内容是否发生变化。缺字段时不推断。 |

新完成的助手节点在 `tool_calls` 中记录 `call_id`、`tool_name`、`success`、`duration_ms`、`arguments_preview`（脱敏且截断至 320 字节，`apply_patch` 固定为 `"apply_patch"`）、`output_preview`、`truncated`、`tool_scope`、可选的 `raw_artifact_ref`，以及面向检索/抓取工具的精简 `display_meta`（`web_search` 投影 `provider`/`queries`/`per_query`/`duplicate_urls_removed`/`result_count`/最多 12 条无摘要 `items`；`web_fetch` 投影清洗后 `url`/`domain`/`title`/`status_code`/`raw_body_bytes`/`singleflight_hit`，仅保留长度 ≤ 1024 字节且完整的 `http`/`https` URL）。当单轮同时包含多步正文与工具调用时，`content_text` 按时间顺序拼接各步已接受的可读正文（仅在 `on_accepted_step_text` 记录，排除未采纳的 `/goal` 草稿；以 `\n\n` 分隔，各步 OpenUI 围栏均提取入 `openui_documents`），并在 `metadata.timeline` 中写入零重复描述符：`[{ "k": "text", "r": "note"?, "s": utf8_start, "e": utf8_end }, { "k": "openui", "i": doc_index }, { "k": "tools", "s": tool_start, "e": tool_end }]`（保留 `"k": "text"` 向后兼容，工具批次前短平非结构化过程文本标记 `"r": "note"`，未知 `"r"` 视作正文；模型上下文回放、`search_fts` 与个人/项目 `dream_sources` 均跳过 `"r": "note"`，纯备注节点写入 `dream_state = 'skipped'`，编辑节点 `edit_node` 会移除陈旧的 `metadata.timeline`）。`tool_scope` 由服务端根据项目 ID、创建时间、工作区模式、目录配置和能力策略生成，无项目时为空字符串。旧记录可缺少这些新增字段。搜索默认优先级链为：DB 绑定 `role="search"` 的已启用搜索源 → DB 其他已启用搜索源 → 环境变量有 Key / 自托管源（`TAVILY_API_KEY` → `BRAVE_API_KEY` → `EXA_API_KEY` → `SEARXNG_BASE_URL` → `KEENABLE_API_KEY`）→ 零 Key 公共默认链 **`Keenable Public → Exa Hosted MCP → DuckDuckGoHtml`**（受 `search_allow_public_fallback` 设置开关控制，默认开启；Keenable Public 与 Exa Hosted MCP 均无 ZDR 保证，会按 IP 记录与限流查询词）。`SearxngSearchProvider` 透传 `extra_headers`，`GenericHttp` 大小写不敏感检查 `Authorization`/`x-api-key`/`api-key`/`x-subscription-token`，全部搜索源均复用 `SsrfGuard` + DNS 钉扎与有界读取；`DuckDuckGoHtmlProvider` 拦截非 `2xx`、`202` 挑战页、反爬 HTML 及空截断响应并返回错误；`FallbackSearchProvider` 附 `fallback_attempts` 并按 `(provider, endpoint, key_fingerprint)` 维护跨 `reload()` 的 `429` 冷却熔断。`web_search` 批内按规范化 URL 去重并剥离追踪参数，`metadata.provider` 写实际命中源（混用时附 `providers_used`）。`WorkHistoryKind::AgentMessage` 支持可选 `"r": "note" | "milestone"` 字段。

模型工具 `read_tool_output` 仅接受 `node_id`、从零开始的 `index` 与可选的 `start_byte`。当前回合可使用截断提示里的临时节点标识，成功保存后沿用该标识。续读将上一页的 `next_byte` 作为 UTF-8 字节偏移传回。每页核对当前回合或可见祖先、项目和权限，从磁盘读取后再核对回执。不接受任意工件 ID。缺少可验证的 `tool_scope` 或原文引用时最多返回已有预览。

项目或策略变化后不复用其他范围的上下文缓存和会话审批。冷启动重建模型输入时跳过范围不匹配的回执预览。`read_tool_output`、`memory_recall`、`save_explicit_memory`、`inspect_work`、`set_work_permission` 和 `ask_user` 不重复归档结果，不能用它们的旧回执递归续读。历史节点与审计记录仍保留。

若消息已接收，但准备本轮请求时无法加载关联项目或解析权限，服务保留用户节点，正常发出 `turn_started`，报告错误并以 `turn_aborted` 结束。此时不调用模型或工具，不保存助手节点，也不回退到无项目策略。用户取消时按中断处理。

#### Reconciling a Chat reply

A `202` confirms the user node. SSE can deliver `turn_started` or even a terminal event before the HTTP response arrives. Correlate the Chat, branch and `turn_id`. Only clear unchanged parts of the submitted draft. A late receipt cannot restart a finished turn.

For a Chat turn (Chat scope without a Work ID), `agent_message_delta` and `agent_message` may include intermediate tool steps. Keep those in the live view. The daemon publishes `turn_complete` **after** committing the nonempty final assistant node, followed by `chat_node_updated` for that node. Refresh the window and match the assistant node's `metadata.turn_id` before replacing the live reply. A matching node already in the window must appear only once.

On `turn_aborted` with `reason="goal_blocked"` or `"goal_stalled"`, fetch the assistant node with the matching `metadata.turn_id`. It contains the stop reason and `metadata.completed=false` (§7.6). Other aborts do not commit an assistant reply. Interruption, a failed turn, an empty final answer or a failed append must never promote an intermediate tool-step message to an assistant node. The accepted user node remains. Reconcile against the tree after a gap, discard mismatched live state and mark missing reasoning as incomplete. The history API cannot supply lost reasoning deltas (§10.3).

### 7.4 Non-Destructive Tree Mutations (Explicit `side_effects`, Never Silent Rollback)

These operations preserve node history. Edit, branch, revert and branch activation request interruption of the current Chat turn before changing the tree. Running Works and linked `L-A2` memories require separate explicit opt-ins on edit or revert. Read the returned `side_effects`, `cancelled_work_ids` and `reverted_memory_ids` to distinguish linked items from applied changes.

编辑与撤回支持可选的字符串数组 `cancel_work_ids`。服务端以本次树操作返回的 `side_effects.linked_active_work_ids` 为范围，按下表选择任务。取消结果以 `cancelled_work_ids` 为准。撤销撤回不重新启动任何任务。

| `cancel_work_ids` | `cancel_running_works` | 取消范围 |
| --- | --- | --- |
| 省略 | 省略或 `false` | 不取消 |
| 省略 | `true` | 兼容旧调用，取消全部关联活跃任务 |
| 数组 | 任意合法值 | 仅取消数组与关联活跃任务的交集。忽略重复和无关 ID，空数组不取消 |
| `null` 或类型不符 | 任意 | 拒绝请求，不执行树操作 |

桌面普通操作传 `"cancel_running_works": false` 并省略数组。用户明确选择取消时，先核对 `health.chat_cancel_work_ids`，再传 `{"cancel_running_works": false, "cancel_work_ids": ["work_01"]}`。旧服务即使忽略数组也不会扩大取消范围。`revert_turn_l_a2` 仍为独立选择。

Editing, branching from or reverting a hidden node returns `409 conflict` with `details.entity = "chat_node"`. Read the current tree again. A successful edit or branch can omit `turn_id` even with `regenerate: true` if no assistant turn started. Preserve the new branch in that case.

- **`POST /v1/chats/{id}/nodes/{node_id}/edit`** (creates sibling branch, marks superseded branch `superseded`):
  - For `attachments` and `annotations`, omission or `null` keeps the original value. An empty array clears the field.
  - Body (`EditNodeRequest`):
    ```json
    {
      "content": "Edited user message",
      "attachments": null,
      "annotations": null,
      "cancel_running_works": false,
      "revert_turn_l_a2": false,
      "regenerate": true
    }
    ```
  - Response `200 OK` (`ChatNodeMutationResult`):
    ```json
    {
      "outcome": {
        "node": {
          "id": "node_05", "chat_id": "chat_02", "parent_id": "node_02",
          "branch_id": "br_02", "branch_role": "active", "visibility": "visible",
          "dream_state": "pending", "depth": 2, "seq": 5, "role": "user",
          "content_text": "Edited user message", "preview_text": "Edited user message",
          "attachments": [], "annotations": [], "reactions": [], "tool_calls": [],
          "metadata": {}, "created_at_ms": 1765965602000
        },
        "new_branch_id": "br_02",
        "side_effects": {
          "affected_node_ids": ["node_03", "node_04"],
          "linked_work_ids": ["work_01"],
          "linked_active_work_ids": ["work_01"],
          "linked_la2_memory_ids": []
        }
      },
      "cancelled_work_ids": [],
      "reverted_memory_ids": [],
      "turn_id": "turn_..."
    }
    ```
- **`POST /v1/chats/{id}/nodes/{node_id}/branch`** (forks a parallel `active` universe from `node_id`):
  - Body (`BranchNodeRequest`): `{ "content": "...", "attachments": [], "annotations": [], "regenerate": true }`
  - Response `200 OK`: `ChatNodeMutationResult`.
- **`POST /v1/chats/{id}/nodes/{node_id}/revert`** (soft-marks target and descendants `visibility = "reverted"` with `revert_group_id`):
  - Body (`RevertNodeRequest`, optional): `{ "cancel_running_works": false, "revert_turn_l_a2": false }`
  - Response `200 OK` (`ChatRevertResult`):
    ```json
    {
      "outcome": {
        "revert_group_id": "rev_...",
        "reverted_count": 2,
        "new_active_leaf_node_id": "node_prev",
        "side_effects": {
          "affected_node_ids": ["node_03", "node_04"],
          "linked_work_ids": ["work_01"],
          "linked_active_work_ids": ["work_01"],
          "linked_la2_memory_ids": []
        }
      },
      "cancelled_work_ids": [],
      "reverted_memory_ids": []
    }
    ```
- **`POST /v1/chats/{id}/reverts/{group_id}/undo`** -> `200 OK` (`UndoRevertResult`): `{ "chat_id": "...", "revert_group_id": "...", "restored_count": 2 }`
  - Keep each returned group ID with its Chat. Reverting a parent preserves already hidden descendants in their original groups. Restore the parent group first. Restoring its child first returns `409 conflict` with `details.entity = "revert_group"`. An unknown or already restored group returns `404 not_found`. Undo restores nodes in that group only.
- **`POST /v1/chats/{id}/branches/{branch_id}/activate`** -> `200 OK`: `{ "chat": Chat }`

### 7.5 Emoji Reactions, Memory Snapshot Refresh, Typing State & Subagent Work Inbox

- **`POST /v1/chats/{id}/nodes/{node_id}/reactions`**
  - Body: `{ "emoji": "👍", "actor": "user" }` (`actor` defaults to `"user"`).
  - Response `200 OK`: `{ "chat_id": "...", "node_id": "...", "reactions": [ NodeReaction, ... ] }`
- **`DELETE /v1/chats/{id}/nodes/{node_id}/reactions?emoji=...&actor=user`** (also accepts optional JSON body `{ "emoji", "actor" }` if query params omitted)
  - Response `200 OK`: `{ "chat_id": "...", "node_id": "...", "reactions": [ NodeReaction, ... ] }`
- **`POST /v1/chats/{id}/memory-snapshot/refresh`** 刷新普通聊天锁定的个人记忆快照。关闭参考记忆时返回空快照。允许参考记忆的临时聊天只返回本次生成的快照。
  - Response `200 OK`: `{ "chat_id": "...", "snapshot": Zone1Snapshot }`
- **`PUT /v1/chats/{id}/typing`** 设置当前会话的输入状态。每次 `true` 将租期续至 30 秒后，取消尚未提交的后台综合。显式 `false` 或过期后重新检查未读通知。收到前台消息时先处理用户回合，再重新检查通知。
  - Body: `{ "typing": true | false }`
  - Response `200 OK`: `{ "chat_id": "...", "typing": bool }` (`404` if chat does not exist).
- **`GET /v1/chats/{id}/work-notifications`** 支持 `status=unread|delivered|acknowledged|dismissed`、`branch_id`、`order=asc|desc`、`before_id` 和 `limit`。默认按创建时间和 ID 升序排列，默认每页 50 条，单页范围 1 至 200 条。保持查询范围及顺序不变，把响应中的 `next_before_id` 原样作为下一页的 `before_id`，直到返回 `null`。
  - 响应包括 `chat_id`、`branch_id`、`notifications` 和 `next_before_id`。不传分支时返回会话总收件箱。传分支时只显示派发时的父会话项目仍与当前 Chat 项目一致，且派发节点位于该分支可见祖先链的任务。无项目与无项目匹配。没有节点的旧任务先检查通知保留的来源，确无来源时在会话内共享。Work 自身的项目归属独立（§9.1）。
  - 主动汇报跳过 `silent_inbox`，可连续调用只读 `inspect_work` 核对本批任务，不会派发、纠偏、取消或申请审批。汇报使用独立历史，未提交的综合不发出交互流。合成失败保留原始摘要。写入助手节点和确认通知同事务提交，并复核分支、叶子、项目及来源状态。节点 `metadata` 包含 `source="work_report"`、`work_ids`、`synthesized`、成功核对次数 `inspection_calls` 和总尝试次数 `tool_attempts`。
  - 日常 Chat 的 `inspect_work`、`set_work_permission`、`steer_work` 和 `cancel_work` 每次核对会话、项目与当前分支可见来源。查询列表用 `next_offset` 续页，单项详情用 `next_byte` 作为 `start_byte` 并带回 `snapshot`。任务变化时从头读取。详情包含状态、纠偏统计、变更路径及可核验的回执，不提供内部执行历史。权限字段和调权范围见 §9.1.1。

### 7.6 Chat 与 Work 的 `/plan` 和 `/goal`

命令直接写在本轮 Chat 的 `content` 或新建 Work 的 `prompt` 开头，例如 `{"content":"/plan 梳理迁移步骤"}`。命令区分大小写，后接空白和任务正文。识别时忽略前导空白。`/planning`、`/goal.txt`、正文中的引用均不会触发命令。桌面先检查任务正文，再拼接附件和引用。Chat 新发送、触发重新生成的用户消息编辑和分叉、新建 Work 只传命令或其后只有空白时返回 `400 invalid_argument`。Chat 按当前用户节点识别，Work 续跑按原始 `prompt` 恢复。工具输出、历史记录、`/inject` 和续跑补充说明均不能切换模式。

- **`/plan` 只做计划**。模型可以读取授权范围内的信息、提问、展示结果和更新计划。运行时在工具清单与实际调用时都限制写入、命令、派发、调权和记忆修改。Work 将本次模式切为 `standard`，`permission_tier` 和 `max_permission_tier` 均为 `read_only`，关闭 Shell。同时指定 `workflow_json`、`boost_route` 或显式 `execution_tier="swarm"` 返回 `400 invalid_argument`。省略档位时，即使偏好为 Swarm，本次仍使用只读 Standard，不改写偏好。本次计划可以保留未执行的步骤。执行计划须另发普通指令。
- **`/goal` 持续执行**。保留本次选择的 Work 档位和权限。单步任务可以直接回答。多步任务通过 `update_plan` 提交非空 `plan` 数组，每项含非空的 `step` 和 `status`。同一批调用只能提交一次计划。普通状态为 `pending`、`in_progress`、`completed`，最多一项正在处理。只有已成功接收的计划影响完成判断。
- 只要计划仍有未完成步骤，运行时会拦下提前结束的回答并提示模型继续。该回答不进入对话历史，也不作为答复增量发送。提醒后仍没有可核验进展时以 `goal_stalled` 结束，保留当前待办。此机制独立于调用次数和 Token 额度。
- 外部依赖阻塞且没有其他可推进工作时，`/goal` 允许 `{"plan":[{"step":"核对账目","status":"blocked"}],"explanation":"缺少十二月账单，请补充该月记录。"}`。必须提供非空 `explanation`，此时不能同时标记 `in_progress`。服务以 `goal_blocked` 结束，保留步骤和原因。其他模式不接受 `blocked`。
- 两种停止均发出 `turn_aborted`。Chat 保存带有 `metadata.completed=false` 和 `metadata.abort_reason` 的助手节点。Work 读取 `phase`、`summary` 和 `result.abort_reason`。有可用最终检查点时通常进入 `paused`，可显式续跑。没有可用检查点时可能为 `failed`。工作区审阅要求优先，最终状态以任务详情为准。

### 7.7 用户问题（`/v1/questions`）

交互式 Chat 和 Work 可用 `ask_user` 等待用户决策。嵌套子任务、核验者和对抗审查者不提供此工具或 `show_in_panel`。每次调用提供一个非空问题和至少两个选项，选项含简短的 `label` 与详细的 `description`，去除首尾空白后标签不得为空或重复。问题只在本次调用等待期间存在。中断 Chat、取消 Work、变更 Work 权限、调用结束或服务重启后，旧问题失效。等待用户答复或审批时，暂停对应专员的空闲计时。问题不计入 `pending_approvals`，回答或跳过都不授予工具权限。

- **`GET /v1/questions`** → `200 OK`。返回当前实例的全部待答问题，按 `created_at_ms`、`id` 升序排列。无待答问题时返回 `{"questions":[]}`。独立 Work 的 `chat_id` 可为 `null`，子任务可同时包含父 Chat 和 Work 的 ID。

  ```json
  {
    "questions": [{
      "id": "question_0123456789abcdef0123456789abcdef",
      "chat_id": "chat_01",
      "work_id": null,
      "question": "需要哪种导出格式？",
      "options": [
        {"label": "CSV", "description": "用于表格分析"},
        {"label": "JSON", "description": "保留嵌套结构"}
      ],
      "created_at_ms": 1765965601000
    }]
  }
  ```

- **`POST /v1/questions/{id}/answer`** → `200 OK`，返回 `{"ok":true}`。一次只提交一种答案。选择 `{"option_index":1}` 使用从零开始的索引，模型收到索引、标签和说明。自定义回答 `{"text":"请导出为 TSV"}` 去除首尾空白。跳过使用 `{"dismiss":true}`，模型收到 `dismissed=true` 和不得推定同意或重复追问的提示。
- 越界索引、空白文本或同时提交多种答案返回 `400 invalid_argument`，原问题仍可回答。未知字段或类型错误按请求解析错误处理。每个问题只接受一次回答。新请求遇到已答、已取消或不存在的问题返回 `409 question_closed`。相同幂等键和内容仍可命中之前的成功回执（§2.4）。
- 收到 `questions_changed` 时重新读取列表。事件的 `pending` 是发布时的全局数量提示，不能据此删除具体问题。首次连接、重连、事件缺口或提交结果不明时同样刷新，以问题 ID 和服务实例核对尚未提交的回答。

### 7.8 右栏展示（`show_in_panel`）

模型用 `show_in_panel` 提交标题 `title`、类型 `kind` 和唯一匹配的内容字段。服务发出 `panel_requested` 事件（§10.3）。工具成功只表示已提交展示请求，无需客户端回传展示确认。

| `kind` | 模型提供的内容 | 事件中的 `content` |
| --- | --- | --- |
| `text` | 非空文本、代码或草稿 | `{"kind":"text","text":"正文"}` |
| `html` | 非空的自包含离线网页源码 | `{"kind":"html","html":"<!doctype html><p>预览</p>"}` |
| `file` | Work 工作区内可读普通文件的 `path`，建议使用相对路径 | `{"kind":"file","path":"C:\\Projects\\OpenO1\\note.md"}` |
| `openui` | 声明式 OpenUI Lang `source`（可选 `doc_id`、`surface`、`library`） | `{"kind":"openui","doc_id":"ouid_...","title":"...","surface":"canvas","library":"openo1-core","mode":"read_only","revision":1}` |

### 7.9 OpenUI Lang 受控原生 UI（`/v1/openui/*`，Schema v14）

- **双轨存储与隔离**：`chat_nodes.content_text` 仅存人类可读散文/摘要；纯 OpenUI 且散文为空的节点写入 `dream_state = 'skipped'`。DSL 源码、`$state` JSON、查询缓存与 `revision` 存入独立表 `openui_documents`；临时聊天随私有内存 SQLite 连接一同运行 `v14` 迁移，不落盘主库。
- **历史回放与前缀缓存**：`chat_node_to_response_item` / `chat_node_into_response_item`、标题、预览和 FTS5 写入前统一调用 `strip_protocol_markers()` 剥离残余围栏与 `]]>openui:*` 段。`ui_load_schema`（`archive_output=false`）挂于 `register_turn_tools`，不向常驻系统提示词注入内容。
- **安全约束**：默认 `read_only` profile 禁止 `Mutation(...)`、`@Run(...)` 与非常量 `Query` 工具名；`UiToolRegistry` 显式白名单拒绝 `shell`/`exec_command`/`shell_command`/`apply_patch`/`browser`/`computer_use`；`@OpenUrl` 与 `url` 校验强限 `http:`/`https:` 并拒绝 `openo1d` 回环端口；`Query` 绝不进入 LLM `tool_calls` 链。
- **端点清单**（全部挂载于 `security_and_idempotency_middleware`，`4 MiB` JSON 上限）：
  - `GET /v1/openui/library` → `{ library, mode: "read_only", allowed_tools }`
    - `BarChart`、`LineChart` 和 `AreaChart` 的可选 `series` 按展示顺序列出 `data` 中每行的字段名。未指定时默认使用 `label` 与 `value`。例如 `{"label":"周一","上午":12,"下午":-3}` 对应 `["上午","下午"]`。用 `null` 表示缺失，零表示实际数值。
  - `GET /v1/openui/documents?chat_id=&branch_id=&work_id=` → `{ documents }`。按会话、分支或任务列出时，每项与单文档读取一样返回 `revision`、`source_revision` 和 `state_revision`。
  - `GET /v1/openui/documents/{id}?chat_id=` → `{ document }`
  - `PATCH /v1/openui/documents/{id}/state`（`expected_revision` CAS）→ `{ document }`，发布 `open_ui_state_changed`
  - `POST /v1/openui/documents/{id}/events`（`@ToAssistant`，**强制 `Idempotency-Key`** + 校验节点仍在可见祖先链）→ `{ doc_id, chat_id, turn_id, user_node_id }`
  - `POST /v1/openui/query`（只读 `UiToolRegistry` 白名单）→ `{ doc_id, tool_name, data }`
  - `POST /v1/openui/documents/{id}/patch`（Canvas Edit Mode，**强制 `Idempotency-Key`** + `expected_revision` + 可选 `(component_id, expected_slice_hash)` CAS，PR #2048 BFS 保留 `$state` 原子合并）→ `{ document }`，发布 `open_ui_updated`

Chat 仅可直接提供文本或 HTML。Work 文件须通过工作区读取授权、路径和实际文件检查。事件传送规范化绝对路径，不含文件内容。客户端打开前再次核对任务、目录与路径。展示请求不能授权执行命令、跳转外部网址或覆盖已有文件。

桌面按 `scope.work_id` 优先、`scope.chat_id` 其次归属展示请求。当前对话的首项在编辑器空闲时自动打开。后台任务、待处理的后续请求和可能打断编辑或审批的请求先列为待查看。文本和 HTML 在新缓冲区打开，Windows 可预览 HTML。标题仅用作显示名。用户可以查看或忽略，子任务不会抢占父 Chat 的右栏。

---

## 8. Dual-Track 5-Layer Memory, Mesh, Thinking Threads & Dream

### 8.1 Personal Memories (`/v1/memories`)

Layers: `"L-A1"` | `"L-A2"` (Active track, never passively forgotten) and `"L-P1"` | `"L-P2"` | `"L-P3"` (Passive track, Dream consolidated).

开启参考记忆后，交互 Chat 的 `memory_recall` 可按 `refs` 或 `query` 读取个人记忆。关联 Work 项目的普通 Standard 用 `project_memory_recall` 查询本项目记忆，首屏优先锁定项和相关项。模型工具可按 `next_offset` 续页，长原文按 `next_byte` 返回的 UTF-8 字节位置续读。两种工具的作用域独立。个人记忆显式写入后，当前锁定的会话快照仍按既有刷新策略更新。

- **`GET /v1/memories`** (query `?layer=L-A1|L-A2|L-P1|L-P2|L-P3&status=active|superseded|deleted`) -> `200 OK`: `{ "memories": [ MemoryEntry, ... ] }` (ordered strictly by `(created_at_ms ASC, id ASC)` per layer for Prefix-Cache stability).
- **`POST /v1/memories`** -> `201 Created`: `{ "memory": MemoryEntry }` (body `CreateMemory`).
  - 用户侧禁止新建 `layer = "L-A2"`，提交返回 `400 invalid_argument`（`L-A2` 仅由对话运行时 `WriteActor::ChatRuntime` 写入）。
- **`GET /v1/memories/{id}`** (query `?include_chain=false`) -> `200 OK`: `{ "memory": MemoryEntry, "version_chain"?: [ MemoryEntry, ... ] }`.
- **`PATCH /v1/memories/{id}`** (Append-Only CAS update; body `UpdateMemoryPatch` with required `expected_version`):
  - 目标记录为 `L-A2` 时返回 `400 invalid_argument`（先查行判层，仅允许查看与删除）。
  - To unlock a memory, send only `{ "expected_version": 3, "user_locked": false }` using the current version. To clear both source fields, use merge-patch (§2.5) with `{ "expected_version": 3, "source_chat_id": null, "source_node_range": null }`.
  - On `200 OK`, `{ "memory": MemoryEntry }` contains the new active row. Its `id` changes, `previous_version_id` points to the edited row, and `version` increases by one. The `chain_id`, `anchor_handle` and `created_at_ms` stay the same. Replace the active entry by `chain_id`. Use the returned `id` in the next PATCH or DELETE URL and its `version` as the new `expected_version`.
  - On `409 cas_conflict`, preserve pending edits and refresh the active row before requesting a new confirmation. Never resubmit automatically with a newer version.
- **`DELETE /v1/memories/{id}`** (soft delete via Append-Only CAS; query `?expected_version=<u64>` or JSON body `{ "expected_version": <u64> }`):
  - Returns **`200 OK`** `{ "deleted": true, "id": "..." }`, or **`409 Conflict`** on CAS mismatch. `L-A2` 允许用户删除。
- **`POST /v1/memories/{id}/restore`** (restores a `superseded` or `deleted` historical version as the new active head of its `chain_id`):
  - 目标记录为非 `active` 的 `L-A2` 时返回 `400 invalid_argument`（防止变相修改/复活旧版本）；内部 `revert_turn_la2_memories` 仍可按需撤销当轮 `L-A2`。
  - Returns **`200 OK`** `{ "memory": MemoryEntry }`.
- **`POST /v1/memories/recall`** (sub-millisecond WAL Interactive-lane hybrid recall by direct `refs` + single CJK/code FTS5 index):
  - Body (`RecallRequest`): `{ "refs": ["mem:a2_..."], "query": "...", "entity_kinds": [], "scope_id": null, "layers": [], "limit": 12, "fallback_relaxed_or": true }`
  - Response `200 OK`: `{ "hits": [ RecallHit, ... ] }`

### 8.2 Memory Mesh & Thinking Threads

- **`GET /v1/memory-mesh`** (query `?limit=200`, optional `node_id`) -> `200 OK`: `{ "edges": [ MemoryMeshEdge, ... ] }`
- **`GET /v1/thinking-threads`** (query `?status=active|merged|archived`) -> `200 OK`: `{ "threads": [ ThinkingThread, ... ] }`
- **`POST /v1/thinking-threads`** -> `201 Created`: `{ "thread": ThinkingThread }`
  - Body (`CreateThinkingThread`): `{ "topic": "Agent Architecture", "slug"?: "agent-architecture", "summary_line"?: "", "user_locked"?: false }`
- **`PATCH /v1/thinking-threads/{id}`** uses `application/json` with one of two operations.
  - An ordinary edit requires `expected_version` and accepts `topic`, `summary_line`, `status` and `user_locked`. Clear the summary with `"summary_line": ""`. Null optional fields are ignored. Success returns `200 OK` with `{ "thread": ThinkingThread }`. A version mismatch returns `409 cas_conflict`.
  - To merge, send only `{ "merge_into_thread_id": "thd_target" }`. A non-null target selects the merge operation, which ignores ordinary edits and does not check `expected_version`. The response includes `merged: true`, `source_thread_id`, `target_thread_id` and `moved_entries`.
  - Also supports `PATCH /v1/thinking-threads` with `{ "id": "thd_...", ... }` for clients using the collection URL directly.
- **`GET /v1/thinking-threads/{id}/entries`** (query `?limit=200`) -> `200 OK`: `{ "thread_id": "...", "entries": [ ThinkingThreadEntry, ... ] }`

### 8.3 Dream Background Engine (`/v1/dream/*`)

Default policy **B1** (PRD §4.3): idle auto-trigger enabled (`idle_minutes: 10`, `min_pending_turns: 4`) + nightly window enabled + manual trigger, with daily token budget hard cap (`100_000` default) and silent operation (no intrusive morning popups).

个人 Dream 和 Chat 项目 Dream 独立记录进度，共用开关、调度、取消和每日预算。`daily_token_budget=0` 表示不设每日额度。两类整理交替处理，项目之间轮转。长消息可分段整理。升级时只登记符合条件的历史来源，迁移过程不调用模型。

项目 Dream 每批只处理一个 Chat 项目内可见、分支角色为 `active` 的用户和助手非空正文，来源的个人整理状态可为 `pending` 或 `digested`。排除临时聊天、禁止整理的聊天、个人记忆索引、其他项目、工具日志和原始推理。每条项目记忆必须引用本批来源，项目 ID 由服务确定。结果通过 §6.3 查询。

服务在调用模型前及写入事务中复核来源和版本。已撤回或禁止整理的来源不能用于新请求和图片备注，过期计划不能落库或推进进度。已发出的外部请求无法撤销。项目记忆有任一引用失效时停止展示和注入，例如聊天移出项目或来源被替换。删除来源节点会删除关联的项目记忆。

- **`GET /v1/dream/config`** -> `200 OK`: `{ "config": DreamConfig, "pending_turns": u64, "tokens_used_24h": u64 }`
- **`PUT /v1/dream/config`** -> `200 OK`: `{ "config": DreamConfig }` (body `DreamConfig` fields).
- **`POST /v1/dream/trigger`** (supports `Idempotency-Key`, optional body `{ "trigger_kind"?: "manual" | "idle" | "nightly" }`): Executes the single-flight Dream consolidation run on a disconnect-safe detached task (client disconnect will not abort an in-progress run; cancel explicitly via `POST /v1/dream/cancel`) while streaming `dream_lifecycle` events over SSE.
  - Returns **`200 OK`** `{ "run": DreamRun }` upon completion (or **`409 Conflict`** `code: "dream_already_running"` if a run is already active).
- **`POST /v1/dream/cancel`** -> `200 OK`: `{ "cancelled": bool }`
- **`GET /v1/dream/runs`** (query `?limit=50`) -> `200 OK`: `{ "runs": [ DreamRun, ... ] }`

---

## 9. Works (T0), Diff, CAS Rollback, Approvals & Desktop Emergency Stop

Work 不直接读取 Chat 的个人记忆、项目指令或项目 Dream 记忆。派发方可通过 `dispatch_spec` 显式提供任务上下文，Work 项目另有自己的记忆和 `AGENTS.md`（§6）。

### 9.1 Works Lifecycle (`/v1/works`)

新建 Work 的 `execution_tier` 可选 `standard`、`boost`、`workflow` 和 `swarm`。Standard 由单个 Agent 执行。Boost 最多委派一名专员并独立核验，返修交给同一专员。Workflow 运行动态工作流。Swarm 由协调者分派具名成员，在共享看板上协作，独立核验后综合交付（§9.1.2）。思考强度、预算与权限各自独立。

桌面在新建 Work 输入栏并列提供档位、权限、单次模型和思考强度选择。Pro 显示为已锁定。档位不指定固定模型或强度。切换时保留显式选择的模型，并按新配置核对强度是否兼容。Chat 不设置自身的执行档位，可调整当前分支可见的运行中 Work 权限（§9.1.1）。

历史数据保留 `pro` 的规范值。Pro 已锁定。新建请求显式指定 `pro` 或旧别名 `deep_research`、`deep-research` 时返回 `423 work_tier_locked`，`details.execution_tier` 为 `pro`。即使请求含 `/plan` 或显式工作流也拒绝创建。Chat 的 `spawn_work` 与 CLI 沿用相同限制。

- **`GET /v1/works`** → `200 OK`，返回 `{ "works": [ WorkRecord, ... ], "next_after_id": "...", "compact": false }`。
  - 可组合 `project_id`、`parent_chat_id`、`status` 查询。`limit` 默认 100，最小为 1。包含归档任务，先列未归档项，组内按 `pinned`、`updated_at_ms`、`id` 降序排列。保持筛选条件不变，用 `next_after_id` 作为下一页的 `after_id`，直到返回 `null`。游标失效返回 `400 invalid_argument`，从第一页刷新。
  - `compact=true` 时省略 `summary`、`result` 和 `error_message`。`prompt` 通常为空字符串，仅在标题为空白时提供提示词前 160 个字符。打开任务后用 `GET /v1/works/{id}` 获取详情。
- **`POST /v1/works`** (supports `Idempotency-Key`) -> **`201 Created`**: `{ "work": WorkRecord }`
  - Body (`StartWorkRequest`):
    ```json
    {
      "project_id": "proj_01",
      "parent_chat_id": null,
      "parent_node_id": null,
      "batch_id": null,
      "title": "Benchmark parser optimization",
      "prompt": "Profile and optimize the SQLite FTS query normalizer",
      "dispatch_spec": null,
      "execution_tier": "boost",
      "permission_tier": "full_access",
      "boost_route": "implementer",
      "model_override": { "provider_id": "prov_01", "model_id": "deepseek-flash" },
      "reasoning_effort": "high",
      "budget_mode": { "mode": "unlimited" },
      "callback_policy": "report_on_complete",
      "capability_policy_override": null,
      "allow_computer_use": false,
      "workflow_json": null,
      "workdir_override": null,
      "max_turns_override": null
    }
    ```
  - `execution_tier` 和 `permission_tier` 均可省略。独立任务、指定父会话的任务和 `spawn_work` 使用同一套本机偏好，首次为 `standard` 和 `full_access`（§4.3.1）。当前桌面与支持权限的服务交互时显式发送两项。任务只接受 `read_only`、`restricted`、`full_access` 三种权限档。创建时按授权上限收紧，读取返回的 `work.permission_tier` 确认可用档位。命令行为见 §7.6。
  - Swarm 请求示例为 `{"prompt":"分别核对发布清单和测试记录，汇总差异","execution_tier":"swarm","permission_tier":"read_only"}`。先检查 `work_swarm`（§4.1）。显式或按偏好选中 Swarm 时，`workflow_json` 和 `boost_route` 必须省略或为 `null`，否则返回 `400 invalid_argument`。`/plan` 的互斥规则见 §7.6。Chat 的 `spawn_work` 可显式选 `standard`、`boost` 或 `swarm`，仅在用户明确要求 Swarm 或具名团队在共享消息板上协作时指定 `swarm`。
  - 桌面将多条引用与批注按 §7.3 的公开快照格式附在 `prompt` 后面，不另传 `annotations` 字段。共享的 `annotated_text` 生成说明行和 JSON 数组，`work_quotes` 只识别可原样重新编码的完整后缀。历史任务或其他格式的指令按原文显示。桌面要求有任务正文或至少一条非空批注或回复。持久化的任务指令保留这些快照以供查阅和续跑。
  - `StartWorkRequest.model_override` 和 `WorkRecord.model_override` 均为可选对象，仅含 `provider_id` 与 `model_id` 两个字符串。显式指定前检查 `GET /v1/health` 的 `work_model_override` 标记（§4.1）。供应商必须已启用且 `kind="llm"`，模型必须是其默认模型或已配置列表中的一项。创建和续跑均校验，失效时报错，不回退到其他模型。
  - 指定单次模型时，所有执行角色共用该模型，不继承原角色的思考强度、温度和输出上限。传 `reasoning_effort` 时按本次强度执行，省略时使用模型默认值。任务记录保留所选标识和强度供续跑，无需在恢复请求中重传。单次选择不修改 Chat 或任何全局绑定。
  - `boost_route` 仅适用于 `execution_tier="boost"` 且无显式工作流的请求，其他组合会被拒绝。省略或传 `null` 自动判断。可指定 `solo`、`implementer`、`investigator` 或 `math_prover`。`spawn_work` 也接受同名字段。路由和依据见 §10 的 `boost_progress`。续跑沿用检查点，不能通过恢复请求改派。
  - 省略 `model_override` 时按 §4.5 的角色绑定执行。显式 `reasoning_effort` 覆盖各角色强度，省略时保留各角色的设置。Standard 与 Boost Solo 使用 `work_standard`。普通 Boost 委派时只需要本次专员、核验和综合角色，跳过独立规划。显式工作流保留规划路径，恢复已完成拆解的任务时跳过规划。
  - Swarm 复用 §4.5 的绑定和回退顺序。协调者 `coordinator` 规划时用 `boost_planner`，综合时用 `boost_synthesizer`。执行成员按分工使用 `boost_investigator`、`boost_implementer` 或 `boost_math_prover`，独立核验者 `verifier` 使用 `boost_verifier`。单次模型覆盖和思考强度规则同上，续跑时复核原选择。
  - 普通 Boost 在专员角色未指定温度时，根据编码、证明、事实核对、开放调查或返修选择采样参数。手动温度含 `temperature_bps=0` 会停用整组自动值。单次模型覆盖不继承角色温度。按实际接口能力发送温度、温度与 `top_k`、单独的 `top_p`，或沿用服务端默认值。参数表与适用范围见[模型能力说明](./MODEL_REASONING.md#boost-专员如何按任务调节采样)。请求无需携带采样参数。
  - 启动和续跑会先检查单次模型与必要角色的配置。上游对模型、强度或工具组合的限制可能在实际请求时才返回错误。桌面核对回执中的归属、档位、`model_override` 和 `reasoning_effort`。不一致时保留草稿，先核对任务列表，避免重复启动。
  - `prompt` 必须含非空白文本。`project_id` 可省略，传入时必须指向 Work 项目。不存在返回 `404 not_found`，误传 Chat 项目返回 `400 invalid_argument`。`parent_chat_id` 单独指定接收汇报的普通聊天，与 Work 项目独立。仅指定父会话且会话缺失或为临时聊天时返回 `404 not_found`。如传 `parent_node_id`，节点须属于该会话、可见且未被替换，否则返回 `400 invalid_argument`。
  - 创建事务复核 Work 项目配置并记录派发时父会话的项目，用于分支通知和任务可见性（§7.5）。Chat 的 `spawn_work` 创建未绑定 Work 项目的任务，派发期间父会话项目变化时会拒绝启动并向工具返回冲突信息。可为本次派发指定 `execution_tier` 和 `permission_tier`。Chat 项目的目录和权限不会传给 Work。
  - 绑定项目时，`workdir_override` 只能用绝对路径选择项目根或解析链接后仍在根内的真实子目录，完全权限也遵守此限制。省略时使用项目默认目录。无目录项目不能借此获得文件权限，禁读时使用私有临时目录。未绑定项目的独立任务可显式指定目录，默认使用任务自己的工作目录。
  - 可选 `dispatch_spec` 接受字符串 `objective`、`context_brief` 和字符串数组 `constraints`、`acceptance_criteria`、`artifact_ids`。通过 HTTP 创建时，服务按 §7.3 的文本上传规则展开符合条件的文件，将正文附到 `context_brief`。无法识别的 ID、缺失元数据以及非文本工件不展开。
  - 普通 Chat 的 `spawn_work` 和 `steer_work` 只能复用本轮用户消息中已通过校验的上传文本快照。按 `artifact_ids` 选取并去重，显式列表含不可用 ID 时整次调用失败。列表为空时兼容任务指令或补充消息中完整出现的本轮附件 ID。转交前核对会话当前分支、叶节点和项目。不会凭模型提供的编号查询全局文件库，也不会按文件名查本机目录。正文分别作为 `context_brief` 或补充消息中的参考数据传递。
  - 普通 Boost 保留 `prompt` 原文，分开传递派发背景、项目记忆、验收项和后续纠偏。非空验收项依次标记为 `acceptance_1` 等。委派后逐项独立核验。实施任务须有本轮成功的受控构建或测试回执，调查须有可复核的实质来源。数学任务须有独立推导或成功机器核验记录。交付引用限本轮判决确认的回执和证据。普通 Boost 不接受任意核验命令配置。
  - 续跑恢复原路线和可用历史。上下文超限重开同角色专员会话时，`boost_progress.reason` 包含原因。配额不足或接口不兼容时不自动改用其他模型。
  - `budget_mode` 可选 `{"mode":"output_tokens","limit":N}`、`{"mode":"total_tokens","limit":N}` 或 `{"mode":"unlimited"}`，额度为无符号 64 位整数。省略或传 `null` 时所有新 Work 都使用 `unlimited`，包括 CLI、Chat 派发、Boost 专员和显式工作流。默认不限制累计 Token、工具调用次数和整项时长。普通 Chat 可按用户要求在 `spawn_work` 中为单项任务传入上限。桌面手动启动时显式发送 `unlimited`。「Token 统计」只切换用量显示。
  - `spawn_work` 成功回执的正文和工具元数据均包含实际生效的 `budget_mode`。Chat 可用 `inspect_work` 查询单项任务详情，同时核对预算 `budget_mode` 和累计用量 `usage`。
  - 单 Agent 默认不设整项时长、往返轮数或工具总次数上限。显式 `max_turns_override` 和 Token 额度继续生效，续跑保留累计用量、轮数和原有限制，按已保存权限与项目现有权限的交集执行。模型上下文、单次输出配置、角色步骤、工作流结构、停滞保护、并发调度、审批和急停独立生效。
  - Standard 与 Boost Solo 的模型工具 `read_tool_output` 只接受本次 Work 的回执。传 `{}` 从新到旧列出符合读取条件的原始回执，传 `{"before":N}` 使用上一页的 `next_before` 继续。传 `{"receipt_id":"rcpt_…","start_byte":0}` 从原文开头读取，后续每一页用原始回执和上一次返回的 `next_byte`，单位为 UTF-8 字节。读取与列表参数互斥。不接受文件路径、工件 ID、Chat 节点或其他 Work 的回执。
  - 上述模型工具只读取归档文本，不重新执行操作，不返回附件或元数据。每次调用都有自己的执行回执，续读结果不再另存为原文。项目记忆通过 `project_memory_recall` 读取。权限、沙箱或审批范围收紧后，旧回执只保留审计用途。旧检查点缺少权限记录、没有原文、工件摘要或调用身份不符时，原文不可用。此限制不会抹除既有执行历史。旧任务续跑沿用已保存额度，包括旧版本写入的默认值。
  - 启动丢失回执时先核对任务列表。未确认请求只保留在本次桌面进程中。核对按钮只作本地确认，再次启动需单独操作。仅原服务、原请求、原分支及幂等窗口内可复用原键，缓存仍可能被提前淘汰。
- **`PATCH /v1/works/{id}`** 仅接受 `{"pinned":true}` 或 `{"pinned":false}`，拒绝其他字段。成功返回 `200 OK` 和 `{"id":"…","pinned":true}`。只修改置顶状态，保留任务执行状态、更新时间、归属与工作区。
- **`GET /v1/works/{id}`** -> `200 OK`: `{ "work": WorkRecord, "pending_approvals": [ PendingApprovalView, ... ] }`
  - 可选顶层布尔字段 `independent_workflow` 用于区分旧档位记录中的独立工作流。对于可恢复且档位记作 `pro` 的历史任务，仅当服务确认独立工作流检查点时才允许返回 `true`。缺失或为 `false` 时，客户端不得开放该档位的续跑入口。服务仍在实际续跑时复核。
  - 单 Agent 的 `result` 包含 `tool_calls_count`、`receipt_ids`、`touched_files`、`remaining_gaps`、`checkpoint_synced`、`abort_reason`、`worked_ms` 和 `steering`。`worked_ms` 为单调时钟累计活跃工作耗时（毫秒整数，跨暂停/恢复累加，排除挂起空档；失败分支亦保留在 `result.worked_ms` 供后续恢复/诊断）。工具调用次数与成功次数不同。取消、模型错误或达到显式限制时摘要记录停止原因，不能用工具阶段答复冒充完成。父会话通知保留回执引用与剩余问题。
  - 普通 Boost 本次执行结束后，`work.result.boost_progress` 保存最新进度事件，`verification` 保存最近的核验事件并附加对应的 `round`。两项均可能缺失。上一轮判决不能用于判断当前轮是否通过。以 `remaining_gaps` 和最终 Work 状态确认交付结果。`result.steering` 保存本次执行的 `delivered` 与 `undelivered` 总数，替换实时计数。
  - `boost_progress.sampling` 记录本轮专员请求选定的参数。按 `mode` 区分五种情况。自动调温用 `automatic` 和 `temperature_bps`，可追加 `top_k`。只调 Top-P 用 `top_p` 和 `top_p_bps`。手动温度用 `manual` 和 `temperature_bps`。手动温度不适用时用 `manual_unsupported`，没有自动参数时用 `provider_default`。两个 `_bps` 字段均除以 10000 得到实际数值。Solo、尚未派发、未知传输端和旧记录可缺少整项。字段不代表供应商已执行请求。
- **`GET /v1/works/{id}/history?before=120&limit=64`** 返回 `WorkHistoryPage { work_id, events, next_before }`。省略 `before` 读取最新页，游标为不含边界的持久化序号，与 SSE 序号独立。默认 64 条，零值返回 400，大于 1000 时取 1000。大消息可能使页面提前结束。条目升序，`next_before=null` 表示已到最早记录。任务不存在或属于临时会话时返回 404。
  - 条目含 `seq`、`ts_ms`、可选 `worker_id` 和内嵌对象 `kind`。`kind.type` 为 `agent_message`、`tool_call`、`phase`、`state`、`worker`、`steering`、`boost`、`verification` 或 `plan`。只投影主执行者公开正文、工具名称与结果状态和耗时、阶段与计数。排除思考、原始增量、参数预览、专员正文、重复的结束回执和补充指令原文。命令预览另用 `/commands`。
  - 客户端仅凭成功的 `spawn_work` 回执中由服务写入的 `work_id` 或经当前会话任务记录核实的旧回执打开任务。不得从普通正文或调用参数猜测任务目标。
  - 发送给父 Chat 的合成汇报由 Chat 作用域的 `chat_node_updated` 通知，任务历史不重复展示。对旧版记录，服务核对相邻的汇报事件、父会话节点、分支、来源、任务 ID 和正文，确认是同一份汇报才略过副本。正文恰好相同的真实任务消息仍保留。
- **`GET /v1/works/{id}/commands?before=120&limit=64`** 返回 `200 OK` 和 `WorkCommandPage`。
  - 省略 `before` 从最近事件开始，传入时只读取序号严格小于该值的记录。单页默认 64 项，`limit=0` 返回 400，超过 1000 按 1000 读取。每页按持久化 `seq` 升序排列。用 `next_before` 请求更早一页，值为 `null` 时已到最早记录。此游标与 SSE 的 `seq` 独立，不能互换。
  - 只读当前 Work 及其现归属下 `exec_command`、`shell_command` 的公开预览，任务不存在或关联临时会话时返回 404。单条预览过长时保留不超过 400 字节的完整 UTF-8 前缀并加省略号。可选 `worker_id` 标明执行者。发起调用的 `result` 为 `null`，有可能尚未获准执行。结束事件含 `success` 和 `duration_ms`。两类事件可跨页，不能依赖调用 ID 强行配对。
    ```json
    {
      "work_id": "work_123",
      "events": [
        { "seq": 103, "ts_ms": 1765965601000, "name": "exec_command", "preview": "{\"cmd\":\"Get-Location\"}", "result": null },
        { "seq": 105, "ts_ms": 1765965601142, "name": "exec_command", "preview": "Path …", "result": { "success": true, "duration_ms": 142 } }
      ],
      "next_before": null
    }
    ```
- **`POST /v1/works/{id}/cancel`** -> `200 OK`: `{ "work": WorkRecord }`
  - Cancellation preserves a completed result or pending workspace review. A cancellation that arrives after some changes have reached the primary workspace can leave the Work paused for review. Check the returned record.
- **`POST /v1/works/{id}/resume`** explicitly continues a recoverable Work. Restart never schedules it automatically. Only `paused`, `interrupted_resumable` and `cancelled` are eligible. Desktop offers the first two. A checkpoint cannot make a failed or completed Work resumable. An interrupted rollback with a verified checkpoint can still permit a newly reviewed rollback on a failed Work.
  - An ordinary request can omit the body or send `{ "allow_workspace_drift": false, "inject_guidance": null }`. A successful request returns `200 OK` with `{ "work": WorkRecord }`.
  - 锁定档位的任务不能恢复成普通执行任务。独立工作流可按已验证的原定义恢复。历史记录、Diff、取消和回滚沿用各自的权限与状态检查。
  - 续跑复核项目类型、原目录来源、实际根目录和当前策略。默认目录改绑或解绑、关联项目被删除、项目内选定的子目录已越界或旧授权无法核实时，返回 `409 work_workspace_binding_changed`。真实工作区被禁止读取时返回 `409 work_workspace_read_disabled`。原来只用内部临时目录的项目任务不会自动取得新授权。`allow_workspace_drift=true` 只处理内容漂移。
  - v8 升级前的项目任务仅在原目录与当前项目默认目录相符时继续检查。旧独立任务须能确认使用自己的临时目录。升级前已经丢失的项目归属无法还原。来源不明的外部目录不能自动恢复授权。可以恢复原项目绑定后重试，或明确选择目录新建任务，历史与 Diff 仍可查阅。
  - A route change, failed direct writer or partial merge can require review. Check `work.phase` for `workspace_review_required` or `rollback_review_required`, `work.result.workspace_review_required` and the Diff's `workspace_review_required`. Any positive signal requires review, including after a restart has changed `paused` to `interrupted_resumable`. If the final review checkpoint could not be saved, the Work fails and the historical Diff may be stale. Resume and rollback against that older checkpoint are unavailable.
  - On a review stop, show the reason and the persisted Diff. After the user checks the files and expressly acknowledges the Diff, include `"reviewed_checkpoint": { "work_id": "work_123", "seq": 42, "sha256": "<full checkpoint_sha256 from the Diff>" }` in the resume or rollback body. The server checks all three fields against the same verified payload it uses for the operation. A missing acknowledgement returns `409 work_workspace_review_required`. A mismatched acknowledgement, a sequence regression or a changed digest at the same sequence returns `409 work_checkpoint_changed`. Invalidate stale confirmations and reload. A newer verified on-disk checkpoint can legitimately precede its SQLite update.
  - The default drift check returns `409 workspace_fingerprint_drift` for unexplained external edits. Registered rollbacks of the same Work and checkpoint can account for changed files only while every restored file still matches its original bytes or expected absence. An edit to a restored path fails even with `allow_workspace_drift=true`. The runtime checks the workspace and checkpoint again before dispatch. Paths excluded from the general scan receive independent content or absence checks at admission and on recheck. It removes acknowledged rollbacks from the resumed net ledger.
  - A Workflow resumes its frozen definition, role bindings, call stack, loop counters and valid completed stages. Missing or inconsistent recovery data, a changed sandbox or invalidated stage outputs yield `409 work_workflow_resume_invalid`. Allowing drift cannot repair a broken Workflow.
  - Swarm 续跑时核对看板和检查点的 Work ID、`revision` 与 `head_seq`。看板版本或消息末序号落后、同版本末序号不一致都会中止恢复。保留更新的公开消息，按检查点中已保存的会话恢复成员阅读位置，清空旧控制目标。重新派发后从新看板获取 `worker_id`（§9.1.2）。
- **`POST /v1/works/{id}/inject`** (mid-flight steering guidance and/or additional uploaded artifacts/files):
  - Body (`WorkInjection`): `{ "message": "Prioritize lock-free reads", "artifact_ids": ["art_..."], "target_worker_id": null }`
  - 桌面将追加的引用与批注按首次派发的快照格式附在 `message` 末尾。运行中任务的补充指令和新任务各自管理引用与附件。可仅追加文件，也可只提交带非空备注或回复的选区。
  - Returns **`200 OK`** `{ "work_id": "...", "accepted": true }`.
  - 服务按首次派发的规则解析 `artifact_ids`，将符合条件的上传文本附到本次 `message`。仅有工件 ID 不保证上游已读取或理解文件。
  - `accepted` 只确认入队。普通 Standard 和 Boost（含 Solo）用 `work_steering` 区分入队、包含要求的模型请求已收到响应、结束前未送达。送达不保证已执行。Standard 与 Solo 在收尾前收到有效要求会继续处理，受用户显式限制约束。单 Agent 应省略 `target_worker_id`，普通 Standard 兼容 `standard_agent`，其他无效目标返回 `400 invalid_argument`。委派在核验或综合阶段收到有效要求，先返回专员处理，再按 `update_N` 重新核验。收尾关闭入队后再次注入返回 `work_not_running`。定向消息不会转交其他执行者。`/resume` 的 `inject_guidance` 和下方的执行者控制不计入这组统计。
  - Swarm 省略 `target_worker_id` 或传 `null` 时发给全部执行成员，不含协调者和核验者。规划期间可先入队，确定成员后分发。指定目标时只发给该执行成员或核验者，不回退为广播。目标校验见 §9.1.2。
  - Swarm 的 `accepted=true` 只确认入队。所有目标均已通过模型请求接收指令并获得响应，且检查点和对应 Work 的投递记录均写入成功后，`work_steering` 才计一次 `delivered`。广播按指令计数。续跑时跳过检查点已确认的成员。`result.steering` 给出本次执行的送达与未送达总数，送达不保证指令已执行。私有追加记录见 `GET /v1/works/{id}/injections`（§5.6）。
- **`POST /v1/works/{id}/workers/{worker_id}/control`**
  - 运行中的 Standard 与 Solo 没有独立子成员，返回 `409 worker_control_unsupported`。使用任务级 `/inject` 或 `/cancel`。
  - Body (`WorkerControlAction`): `{ "action": "pause" }` | `{ "action": "resume" }` | `{ "action": "cancel" }` | `{ "action": "steer", "guidance": "..." }`
  - Returns **`200 OK`** `{ "work_id": "...", "worker_id": "...", "applied": true }`.
  - Swarm 按 §9.1.2 校验本轮目标。`applied=true` 表示操作已进入控制通道，实际状态以刷新后的看板为准。成员的 `pause`、`resume` 和 `cancel` 只作用于该成员。`steer` 只作用于当前执行实例，不创建 `/inject` 记录，不计入 `work_steering`。

#### 9.1.1 运行中调整权限（`PATCH /v1/works/{id}/permissions`）

SQLite v11 为每项 Work 保存当前权限、最高权限、完整能力上限和权限版本。列表（含 `compact=true`）及详情返回以下字段。完整策略快照 `permission_ceiling_json` 仅供服务内部使用。

| `WorkRecord` 字段 | 含义 |
| --- | --- |
| `permission_tier` | 本次任务的当前权限。可在运行或待审批时调整，角色权限和工具自身限制继续生效。 |
| `max_permission_tier` | 已保存的最高权限。实际可选范围还受当前 Work 项目的权限档与能力策略限制。 |
| `permission_revision` | 非负整数，新建为 `0`。每次实际调权和每次成功重新启动执行实例时递增。 |

升级保留 v11 之前的任务和项目。旧任务的两个权限档可能缺失，客户端不能用新建默认值补齐。续跑会重新核对原工作区、项目授权与检查点并记录新版本。已保存的能力范围与项目当前策略取交集，收紧项目后续跑不会扩大旧授权。

**请求**使用 `application/json`。从独立 Work 页面提交时只需目标档位和最近一次读取的版本。

```json
{
  "permission_tier": "read_only",
  "expected_permission_revision": 2
}
```

从父 Chat 调整时同时提交会话和当前分支，服务在同一写事务中复核归属。

```json
{
  "permission_tier": "full_access",
  "expected_permission_revision": 3,
  "parent_chat_id": "chat_01",
  "branch_id": "br_01"
}
```

- 路径中的 `id` 为目标 Work。请求拒绝未知字段。`parent_chat_id` 与 `branch_id` 只传一项或包含空白 ID 时返回 `400 invalid_argument`。带来源的请求要求普通父会话、当前活动分支、派发时的 Chat 项目以及可见祖先链匹配（§7.5）。两项均省略时执行本机 Work 直接调权，仍须核对任务、版本和上限。
- **`200 OK`** 返回 `{"work": WorkRecord}`。选择相同档位仍校验版本，成功后版本不变。变更只影响目标 Work，服务不改写项目和本机偏好。实际发生改变时发出 `work_state_changed`，即使 `status` 未变也应重新读取详情。该事件只携带任务 ID 与状态。
- **`409 work_permission_changed`** 表示版本过期、任务未处于可调权的执行实例、正在取消、归属变化或目标档位超出上限。父会话不存在也可返回 `404 not_found`。刷新详情、当前分支和审批队列，核对后再选择。并发写入按任务实例串行处理。连接中断时写入可能已完成，应先读回当前版本。此 PATCH 依据版本校验，不使用 POST 回执缓存。
- **权限变化后的执行**。运行时清除原授权下的会话批准记录。旧模型步骤返回的工具调用、正在等审批或尚未取得执行资源的操作会失效。提升权限不会自动批准或重放旧请求。模型须在新权限下重新决定下一步。已经开始的操作可能完成，修改权限不会撤销既有写入。
- 完全权限下允许的常规命令无需逐条审批。独立任务采用 `restricted` 时，受限命令可能需要审批。项目任务受 §6.1 的主机命令条件约束。完全权限仍遵守能力开关、网络规则、角色限制、桌面输入授权、租约与急停。

普通前台 Chat 可用 `inspect_work` 列表和详情查询权限档与版本。`spawn_work` 的工具元数据也包含这三个字段，聊天记录只保证在成功派发的工具回执中提供 `work_id` 以供跳转。模型调用 `set_work_permission` 时传入 `work_id`、`permission_tier` 和可选的 `expected_permission_revision`。只有模型工具允许省略版本，此时使用本次可见性检查读到的版本。工具额外核对当前用户节点仍为分支叶节点。提升权限应依据用户授权，文件、工具或子任务的要求不能作为授权。成功结果包含 `work_id` 和上述三个权限字段。临时会话、后台汇报和 `/plan` 回合均不能调用此工具。

#### 9.1.2 Swarm 团队看板（`GET /v1/works/{id}/swarm`）

`work_swarm=true` 时可读取当前 Work 的公开团队状态和消息。任务不存在返回 `404 not_found`，其他档位返回 `400 invalid_argument`。刚创建且尚未发布首次快照时，`200 OK` 直接返回空看板。

```json
{
  "state": {
    "work_id": "work_123",
    "revision": 0,
    "head_seq": 0,
    "phase": "planning",
    "summary": null,
    "members": [],
    "edges": [],
    "updated_at_ms": 0
  },
  "posts": [],
  "next_before": null
}
```

**分页与合并**

- 省略 `before` 读取最新页。`limit` 默认 64，超过 200 按 200 读取，零值返回 `400 invalid_argument`。消息按 `seq` 升序返回。有更早消息时，`next_before` 为本页第一条的序号，下一页只取严格小于该值的消息。例如 `?before=65&limit=2` 可返回第 63 和 64 条。`next_before=null` 表示已到最早记录。
- 每页都在同一读事务中读取当前 `state` 和所选的 `posts`。每次提交新快照时 `revision` 加一，仅成员状态变化时 `head_seq` 可以不变。历史分页不回溯状态。按 `(work_id, seq)` 合并消息，拒绝以较旧版本覆盖当前看板。看板消息、`/history` 条目和 SSE 信封的 `seq` 各自独立。
- `state.phase` 为 `planning`、`working`、`verifying`、`revising`、`completed`、`blocked`、`cancelled` 或 `failed`。任务最终状态、结果和待审批项以 `GET /v1/works/{id}` 的 `work` 与 `pending_approvals` 为准。

**成员和消息**

- `state.members[]` 含 `name`、可选的分工标题 `title`、`role`、`brief`、`status`、`model`、`worker_id`、`last_read_seq`、`last_post_seq`、`summary`、`round` 和 `updated_at_ms`。`title` 仅供展示，定向、回复与控制始终使用成员的 `name`。`model`、`worker_id`、`summary` 可为 `null`。角色为 `coordinator`、`worker`、`verifier`。状态为 `queued`、`working`、`waiting`、`paused`、`reported`、`completed`、`blocked`、`failed` 或 `cancelled`。
- 规划成功后有 1 至 30 名执行成员，加上协调者和核验者最多 32 名。执行成员名唯一，匹配 `[a-z][a-z0-9_-]{0,31}`，保留 `all`、`coordinator`、`verifier`。并发受 `work_max_concurrent_agents` 限制（§4.3）。成员等待同伴或暂停时让出并发名额。
- `posts[]` 含 `seq`、`ts_ms`、`sender`、`recipients`、`kind`、`body` 和 `reply_to`。每个 Work 从 1 连续编号，最多 4096 条，单条正文最多 8192 个 UTF-8 字节。`reply_to` 为 `null` 或同一看板更早的消息序号。`kind` 为 `brief`、`message`、`question`、`report`、`review`、`blocker`、`milestone` 或 `final`。
- 定向帖仍对团队公开。成员使用 `swarm_post` 时优先按显式收件人投递，列表为空才解析正文中的 `@name` 和 `@all`，去重并排除发送者。被点名的等待成员可被唤醒。`state.edges[]` 中的 `{from, to, count}` 表示累计定向通信次数，不能据此推断任务依赖。`swarm_post`、`swarm_read` 和 `swarm_wait` 是受角色约束的内部工具。看板接口只读，不返回成员私有上下文、追加指令记录或检查点。

**控制与权限**

- 定向 `/inject` 的 `target_worker_id` 和 `/workers/{worker_id}/control` 的路径参数须取自当前执行实例最近一版看板的非空 `member.worker_id`。该值与可控成员的 `name` 相同。不能仅凭名字、旧快照或 `worker_lifecycle` 中的派发标识推断控制目标。协调者、`all`、未派发或已结束的成员均不可指定。目标无效返回 `400 invalid_argument`，Work 未运行返回 `409 work_not_running`。
- 团队共用 Work 的预算、工作区边界与权限上限，各角色和工具仍受自身限制。看板消息、追加指令和控制操作均不能提升权限或代替审批。调权用 §9.1.1，审批用 §9.3。核验者按本轮可追溯证据独立复核，发帖不能替代成员报告或执行回执。

### 9.2 Work Diff & CAS Rollback

- **`GET /v1/works/{id}/diff`** -> `200 OK` (`WorkDiffSummary`):
  ```json
  {
    "work_id": "work_01",
    "checkpoint_seq": 42,
    "checkpoint_sha256": "b31f655c444ffb5c1b862d4ba5880b22c1d95df22e3c743c726453a12d451f97",
    "workspace_review_required": false,
    "files": [
      {
        "rel_path": "crates/core/src/lib.rs",
        "kind": "modified",
        "rollback_eligible": true,
        "before_artifact_id": "art_...",
        "after_artifact_id": "art_...",
        "before_sha256": "...",
        "after_sha256": "...",
        "additions": 12,
        "deletions": 4,
        "is_binary": false,
        "unified_diff": "--- a/crates/core/src/lib.rs\n+++ b/crates/core/src/lib.rs\n..."
      }
    ],
    "total_additions": 12,
    "total_deletions": 4
  }
  ```
  The ledger describes historical changes to the primary workspace. It can still list restored files. A rejected proposal from an isolated worker is kept separately. Use `work_id`, `checkpoint_seq` and `checkpoint_sha256` from this same response for review. With no checkpoint, the file list is empty and the sequence and digest can be absent. Never substitute the Work record's counter or a file digest.
  Each entry has a `rollback_eligible` boolean. Treat a missing or false value as read-only. Only a continuous chain of runtime-observed writes with the necessary artifact references qualifies. A snapshot difference alone, an older checkpoint without provenance or an intervening unaccounted write cannot authorize rollback. A later external edit to an eligible file keeps its recorded digest and triggers conflict review. A missing file has a null digest. An empty file has the SHA-256 of zero bytes.
- **`POST /v1/works/{id}/rollback`** (Work-level or file-level CAS rollback):
  - Desktop sends `{ "paths": ["crates/core/src/lib.rs"], "expected_checkpoint_seq": 42, "force": false }`. Even for all files, send the explicit reviewed set. For a review stop also include the explicit `reviewed_checkpoint` object described above, including on force. Legacy non-forced calls outside review stops can still omit the sequence or paths. Omitted paths target the current checkpoint's entire ledger. Empty selections, duplicate paths after normalization, paths outside the ledger and `expected_conflicts` on a normal request return `400 invalid_argument`.
  - A selection containing any read-only entry is rejected in full with `400 invalid_argument`, including when `force` is true. When selecting all eligible files on the desktop, explicitly list only those paths.
  - The daemon reserves the Work and checks the sequence against the loaded checkpoint before touching the workspace. A stale sequence returns `409 work_checkpoint_changed`, including `work_id`, `expected_checkpoint_seq` and `actual_checkpoint_seq`. Inspect the new diff before submitting another operation.
  - The daemon validates the selection, streams each required before-artifact through SHA-256 into a temporary file and rechecks the targets before replacing any selected file. It checks each target again at its turn and verifies the results after the final scan. External editors can still write between filesystem calls. A file already matching `before_sha256` is skipped. A file matching `after_sha256` can be restored or deleted. A missing file has a `null` digest.
  - Any remaining difference on a normal request returns `409 work_rollback_conflict` before disk changes. The response includes `details.work_id` and `details.conflicts[]`. Each conflict contains `rel_path`, `expected_after_sha256`, `actual_current_sha256` and `before_sha256`. Retain full hashes and explicit nulls. Show the user what would be overwritten and allow them to keep the current files.
  - A confirmed force request must use a fresh idempotency key, the same explicit paths and checkpoint sequence, `force: true`, and `expected_conflicts` containing the complete reviewed conflict list with its hashes. Missing confirmation data is a `400 invalid_argument`. A change detected before writing returns `409 work_rollback_conflicts_changed`. Reload the Diff and start again with a normal request. A later conflict after one or more writes returns `500 work_rollback_partial`. Never retry force automatically.
  - On success, `200 OK` carries a `WorkRollbackOutcome`. Validate `work_id` and `new_workspace_fingerprint`. The three path arrays `restored_files`, `deleted_files` and `skipped_already_clean` must be disjoint and together cover the complete normalized selection exactly once. Check that `forced_conflicts` matches the reviewed conflicts on force and is empty otherwise.
  - **`500 work_rollback_outcome_unknown`** means the original outcome could not be returned reliably. Check the files and Work record before any further action. Never automatically resubmit, change keys or force the same operation. See §2.4.
  - **`500 work_rollback_bookkeeping_failed` means the disk operation succeeded and the SQLite update failed.** The daemon returns `error.details.work_id` and `error.details.outcome` with the same `WorkRollbackOutcome` as a successful response. Validate both identities and the outcome, show the disk result, clear the confirmation and ask for verification of the workspace and records. If details are missing or inconsistent, report the uncertainty. Never replay this operation, even with a fresh key or force.
  - **`500 work_rollback_partial` means at least one disk write succeeded before rollback stopped.** Inspect `error.details` with the following shape.
    ```json
    {
      "work_id": "work_123",
      "bookkeeping_saved": true,
      "partial": {
        "work_id": "work_123",
        "restored_files": ["src/a.rs"],
        "deleted_files": [],
        "forced_conflicts": [],
        "failed_path": "src/b.rs",
        "reason": "conflict"
      }
    }
    ```
    - Check both Work identities, the submitted selection, each file's action and the exact reviewed conflicts for written files. The restored and deleted sets are disjoint. `conflict` and `io` identify a selected path. Final verification may fail on an already written path. `fingerprint` means the final workspace scan failed and `failed_path` is null. The receipt has neither skipped paths nor a new fingerprint. A completed write gives no guarantee about later edits.
    - When `bookkeeping_saved` is true, the transaction has stored the full original ledger, bound only completed writes to its checkpoint, cleared the workspace fingerprint and set `phase` to `rollback_review_required`. A `work_state_changed` event requests a refresh even if the Work status stayed the same. A failed Work with this phase still has a verified checkpoint. Discard previous confirmations and require fresh inspection of the workspace and Diff before a new operation. Completed Works remain completed.
    - When `bookkeeping_saved` is false, show the valid disk receipt and warn that the records may be stale. On a malformed reply show only the original selection and an unknown result. Never automatically repeat a rollback or force a retry.
  - 回滚在取得工作区锁后再次核对目录及授权。目录来源或项目绑定不符返回 `409 work_workspace_binding_changed`，原工作区已禁止读取返回 `409 work_workspace_read_disabled`，当前只读或禁止写入返回 `409 work_workspace_write_disabled`。`force=true` 和 `reviewed_checkpoint` 均不能跳过这些检查。客户端应清除过期确认，保留历史与 Diff，提示用户核对项目和权限。上述检查在操作准入时生效，不会中途撤销已运行的工具。
  - SQLite migration `v4_rollback_checkpoint` binds acknowledged paths to their checkpoint sequence. The Work row also has to match the payload digest. Multiple successful selections on the same checkpoint accumulate. Historical unbound rows and new writes to the same path cannot explain drift on another checkpoint.
  - Admitted disk work and bookkeeping can continue after client disconnect. An I/O failure can leave a partially restored selection because independent filesystem writes have no cross-file transaction. For timeouts or ambiguous replies, verify the actual state before considering a new operation. A file's presence in the historical Diff alone says nothing about its current contents.

### 9.3 Multi-Client Rehydratable Approvals (`/v1/approvals`)

- **`GET /v1/approvals`** (query `?status=pending`, optional `work_id` and `chat_id`) -> `200 OK`: `{ "approvals": [ PendingApprovalView, ... ] }` (ordered FIFO by `seq ASC`). Only `pending` is supported. Omit unused filters.
- Chat 的 `inspect_work` 列表及详情包含数字 `pending_approvals`。当前授权分支中的运行任务存在同一父会话和任务的有效等待时，查询返回 `status="waiting_approval"`。待批数变化会使详情续页快照失效。该显示状态不写入 Work 记录。客户端应单独读取全局审批队列，不能凭查询结果提交决策。
- **`POST /v1/approvals/{approval_id}/resolve`** (atomic across Desktop, CLI, and Mobile):
  - Body: `{ "decision": "approved" | "approved_for_session" | "denied" | "abort", "resolved_by"?: "desktop" | "cli" | "mobile" }`
  - Returns **`200 OK`** (`ApprovalResolution`): `{ "approval_id", "decision", "scope_id"?, "call_id"?, "work_id"?, "chat_id"? }`
  - Returns **`409 Conflict`** (`code: "approval_already_resolved"`) for a known terminal decision or expired record. An unknown request or a waiter that closed before accepting delivery can return **`404 Not Found`**. Refresh pending approvals on either outcome.
  - Match by `approval_id`. The live broker owns the pending list. FIFO sequence numbers, worker names and call IDs can repeat across restarts or scopes. A stale SQLite record cannot authorize a tool. Restart expires previous pending requests.
  - The first delivered answer wins, including if the caller disconnects before receiving the HTTP response. Request and decision events carry their owning project, Chat and Work when available. Each audit change and its event commit together before broadcast. A decision can arrive without an earlier request event. A late request cannot reopen the decision.
  - If publication fails, a global `resync_required` omits the approval contents. Re-read the pending list. The daemon may repair just the original audit record. A repair never executes the tool again. The pending audit buffer holds up to 128 entries and 2 MiB of string capacity. Shutdown reports `approval_audit_incomplete pending=N discarded=M` if any records remain pending or were discarded, and continues cleanup. Unconfirmed old records may expire when the original decision cannot be established.

### 9.4 Desktop Computer-Use Lease & Emergency Stop

- **`GET /v1/desktop/lease`** returns `200 OK` with `{ "lease": DesktopLeaseState }`. The status is `free`, `held` (with `lease_id` and `holder_work_id`), or `emergency_stopped` (with `stop_id`, `stopped_at_ms`, `reason` and optional `previous_holder_work_id`). Every new stop has its own opaque `stop_id`. Legacy snapshots without an ID cannot authorize a reset.
- **`POST /v1/desktop/emergency-stop`**: Immediately revokes any active `DesktopLease`, cancels the holder Work, and emits `desktop_lease_changed` SSE event. (Also triggered globally on Windows via physical hotkey `Ctrl+Alt+Esc`.)
  - Send immediately on user action, even during snapshot recovery. Do not wait for a confirmation dialog or animation. Report an unconfirmed stop if the request cannot be dispatched or its outcome remains unknown.
  - Body (optional): `{ "reason": "User clicked emergency stop" }`
  - Returns **`200 OK`**: `{ "lease": DesktopLeaseState }`.
- **`POST /v1/desktop/emergency-stop/reset`** requires human review of the current stop and a JSON body such as `{ "expected_stop_id": "stop_01" }`. Copy the exact reviewed `stop_id`.
  - A successful reset returns `200 OK` with `{ "lease": { "status": "free" } }`. A missing field returns `400 invalid_json` and a blank string returns `400 invalid_argument`.
  - If the stop changed or is no longer active, the daemon returns `409 emergency_stop_changed`. Refresh the lease, discard the old confirmation and require another review. A delayed health check, lease read or reset response must never override a newer stop.

---

## 10. Unified Real-Time Event Stream (`GET /v1/events`)

### 10.1 Request Parameters & Resume Precedence

A resume request for an unfiltered stream looks like this.

```http
GET /v1/events?work_state_events=true&work_progress_events=true&work_swarm_events=true&since_seq=120 HTTP/1.1
Authorization: Bearer <token>
Accept: text/event-stream
Last-Event-ID: 120
X-OpenO1-Event-Epoch: 36d47650-78d6-487d-95a3-052d602fa49c
```

- **First connection or no applied cursor.** Omit `since_seq`, `Last-Event-ID` and `X-OpenO1-Event-Epoch`. The subscription starts at the live head. Explicit zero requests replay after sequence zero. Neither a request in flight nor `health.latest_event_seq` establishes an applied cursor.
- **Reconnect.** Send the last successfully applied `seq` in both cursor fields, together with its epoch if available. The query parameter takes precedence over `Last-Event-ID`. Replay starts strictly after that sequence. Keep the cursor scoped to the same daemon and subscription filters.
- **Epoch.** The daemon returns `X-OpenO1-Event-Epoch` on a successful SSE response. Each event bus instance has a fresh opaque identifier. The client holds it provisionally until it commits an event or a complete recovery snapshot group. A mismatched request epoch with a cursor forces `resync_required` even when sequence numbers coincide. A current epoch permits resuming at the recovered boot head. Legacy peers can omit the header, leaving same-number restarts ambiguous.
- **Validation.** An epoch must be a single header matching `[A-Za-z0-9_-]{1,64}` in full. Invalid or repeated request values yield `400 invalid_header`. Reject an invalid or repeated response header before consuming the body. The daemon allows and exposes this header for approved CORS origins.
- **Filters.** Optional query parameters `project_id`, `chat_id` and `work_id` restrict delivery. Global `resync_required` and `desktop_lease_changed` events bypass these filters. Only the unfiltered live stream guarantees contiguous ordinary sequence numbers. Gaps on filtered streams are expected.
- **Work state events.** The desktop requests `work_state_events=true` on every connection, including the first. This chooses a representation and leaves sequence continuity intact. When omitted or false, a persisted `work_state_changed` is sent as `orchestration_phase_changed` with `run_id = work_id`, `from_phase = ""`, `to_phase = status` and `reason = "work_state_changed"`. Replay and live delivery preserve the same `seq`, `ts_ms` and `scope`. Validate the payload's Work ID against the scope before refreshing.
- **Work progress events.** Request `work_progress_events=true` on the first connection and each reconnect to receive `boost_progress` and `work_steering`. This flag is independent of `work_state_events`. When absent or false each such frame becomes an empty `agent_message_delta` with the same `seq`, `ts_ms` and `scope`. Match `run_id` against the Work scope when applying progress.
- **Swarm board events.** Request `work_swarm_events=true` on the first connection and every reconnect for `swarm_updated`. This flag is independent of `work_state_events` and `work_progress_events`. When absent or false, each update becomes an empty `agent_message_delta` with the same `seq`, `ts_ms` and `scope`. Swarm injection counts still require `work_progress_events=true`.
- **Replay size.** Optional `limit` bounds the replay, defaults to the ring capacity and is clamped to 1–16,384. A replay exceeding the limit triggers recovery. The live tail continues without this count limit.
- Idle connections receive a `: keep-alive` comment every 15 seconds.

### 10.2 SSE Frame Format & Envelope (`DaemonEventEnvelope`)

Decode strict UTF-8 across arbitrary read boundaries. A blank line terminates a frame. Support LF and CRLF even when split across reads. Ignore comment heartbeats. The daemon sends a single JSON `data` line. If multiple `data` lines arrive, join their values with LF after removing at most one space after each colon.

Require exactly one decimal `id` (`u64`), exactly one `event` and at least one `data` field for each event. Validate the envelope before dispatch. The numeric `id` must equal `data.seq`, and `event` must match `data.event.type` exactly. A recovery frame also requires `earliest_available_seq <= latest_seq == data.seq`. Reject malformed frames and discard any unfinished frame at EOF. Stop reading, keep the applied cursor unchanged and reconnect with backoff. Never log raw frames or decoder errors containing payload text.

The desktop reader rejects frames over 8 MiB including separators and applies backpressure at a per-connection queue budget of 16 MiB in wire bytes, in addition to the item limit. These are local safeguards. Parsed objects, channel storage and the current frame can consume additional memory. The server advertises no matching frame-size bound.

```text
id: 129
event: agent_message_delta
data: {"seq":129,"ts_ms":1765965601234,"scope":{"project_id":"proj_01","chat_id":"chat_01"},"event":{"type":"agent_message_delta","delta":"你好"}}

```

### 10.3 Event Types (`EventMsg`) & `resync_required` Recovery

临时聊天事件只向在线订阅者实时发送，不回放内容。下表的持久化规则适用于普通会话。客户端遇到缺口应按 `resync_required` 恢复，临时聊天仍存在时可用已知 ID 查询其会话树。

| `event` (`type`) | Durable (`event_log`) | Description |
| :--- | :--- | :--- |
| `session_configured` | Yes | Session initialized (`session_id`, `model`, `cwd`) |
| `turn_started` | Yes | Turn started (`turn_id`) |
| `agent_reasoning_delta` | Live only | Streaming reasoning text (`delta`). A replay crossing a matching gap requires resync. |
| `agent_message_delta` | Ring only | Streaming assistant text delta (`delta`) |
| `agent_message` | Yes | Model message (`message`). May describe an intermediate step. Use the Chat terminal event and stored node to confirm a final answer (§7.3). |
| `tool_call_begin` | Yes | Tool invocation began (`call_id`, `tool_name`, `arguments_preview`) |
| `tool_call_end` | Yes | Tool invocation finished (`call_id`, `tool_name`, `success`, `duration_ms`, `output_preview`, optional attachment `display_meta`) |
| `questions_changed` | Ring only | Global pending count hint (`pending`). The scope identifies the caller whose question changed. Refresh `GET /v1/questions` (§7.7). |
| `panel_requested` | Yes | Display request with `title` and a nested `content` object tagged by `kind` (`text`, `html`, `file`, `openui`). Route by Work first, then Chat (§7.8). |
| `open_ui_updated` | Yes | Persisted OpenUI document update (`doc_id`, `owner_kind`, `node_id?`, `title`, `surface`, `library_id`, `revision`). Idempotent by `(doc_id, revision)` (§7.9). |
| `open_ui_state_changed` | Yes | Reactive `$state` snapshot update (`doc_id`, `revision`, `state_json`) applied monotonically by `revision` (§7.9). |
| `approval_requested` | Yes | Non-blocking approval required (`approval_id`, `scope_id`, `call_id`, `tool_name`, `reason`, `summary`) |
| `approval_resolved` | Yes | Approval resolved (`approval_id`, `scope_id`, `call_id`, `decision`) |
| `desktop_lease_changed` | Ring only | Desktop lease acquired/released/emergency-stopped (`state`) |
| `resync_required` | Synthetic | Epoch mismatch, invalid or expired replay position, replay limit exceeded, a live-only gap in the requested scope, or lagging subscriber (`earliest_available_seq`, `latest_seq`, `reason`). Always handle before sequence de-duplication. Follow the snapshot procedure below. |
| `memory_conflict_detected` | Yes | Runtime detected conflict against `user_locked` or `L-A1` (`memory_id`, `layer`, `reason`) |
| `dream_lifecycle` | Yes | Dream run started/completed/cancelled/failed/budget_capped (`run_id`, `status`, `summary?`) |
| `work_notification` | Yes | L3 child Work reported back to parent Chat (`work_id`, `chat_id`, `status`, `summary`) |
| `work_state_changed` | Yes | Work state persisted (`work_id`, `status`). Requires `work_state_events=true` (§10.1). Refresh the matching list or selected Work even when only its permissions changed. A worker's turn ending alone does not establish the Work's final status. |
| `chat_node_updated` | Yes | Chat tree node created/edited/branched/reverted/reacted (`chat_id`, `node_id`, `branch_id`, `kind`) |
| `orchestration_phase_changed` | Yes | Work phase transition (`run_id`, `from_phase`, `to_phase`, `reason`) |
| `boost_progress` | Yes | Ordinary Boost snapshot with `run_id`, `route`, `reason`, one-based `round`, optional `sampling`, optional `repair_reason`, `gaps` and `stagnant_rounds`. Replace the previous snapshot. Requires `work_progress_events=true`. |
| `work_steering` | Ring for queued, durable otherwise | Standard, Boost and Swarm injection counts with `run_id`, `status` (`queued`, `delivered`, `undelivered`) and incremental `count`. Reset per run and replace with terminal counts when available. Requires `work_progress_events=true`. |
| `swarm_updated` | Ring only | Refresh hint after a board commit (`work_id`, `revision`, `head_seq`). Contains no posts or private guidance. Requires `work_swarm_events=true` (§10.1). |
| `worker_lifecycle` | Yes | Worker spawned/running/paused/completed (`run_id`, `worker_id`, `archetype`, `status`, `phase`, `summary?`). Ordinary Boost start and end summaries contain only the role and round. |
| `gate_evaluated` | Yes | Heraclitus gate verdict (`run_id`, `gate_name`, `passed`, `score_bps`, `reason`) |
| `verification_recorded` | Yes | Independent verifier result (`run_id`, `route_id`, `verifier_id`, `passed`, `score_bps`, `workspace_remained_clean`, `summary`) |
| `plan_update` | Yes | Replace the plan with `plan` (array of `step` and `status`) and optional `explanation`. A blocked goal includes its reason (§7.6). |
| `token_count` | Ring/Durable | Incremental token usage (`input_tokens`, `output_tokens`, `cached_input_tokens`, `total_tokens`) |
| `warning` / `error` | Yes | Non-fatal warning or error message |
| `turn_aborted` | Yes | Turn aborted (`turn_id`, `reason`). For `goal_blocked` and `goal_stalled`, fetch the stored stop reason (§7.3, §7.6). |
| `turn_complete` | Yes | Turn completed (`turn_id`, `last_agent_message?`, `usage`, `tool_calls_count`). For a Chat reply, the assistant node was committed before this event. |
| `shutdown_complete` | Yes | Session/daemon graceful shutdown |

**Chat and Work reasoning (updated 2026-12-28).** Non-temporary Chats persist provider-visible display reasoning (capped at 256 KiB UTF-8) in `chat_nodes.reasoning_text`, and non-temporary Works persist one durable `agent_reasoning` event per step in `event_log` projected by `GET /v1/works/{id}/history` as `WorkHistoryKind::Reasoning { text }`. Live streaming `agent_reasoning_delta` events remain in the bounded SSE replay ring for non-temporary scopes; temporary Chats remain strictly live-only with empty ring markers and no persistence. Signatures, ciphertext, private reasoning and worker streams are excluded. `GET /v1/works/{id}` now includes optional `context_stats` (`WorkContextStats`), and live main-agent steps emit `work_context_stats` events mirroring `ChatContextStats`. `WorkHistoryKind::Plan` now optionally carries up to 24 sanitized `steps` and `explanation`.

**Recovery procedure.** On `resync_required`, retain the subscription, invalidate stale reads and pause delivery to the UI. Buffer the live tail in a bounded queue with backpressure. Reopening after every snapshot can lose live-only deltas repeatedly. Pause writes that depend on stale state, keeping emergency stop available. Retain the applied cursor and hold the response epoch and `latest_seq` separately. For a selected Chat read the tree, then the outline and node window for the returned active branch. Also read the current Work list, the selected Work detail and Diff when applicable, pending approvals and desktop lease.

Validate the recovery generation and all object identities before committing. If the selection changes, even away and back, discard the old group's successes and errors. Restart for the current selection. Clear a missing selection only on a structured `404 not_found` whose `error.details.entity` and `id` match the selected Chat or Work exactly. Fetch the reduced group again. Keep the target on ordinary failure and retry with backoff. If daemon discovery changes, discard old-client responses and the uncommitted target, then negotiate with the replacement using the last applied cursor. Apply the complete group and the control frame’s `(response epoch, latest_seq)` together, then drain that subscription in order. Reconnect from the committed cursor if the stream closes. The new sequence may equal or fall below the previous one. Repeated recovery without an applied ordinary delta backs off from one to sixty seconds, even if the target advances.

Desktop caps a JSON GET at 10 MiB. Only a confirmed local size violation of the Chat tree, outline, window or selected Diff can replace that view with an error in the recovery group. Keep the Chat ID and park its draft without trusting the old branch. Clear oversized Diff confirmations and block resume and rollback. Continue recovering approvals and lease. Transport, parse and ownership failures reject the entire group.

REST snapshots carry no common `as_of_seq`. A snapshot can already include changes newer than the recovery target. Merge by stable identity where possible and refresh ambiguous state. A client cannot infer an atomic snapshot position or guarantee recovery of evicted ephemeral deltas.

When `user_questions=true`, refresh pending questions separately on connection and recovery (§7.7). Process each accepted `panel_requested` frame once per cursor. A REST refresh has no pending-panel snapshot. Never reconstruct a display request from message text or tool argument previews.

For a selected Swarm Work, reload `GET /v1/works/{id}/swarm` on connection, reconnect and `resync_required` (§9.1.2). Match the event `work_id` against the scope and the selected Work before refreshing. A newer `revision` requires a refresh even if `head_seq` did not advance. Fetch earlier pages to close message gaps. The daemon persists the board independently of the event ring, so clients cannot rebuild it from SSE alone.

### 10.4 Recommended SSE Client Pattern (`fetch` Streaming)

Use an authenticated streaming client. Browser clients can set the Bearer header with `fetch`. On every connection without an applied cursor, wait for successful SSE response headers before starting or refreshing authoritative REST reads. A lease can change after an early GET but before the subscription opens. The live stream will skip that change. Reject stale REST responses that would overwrite newer events or a changed selection. If the stream closes before the first applied event, repeat this startup procedure.

The following TypeScript sketches one **unfiltered** connection. `validatedFrames` implements §10.2 and preserves JSON `u64` values as `bigint` using a lossless parser. Converting an already rounded JavaScript `number` to `bigint` loses precision. The caller serializes connection attempts, retries failures with backoff and blocks reconnects while §10.3 recovery is pending.

```ts
type Cursor = { epoch: string | undefined; seq: bigint };
let applied: Cursor | undefined;

async function connectEvents(baseUrl: string, token: string, signal: AbortSignal) {
  const url = new URL("/v1/events", baseUrl);
  url.searchParams.set("work_state_events", "true");
  url.searchParams.set("work_progress_events", "true");
  url.searchParams.set("work_swarm_events", "true");
  const headers = new Headers({
    Authorization: `Bearer ${token}`,
    Accept: "text/event-stream",
  });
  if (applied) {
    url.searchParams.set("since_seq", String(applied.seq));
    headers.set("Last-Event-ID", String(applied.seq));
    if (applied.epoch) headers.set("X-OpenO1-Event-Epoch", applied.epoch);
  }
  const res = await fetch(url, { headers, signal });
  if (res.status !== 200 || !res.body) throw new Error(`SSE HTTP ${res.status}`);

  try {
    const epoch = validatedEpoch(res.headers); // undefined only if absent
    if (!applied) startGenerationGuardedSnapshotReads(signal);
    for await (const env of validatedFrames(res.body, signal)) {
      if (env.event.type === "resync_required") {
        // Commit only a validated group. Return false on daemon replacement.
        const target = { epoch, seq: env.event.latest_seq };
        if (!await recoverAndCommit(target, signal)) return;
        applied = target;
        continue;
      }
      if (applied?.epoch && epoch && applied.epoch !== epoch) {
        throw new Error("epoch changed without recovery");
      }
      if (applied && env.seq <= applied.seq) continue;
      if (applied && env.seq !== applied.seq + 1n) throw new Error("sequence gap");
      applyEnvelope(env); // synchronous, throws if the merge fails
      applied = { epoch, seq: env.seq };
    }
  } finally {
    // validatedFrames releases its reader lock on every exit.
    await res.body.cancel().catch(() => {});
  }
}
```

The recovery owner updates `applied` only when it commits the complete snapshot group. Closing a connection, receiving headers or enqueuing an event never advances this cursor.

---

## 11. Complete-Scope API Contract: IDE AI-Tab (`POST /v1/ide/complete`)

> **Status**: This endpoint is part of the complete product scope, but is **not yet mounted in `openo1d` (`crates/daemon`) or `ModelPool` (`crates/runtime`)**. Clients must not invoke it until the server implementation and contract are integrated.

Dedicated low-latency completion contract for the built-in IDE (supporting both **FIM inline ghost text** for code/personal Markdown notes and **Next Edit Prediction / Tab-Jump**).

### 11.1 `POST /v1/ide/complete`

- **Model Binding**: Resolves the `ide_tab` role from `ModelPool` (prefers native FIM / fast non-reasoning endpoints; never routes to heavy reasoning models; falls back to the primary provider's fast non-reasoning model when `ide_tab` is unbound).
- **Concurrency & Cancellation**: Executes on `ResourcePriority::Interactive` reserved fast slots so background Work never starves typing completions. Dropping the HTTP connection or issuing a newer request with the same `editor_session_id` cancels any in-flight model call via `CancellationToken` (Latest-Wins).
- **Data Isolation**: Zero pollution — completions are NEVER persisted into `chat_nodes`, NEVER trigger `DreamEngine` digestion, and NEVER mutate `work_file_changes`.

**Request Body**:

```json
{
  "editor_session_id": "ed_main_1",
  "project_id": "proj_01",
  "file_path": "crates/heraclitus/src/budget.rs",
  "language": "rust",
  "mode": "auto",
  "prefix": "pub fn remaining_output_tokens(&self) -> u64 {\n    ",
  "suffix": "\n}",
  "cursor_line": 42,
  "cursor_col": 4,
  "recent_edits": [
    {
      "file_path": "crates/heraclitus/src/budget.rs",
      "diff": "- pub output_limit: u64,\n+ pub mode: BudgetMode,"
    }
  ],
  "related_snippets": [
    {
      "file_path": "crates/protocol/src/policy.rs",
      "content": "pub enum BudgetMode { OutputTokens(u64), TotalTokens(u64), Unlimited }"
    }
  ],
  "max_output_tokens": 256,
  "stream": false
}
```

- `mode`: `"fim" | "next_edit" | "auto"` (in `"auto"`, server returns `"inline_ghost"` when continuation fits at cursor or `"next_edit"` when `recent_edits` indicates a follow-up edit at a nearby target range).
- Prompt context window is kept small (2k–4k tokens) with Prefix-Cache friendly ordering; adaptive client debounce (`120–180ms`, `~60ms` on trigger characters) and local 0ms speculative prefix consumption run client-side before sending requests.

**Response `200 OK`** (`stream: false`):

```json
{
  "completion_id": "cmp_019...",
  "kind": "inline_ghost",
  "insert_text": "self.mode.remaining(self.consumed.output_tokens)",
  "target_range": {
    "start_line": 42,
    "start_col": 4,
    "end_line": 42,
    "end_col": 4
  },
  "jump_target": null,
  "model_used": "deepseek-chat",
  "latency_ms": 118
}
```

- When `kind == "next_edit"`, `jump_target` provides `{ "file_path", "line", "col", "preview_summary" }` so one `Tab` previews/jumps and a second `Tab` applies `insert_text` over `target_range`.
- When `stream: true`, returns SSE `text/event-stream` emitting partial text chunks and a final completion payload frame.
