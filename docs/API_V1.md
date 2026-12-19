# OpenO1 Local Daemon HTTP/SSE API Specification (`v1`)

- **Contract Version**: `v1`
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
| `409 Conflict` | `cas_conflict`, `chat_branch_changed`, `work_rollback_conflict`, `work_workspace_review_required`, `work_checkpoint_changed`, `work_rollback_conflicts_changed`, `workspace_fingerprint_drift`, `emergency_stop_changed`, `approval_already_resolved`, `dream_already_running`, `provider_in_use`, `work_already_completed`, `work_workflow_resume_invalid`, `runtime_shutting_down`, `idempotency_conflict`, `busy`, `conflict` | Inspect the operation-specific code and details before refreshing the affected entity or asking for renewed confirmation. |
| `413 Payload Too Large` | `payload_too_large` | Upload or JSON body exceeds daemon limit (`64 MiB` for raw binary artifacts, `44 MiB` JSON base64 artifacts, `4 MiB` for standard JSON) |
| `415 Unsupported Media Type` | `unsupported_media_type` | Unsupported content type (e.g. missing `application/json`) |
| `423 Locked` | `locked` | Attempt to mutate a `user_locked` memory/thread or `L-A1` by a non-user actor |
| `429 Too Many Requests` | `idempotency_busy` | No free idempotency slot. Wait for an active operation to finish. |
| `500 Internal Server Error` | `internal_error`, `storage_error`, `work_control_error`, `io_error`, `work_rollback_bookkeeping_failed`, `work_rollback_partial`, `work_rollback_outcome_unknown` | Partial and bookkeeping failures confirm writes. An unknown outcome gives no assurance about disk changes. Inspect the corresponding receipt (§9.2). |
| `502 Bad Gateway` | `model_error` | Upstream LLM / search provider HTTP or protocol error |
| `503 Service Unavailable` | `provider_not_configured`, `service_unavailable` | No configured/enabled model provider for the requested role or engine shutting down |

---

## 4. Health, Capabilities, Settings & Model Pool

### 4.1 `GET /v1/health`

Returns daemon liveness and high-level runtime metrics.

**Response `200 OK`**:
```json
{
  "status": "ok",
  "api_version": "v1",
  "daemon_version": "0.1.0",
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

### 4.2 `GET /v1/capabilities`

Dynamically exposes mounted DSH `CapabilityPackage` readiness, browser/desktop backend availability, daemon `ResourceCoordinator` concurrency limits, and current `DesktopLeaseState`.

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

### 4.4 Model & Search Providers (`/v1/models/providers`)

API keys are encrypted at rest with Windows DPAPI (fallback on non-Windows). `GET` responses **never** return plaintext API keys (`has_api_key` + masked `api_key_hint` only).

- **`GET /v1/models/providers`** (optional query `?kind=llm|image_gen|search`) -> `200 OK`: `{ "providers": [ ModelProviderView, ... ] }`
- **`POST /v1/models/providers`**: Create or update (`UpsertModelProvider`).
  - `id`: optional (omit to generate `prov_...`; provide to update existing).
  - `name`: string (required).
  - `kind`: `"llm"` (default) | `"image_gen"` | `"search"`.
  - `dialect`: `"open_ai_compatible"` | `"deep_seek"` | `"open_ai_responses"` | `"tavily"` | `"brave"` | `"exa"` | `"searxng"` | `"custom_http"`.
  - `base_url`: string (required).
  - `default_model`: string, `models`: `string[]`.
  - `supports_vision`: bool, `supports_reasoning`: bool, `supports_tools`: bool (default `true`).
  - `api_key`: `null`/omitted preserves existing key on update; `""` clears key; non-empty encrypts via DPAPI.
  - `extra_headers`: `{ [k]: string }`, `search_config`: JSON object, `enabled`: bool (default `true`).
  - Returns **`200 OK`** `{ "provider": ModelProviderView }`.
- **`DELETE /v1/models/providers/{id}`**: Deletes a provider. Returns **`409 Conflict`** (`code: "provider_in_use"`) if still referenced by any model binding, **`404 Not Found`** if absent, or **`200 OK`** `{ "deleted": true, "id": "..." }`.
- **`POST /v1/models/providers/{id}/test`**: Tests provider connectivity/auth using the decrypted key internally (without exposing secrets).
  - **Response `200 OK`** (`ProviderTestResult`):
    ```json
    {
      "provider_id": "prov_deepseek",
      "provider_name": "DeepSeek",
      "kind": "llm",
      "ok": true,
      "latency_ms": 142,
      "model_used": "deepseek-chat",
      "message": "connected successfully"
    }
    ```

### 4.5 Model Role Bindings (`/v1/models/bindings`)

Standard roles: `chat`, `work_standard`, `boost_default`, `boost_planner`, `boost_investigator`, `boost_implementer`, `boost_verifier`, `boost_adversarial_critic`, `boost_math_prover`, `boost_synthesizer`, `dream`, `vision`, `image_gen`, `search`. The existing `boost_*` identifiers remain model-role compatibility keys for the Pro orchestration path. They are not the user-visible execution-tier names. Even a single configured LLM provider works out-of-the-box as fallback when explicit role bindings are omitted.

- **Complete-scope role (`ide_tab`, runtime wiring pending)**: Dedicated low-latency / native-FIM model binding slot for IDE AI-Tab (FIM ghost text + Next Edit Prediction). Never routes to heavy reasoning models; falls back to the primary provider's fast non-reasoning model when unbound.

- **`GET /v1/models/bindings`** -> `200 OK`: `{ "bindings": [ ModelBinding, ... ] }`
- **`PUT /v1/models/bindings`**: Accepts `{ "bindings": [ UpsertModelBinding, ... ] }` (or a single `UpsertModelBinding` object).
  - `UpsertModelBinding`: `{ "role", "provider_id", "model_id", "reasoning_effort"?: "low"|"medium"|"high", "temperature_bps"?: 0..20000, "max_output_tokens"?: u64 }`
  - Returns **`200 OK`** `{ "bindings": [ ModelBinding, ... ] }`. The batch commits atomically. The response contains only the submitted roles, in request order. Merge by role and keep untouched bindings. Preserve explicit zero values. Omitting an optional setting on a submitted role clears that setting.
- **`DELETE /v1/models/bindings/{role}`** -> `200 OK`: `{ "deleted": true, "role": "..." }` (or `404`).

---

## 5. Binary Artifacts (`/v1/artifacts`)

Content-addressed global SHA-256 store (`art_<64 lowercase hex chars>`) with cross-Work & cross-Chat deduplication.

### 5.1 `POST /v1/artifacts`

Supports **two** upload modes:

1. **Raw Binary Upload** (recommended for large images/files; max `64 MiB`):
   - Send the actual MIME type where possible. For missing or `application/octet-stream` types the daemon inspects the leading bytes. A Content-Type starting with `application/json` selects the Base64 envelope below. Use `application/octet-stream` for a raw JSON file.
   - Optional headers are `X-Artifact-Kind` and `X-Artifact-Name`. The default kind is `image` for images, `text` for text and `upload` otherwise. Query parameters `kind` and `original_name` take precedence over their headers. Omit unknown `width` and `height` values. Supplied dimensions must be unsigned 32-bit integers.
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

Returns `{ "artifact": ArtifactMetadata }` (`200 OK` or `404 Not Found`).

---

## 6. L1 Projects & Work-Isolated Project Memories

Project memories belong **strictly to Work** and are never merged into Chat's personal memory.

### 6.1 Projects (`/v1/projects`)

- **`GET /v1/projects`** (query `?include_archived=false`) -> `200 OK`: `{ "projects": [ Project, ... ] }`
- **`POST /v1/projects`** -> `201 Created`: `{ "project": Project }`
  - Body (`CreateProject`):
    ```json
    {
      "name": "OpenO1 Backend",
      "description": "Rust local-first agent kernel",
      "workspace_mode": "bound_local_dir",
      "workspace_path": "C:\\Projects\\OpenO1",
      "permission_tier": "restricted",
      "capability_policy": null,
      "pinned": false
    }
    ```
  - `workspace_mode`: `"bound_local_dir"` (requires `workspace_path`) | `"managed_sandbox"` | `"none"`.
  - `permission_tier`: `"read_only"` | `"restricted"` (default) | `"full_access"`.
- **`GET /v1/projects/{id}`** -> `200 OK`: `{ "project": Project }` (`404` if missing).
- **`PATCH /v1/projects/{id}`** returns `200 OK` with `{ "project": Project }`. To detach a workspace, send `{ "workspace_mode": "none" }` without a path. This mode change also clears the previous path. Clearing `workspace_path` alone (§2.5) while retaining `bound_local_dir` fails validation because a bound directory requires a nonempty path.
- **`DELETE /v1/projects/{id}`** -> `200 OK`: `{ "deleted": true, "id": "..." }` (`404` if missing).

### 6.2 Project Memories (`/v1/projects/{id}/memories`)

- **`GET /v1/projects/{id}/memories`** (query `?include_inactive=false`) -> `200 OK`: `{ "memories": [ ProjectMemory, ... ] }`
- **`POST /v1/projects/{id}/memories`** -> `201 Created`: `{ "memory": ProjectMemory }`
  - Body: `{ "category"?: "architecture", "title"?: "", "content": "...", "user_locked"?: false, "source_work_id"?: null }`
- **`PATCH /v1/projects/{id}/memories/{memory_id}`** -> `200 OK`: `{ "memory": ProjectMemory }`
  - Body (`UpdateProjectMemory`): `{ "expected_version": 1, "category"?, "title"?, "content"?, "user_locked"? }`
  - Returns **`409 Conflict`** on CAS version mismatch.
- **`DELETE /v1/projects/{id}/memories/{memory_id}`** -> `200 OK`: `{ "deleted": true, "id": "..." }`
  - Query `?expected_version=<u64>` or JSON body `{ "expected_version": <u64> }`. Returns **`409 Conflict`** on CAS mismatch.

---

## 7. L2 Chats & Non-Destructive Session Tree

### 7.1 Chat CRUD (`/v1/chats`)

- **`GET /v1/chats`** (query `?include_archived=false&limit=100`, optional `project_id`) -> `200 OK`: `{ "chats": [ Chat, ... ] }`
- **`POST /v1/chats`** -> `201 Created`: `{ "chat": Chat }`
  - Send at least `{ "title_locked": false, "pinned": false, "execution_tier": "standard" }`. These three fields are required on the wire. Optional fields are `id`, `project_id`, `title` and `reasoning_effort`.
  - `execution_tier` accepts `"standard"`, `"boost"` or `"pro"`. Use `"standard"` for a new Chat unless the user chose another tier. See §9.1 for Work dispatch.
- **`GET /v1/chats/{id}`** -> `200 OK`: `{ "chat": Chat }`
- **`PATCH /v1/chats/{id}`** returns `200 OK` with `{ "chat": Chat }` (body `UpdateChat`). Setting `title_locked: true` prevents Dream from rewriting the title. With merge-patch (§2.5), `{ "project_id": null }` detaches the Chat and preserves its reasoning effort.
- **`DELETE /v1/chats/{id}`** -> `200 OK`: `{ "deleted": true, "id": "..." }`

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
      "execution_tier": "standard",
      "refresh_memory_snapshot": false
    }
    ```
  - Send `content` as a string. At least one of trimmed text, attachments or annotations must be nonempty. The daemon returns `400 invalid_argument` when all three are empty.
  - Send artifact IDs in `attachments`. The returned Chat node contains typed content items. Uploaded images use `image_artifact`. Uploaded non-image files become `text` references containing ID, MIME type and name. A reference alone gives no assurance that the model read the file contents. A missing artifact returns `404 not_found`.
  - The desktop sends the draft's `expected_branch_id`. Older callers may omit it. A stale branch returns `409 chat_branch_changed` before provider lookup, even when the current branch would return `503 provider_not_configured`. The append transaction checks both the branch and leaf observed by the daemon during preparation. A changed head also returns `409 chat_branch_changed`. Keep the original draft and refresh the tree. Never redirect or resend it automatically.
  - Only one Chat turn can reserve a Chat at a time. A competing send can return `409 busy`. On a successful append, explicit `reasoning_effort` and `execution_tier` values update the Chat in the same transaction as the user node. Omitted values preserve the Chat defaults. Execution tier does not select a model or grant permissions.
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
- **`POST /v1/chats/{id}/interrupt`** returns `200 OK` with `{ "chat_id": "...", "interrupted": true }` when cancellation was signalled, or `interrupted: false` if no turn was active. This endpoint addresses the Chat's active turn. Never replay a delayed interrupt against a later turn. Wait for terminal events or refresh the tree to establish what finished.

#### Reconciling a Chat reply

A `202` confirms the user node. SSE can deliver `turn_started` or even a terminal event before the HTTP response arrives. Correlate the Chat, branch and `turn_id`. Only clear unchanged parts of the submitted draft. A late receipt cannot restart a finished turn.

For a Chat turn (Chat scope without a Work ID), `agent_message_delta` and `agent_message` may include intermediate tool steps. Keep those in the live view. The daemon publishes `turn_complete` **after** committing the nonempty final assistant node, followed by `chat_node_updated` for that node. Refresh the window and match the assistant node's `metadata.turn_id` before replacing the live reply. A matching node already in the window must appear only once.

On `turn_aborted` the assistant reply for that turn was not committed. Interruption, a failed turn, an empty final answer or a failed append must never promote an intermediate tool-step message to an assistant node. The accepted user node remains. Reconcile against the tree after a gap, discard mismatched live state and mark missing reasoning as incomplete. The history API cannot supply lost reasoning deltas (§10.3).

### 7.4 Non-Destructive Tree Mutations (Explicit `side_effects`, Never Silent Rollback)

These operations preserve node history. Edit, branch, revert and branch activation request interruption of the current Chat turn before changing the tree. Running Works and linked `L-A2` memories require separate explicit opt-ins on edit or revert. Read the returned `side_effects`, `cancelled_work_ids` and `reverted_memory_ids` to distinguish linked items from applied changes.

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
- **`POST /v1/chats/{id}/memory-snapshot/refresh`**: Explicitly refreshes the session's locked Zone-1 personal memory snapshot (PRD §4.2).
  - Response `200 OK`: `{ "chat_id": "...", "snapshot": Zone1Snapshot }`
- **`PUT /v1/chats/{id}/typing`**: Signals user typing presence so Decision C Subagent Work completion reports defer proactive wake-up while the user is composing and flush when typing ends.
  - Body: `{ "typing": true | false }`
  - Response `200 OK`: `{ "chat_id": "...", "typing": bool }` (`404` if chat does not exist).
- **`GET /v1/chats/{id}/work-notifications`** (query `?status=unread|delivered|acknowledged|dismissed&limit=50`): Lists Subagent-to-Chat Work completion/blocker reports in the chat's notification inbox.
  - Response `200 OK`: `{ "chat_id": "...", "notifications": [ WorkNotification, ... ] }`

---

## 8. Dual-Track 5-Layer Memory, Mesh, Thinking Threads & Dream

### 8.1 Personal Memories (`/v1/memories`)

Layers: `"L-A1"` | `"L-A2"` (Active track, never passively forgotten) and `"L-P1"` | `"L-P2"` | `"L-P3"` (Passive track, Dream consolidated).

- **`GET /v1/memories`** (query `?layer=L-A1|L-A2|L-P1|L-P2|L-P3&status=active|superseded|deleted`) -> `200 OK`: `{ "memories": [ MemoryEntry, ... ] }` (ordered strictly by `(created_at_ms ASC, id ASC)` per layer for Prefix-Cache stability).
- **`POST /v1/memories`** -> `201 Created`: `{ "memory": MemoryEntry }` (body `CreateMemory`).
- **`GET /v1/memories/{id}`** (query `?include_chain=false`) -> `200 OK`: `{ "memory": MemoryEntry, "version_chain"?: [ MemoryEntry, ... ] }`.
- **`PATCH /v1/memories/{id}`** (Append-Only CAS update; body `UpdateMemoryPatch` with required `expected_version`):
  - To unlock a memory, send only `{ "expected_version": 3, "user_locked": false }` using the current version. To clear both source fields, use merge-patch (§2.5) with `{ "expected_version": 3, "source_chat_id": null, "source_node_range": null }`.
  - On `200 OK`, `{ "memory": MemoryEntry }` contains the new active row. Its `id` changes, `previous_version_id` points to the edited row, and `version` increases by one. The `chain_id`, `anchor_handle` and `created_at_ms` stay the same. Replace the active entry by `chain_id`. Use the returned `id` in the next PATCH or DELETE URL and its `version` as the new `expected_version`.
  - On `409 cas_conflict`, preserve pending edits and refresh the active row before requesting a new confirmation. Never resubmit automatically with a newer version.
- **`DELETE /v1/memories/{id}`** (soft delete via Append-Only CAS; query `?expected_version=<u64>` or JSON body `{ "expected_version": <u64> }`):
  - Returns **`200 OK`** `{ "deleted": true, "id": "..." }`, or **`409 Conflict`** on CAS mismatch.
- **`POST /v1/memories/{id}/restore`** (restores a `superseded` or `deleted` historical version as the new active head of its `chain_id`):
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

- **`GET /v1/dream/config`** -> `200 OK`: `{ "config": DreamConfig, "pending_turns": u64, "tokens_used_24h": u64 }`
- **`PUT /v1/dream/config`** -> `200 OK`: `{ "config": DreamConfig }` (body `DreamConfig` fields).
- **`POST /v1/dream/trigger`** (supports `Idempotency-Key`, optional body `{ "trigger_kind"?: "manual" | "idle" | "nightly" }`): Executes the single-flight Dream consolidation run on a disconnect-safe detached task (client disconnect will not abort an in-progress run; cancel explicitly via `POST /v1/dream/cancel`) while streaming `dream_lifecycle` events over SSE.
  - Returns **`200 OK`** `{ "run": DreamRun }` upon completion (or **`409 Conflict`** `code: "dream_already_running"` if a run is already active).
- **`POST /v1/dream/cancel`** -> `200 OK`: `{ "cancelled": bool }`
- **`GET /v1/dream/runs`** (query `?limit=50`) -> `200 OK`: `{ "runs": [ DreamRun, ... ] }`

---

## 9. Works (T0), Diff, CAS Rollback, Approvals & Desktop Emergency Stop

Work runs are strictly isolated from Chat's personal memories (they only receive explicit `WorkDispatchSpec` + project-scoped `project_memories`).

### 9.1 Works Lifecycle (`/v1/works`)

The canonical `execution_tier` values are `"standard"`, `"boost"`, and `"pro"`. `standard` runs a single agent. In `boost` the coordinator can delegate to at most one specialist, independently verifies the result and can return repairs to the same specialist. `pro` uses dynamic multi-agent orchestration and Swarm. Reasoning effort, budget mode and capability permissions remain independent fields.

Legacy data created before the tier change must preserve its existing deep-orchestration behavior. Stored `boost` and `deep_research` records migrate or resolve to canonical `pro`; new requests using `"boost"` always mean the single-subagent policy. Responses use canonical tier names. Any legacy `deep_research` request alias is transitional and clients must send `"pro"`.

- **`GET /v1/works`** (query `?limit=100`, optional `project_id`, `parent_chat_id` and `status`) -> `200 OK`: `{ "works": [ WorkRecord, ... ] }`. Omit unused filters.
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
      "execution_tier": "pro",
      "reasoning_effort": "high",
      "budget_mode": { "mode": "total_tokens", "limit": 200000 },
      "callback_policy": "report_on_complete",
      "capability_policy_override": null,
      "allow_computer_use": false,
      "workflow_json": null,
      "workdir_override": null,
      "max_turns_override": null
    }
    ```
  - Omit `execution_tier` to inherit the tier of `parent_chat_id`. Without a parent Chat, omission selects `"standard"`. An explicit tier always wins, including `"standard"` for a Work derived from a Boost or Pro Chat. Clients must preserve omission until the user chooses an override.
  - The daemon resolves the parent tier within the Work creation transaction. Chat's `spawn_work` uses the tier effective for that Chat turn. Unsupported tiers, reasoning efforts and callback policies fail validation. No tier grants additional permissions.
  - Optional `dispatch_spec` accepts `objective` and `context_brief` as strings, and `constraints`, `acceptance_criteria` and `artifact_ids` as string arrays. The initial prompt lists the supplied artifact IDs. This alone does not verify that the agent can read the file contents. Keep the initial desktop attachment control disabled until end-to-end file access is supported. For a running Work use `/inject`.
  - `budget_mode`: `{ "mode": "output_tokens", "limit": u64 }` | `{ "mode": "total_tokens", "limit": u64 }` | `{ "mode": "unlimited" }`.
- **`GET /v1/works/{id}`** -> `200 OK`: `{ "work": WorkRecord, "pending_approvals": [ PendingApprovalView, ... ] }`
- **`POST /v1/works/{id}/cancel`** -> `200 OK`: `{ "work": WorkRecord }`
  - Cancellation preserves a completed result or pending workspace review. A cancellation that arrives after some changes have reached the primary workspace can leave the Work paused for review. Check the returned record.
- **`POST /v1/works/{id}/resume`** explicitly continues a recoverable Work. Restart never schedules it automatically. Only `paused`, `interrupted_resumable` and `cancelled` are eligible. Desktop offers the first two. A checkpoint cannot make a failed or completed Work resumable. An interrupted rollback with a verified checkpoint can still permit a newly reviewed rollback on a failed Work.
  - An ordinary request can omit the body or send `{ "allow_workspace_drift": false, "inject_guidance": null }`. A successful request returns `200 OK` with `{ "work": WorkRecord }`.
  - A route change, failed direct writer or partial merge can require review. Check `work.phase` for `workspace_review_required` or `rollback_review_required`, `work.result.workspace_review_required` and the Diff's `workspace_review_required`. Any positive signal requires review, including after a restart has changed `paused` to `interrupted_resumable`. If the final review checkpoint could not be saved, the Work fails and the historical Diff may be stale. Resume and rollback against that older checkpoint are unavailable.
  - On a review stop, show the reason and the persisted Diff. After the user checks the files and expressly acknowledges the Diff, include `"reviewed_checkpoint": { "work_id": "work_123", "seq": 42, "sha256": "<full checkpoint_sha256 from the Diff>" }` in the resume or rollback body. The server checks all three fields against the same verified payload it uses for the operation. A missing acknowledgement returns `409 work_workspace_review_required`. A mismatched acknowledgement, a sequence regression or a changed digest at the same sequence returns `409 work_checkpoint_changed`. Invalidate stale confirmations and reload. A newer verified on-disk checkpoint can legitimately precede its SQLite update.
  - The default drift check returns `409 workspace_fingerprint_drift` for unexplained external edits. Registered rollbacks of the same Work and checkpoint can account for changed files only while every restored file still matches its original bytes or expected absence. An edit to a restored path fails even with `allow_workspace_drift=true`. The runtime checks the workspace and checkpoint again before dispatch. Paths excluded from the general scan receive independent content or absence checks at admission and on recheck. It removes acknowledged rollbacks from the resumed net ledger.
  - A Workflow resumes its frozen definition, role bindings, call stack, loop counters and valid completed stages. Missing or inconsistent recovery data, a changed sandbox or invalidated stage outputs yield `409 work_workflow_resume_invalid`. Allowing drift cannot repair a broken Workflow.
- **`POST /v1/works/{id}/inject`** (mid-flight steering guidance and/or additional uploaded artifacts/files):
  - Body (`WorkInjection`): `{ "message": "Prioritize lock-free reads", "artifact_ids": ["art_..."], "target_worker_id": null }`
  - Returns **`200 OK`** `{ "work_id": "...", "accepted": true }`.
- **`POST /v1/works/{id}/workers/{worker_id}/control`**
  - Body (`WorkerControlAction`): `{ "action": "pause" }` | `{ "action": "resume" }` | `{ "action": "cancel" }` | `{ "action": "steer", "guidance": "..." }`
  - Returns **`200 OK`** `{ "work_id": "...", "worker_id": "...", "applied": true }`.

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
  - SQLite migration `v4_rollback_checkpoint` binds acknowledged paths to their checkpoint sequence. The Work row also has to match the payload digest. Multiple successful selections on the same checkpoint accumulate. Historical unbound rows and new writes to the same path cannot explain drift on another checkpoint.
  - Admitted disk work and bookkeeping can continue after client disconnect. An I/O failure can leave a partially restored selection because independent filesystem writes have no cross-file transaction. For timeouts or ambiguous replies, verify the actual state before considering a new operation. A file's presence in the historical Diff alone says nothing about its current contents.

### 9.3 Multi-Client Rehydratable Approvals (`/v1/approvals`)

- **`GET /v1/approvals`** (query `?status=pending`, optional `work_id` and `chat_id`) -> `200 OK`: `{ "approvals": [ PendingApprovalView, ... ] }` (ordered FIFO by `seq ASC`). Only `pending` is supported. Omit unused filters.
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
GET /v1/events?work_state_events=true&since_seq=120 HTTP/1.1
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

| `event` (`type`) | Durable (`event_log`) | Description |
| :--- | :--- | :--- |
| `session_configured` | Yes | Session initialized (`session_id`, `model`, `cwd`) |
| `turn_started` | Yes | Turn started (`turn_id`) |
| `agent_reasoning_delta` | Live only | Streaming reasoning text (`delta`). A replay crossing a matching gap requires resync. |
| `agent_message_delta` | Ring only | Streaming assistant text delta (`delta`) |
| `agent_message` | Yes | Model message (`message`). May describe an intermediate step. Use the Chat terminal event and stored node to confirm a final answer (§7.3). |
| `tool_call_begin` | Yes | Tool invocation began (`call_id`, `tool_name`, `arguments_preview`) |
| `tool_call_end` | Yes | Tool invocation finished (`call_id`, `tool_name`, `success`, `duration_ms`, `output_preview`) |
| `approval_requested` | Yes | Non-blocking approval required (`approval_id`, `scope_id`, `call_id`, `tool_name`, `reason`, `summary`) |
| `approval_resolved` | Yes | Approval resolved (`approval_id`, `scope_id`, `call_id`, `decision`) |
| `desktop_lease_changed` | Ring only | Desktop lease acquired/released/emergency-stopped (`state`) |
| `resync_required` | Synthetic | Epoch mismatch, invalid or expired replay position, replay limit exceeded, a live-only gap in the requested scope, or lagging subscriber (`earliest_available_seq`, `latest_seq`, `reason`). Always handle before sequence de-duplication. Follow the snapshot procedure below. |
| `memory_conflict_detected` | Yes | Runtime detected conflict against `user_locked` or `L-A1` (`memory_id`, `layer`, `reason`) |
| `dream_lifecycle` | Yes | Dream run started/completed/cancelled/failed/budget_capped (`run_id`, `status`, `summary?`) |
| `work_notification` | Yes | L3 child Work reported back to parent Chat (`work_id`, `chat_id`, `status`, `summary`) |
| `work_state_changed` | Yes | Work status persisted (`work_id`, `status`). Requires `work_state_events=true` (§10.1). Coalesce refreshes of the matching list or selected Work. A worker's turn ending alone does not establish the Work's final status. |
| `chat_node_updated` | Yes | Chat tree node created/edited/branched/reverted/reacted (`chat_id`, `node_id`, `branch_id`, `kind`) |
| `orchestration_phase_changed` | Yes | Boost/Pro Work phase transition (`run_id`, `from_phase`, `to_phase`, `reason`) |
| `worker_lifecycle` | Yes | Worker spawned/running/paused/completed (`run_id`, `worker_id`, `archetype`, `status`, `phase`, `summary?`) |
| `gate_evaluated` | Yes | Heraclitus gate verdict (`run_id`, `gate_name`, `passed`, `score_bps`, `reason`) |
| `verification_recorded` | Yes | Independent verifier result (`run_id`, `route_id`, `verifier_id`, `passed`, `score_bps`, `workspace_remained_clean`, `summary`) |
| `plan_update` | Yes | Structured task plan updated |
| `token_count` | Ring/Durable | Incremental token usage (`input_tokens`, `output_tokens`, `cached_input_tokens`, `total_tokens`) |
| `warning` / `error` | Yes | Non-fatal warning or error message |
| `turn_aborted` | Yes | Turn aborted (`turn_id`, `reason`). A Chat abort leaves no intermediate assistant node for this turn. |
| `turn_complete` | Yes | Turn completed (`turn_id`, `last_agent_message?`, `usage`, `tool_calls_count`). For a Chat reply, the assistant node was committed before this event. |
| `shutdown_complete` | Yes | Session/daemon graceful shutdown |

**Chat reasoning.** Show `agent_reasoning_delta` in a collapsed, expandable section for the matching live Chat turn. The daemon broadcasts the text only to current subscribers. The replay ring retains a marker carrying scope and sequence with an empty payload. A matching replay across that marker returns a single `resync_required` and no partial history, even when the cursor needs a SQLite prefix. An unrelated scope can replay normally. A subscription skips the prefix already covered by replay or lag recovery.

The desktop limits each turn to 256 KiB, truncates at a UTF-8 boundary and flags gaps and truncation as incomplete. Completed turns share a FIFO cache of up to 32 entries and 1 MiB of allocated text. Keep the text in memory. Never backfill from a Work or an older `reasoning_text` field, log or persist it, or populate `/v1/thinking-threads` from it. New Chat nodes store no raw reasoning. Reading a legacy node omits this field and leaves the historical database bytes intact.

**Recovery procedure.** On `resync_required`, retain the subscription, invalidate stale reads and pause delivery to the UI. Buffer the live tail in a bounded queue with backpressure. Reopening after every snapshot can lose live-only deltas repeatedly. Pause writes that depend on stale state, keeping emergency stop available. Retain the applied cursor and hold the response epoch and `latest_seq` separately. For a selected Chat read the tree, then the outline and node window for the returned active branch. Also read the current Work list, the selected Work detail and Diff when applicable, pending approvals and desktop lease.

Validate the recovery generation and all object identities before committing. If the selection changes, even away and back, discard the old group's successes and errors. Restart for the current selection. Clear a missing selection only on a structured `404 not_found` whose `error.details.entity` and `id` match the selected Chat or Work exactly. Fetch the reduced group again. Keep the target on ordinary failure and retry with backoff. If daemon discovery changes, discard old-client responses and the uncommitted target, then negotiate with the replacement using the last applied cursor. Apply the complete group and the control frame’s `(response epoch, latest_seq)` together, then drain that subscription in order. Reconnect from the committed cursor if the stream closes. The new sequence may equal or fall below the previous one. Repeated recovery without an applied ordinary delta backs off from one to sixty seconds, even if the target advances.

Desktop caps a JSON GET at 10 MiB. Only a confirmed local size violation of the Chat tree, outline, window or selected Diff can replace that view with an error in the recovery group. Keep the Chat ID and park its draft without trusting the old branch. Clear oversized Diff confirmations and block resume and rollback. Continue recovering approvals and lease. Transport, parse and ownership failures reject the entire group.

REST snapshots carry no common `as_of_seq`. A snapshot can already include changes newer than the recovery target. Merge by stable identity where possible and refresh ambiguous state. A client cannot infer an atomic snapshot position or guarantee recovery of evicted ephemeral deltas.

### 10.4 Recommended SSE Client Pattern (`fetch` Streaming)

Use an authenticated streaming client. Browser clients can set the Bearer header with `fetch`. On every connection without an applied cursor, wait for successful SSE response headers before starting or refreshing authoritative REST reads. A lease can change after an early GET but before the subscription opens. The live stream will skip that change. Reject stale REST responses that would overwrite newer events or a changed selection. If the stream closes before the first applied event, repeat this startup procedure.

The following TypeScript sketches one **unfiltered** connection. `validatedFrames` implements §10.2 and preserves JSON `u64` values as `bigint` using a lossless parser. Converting an already rounded JavaScript `number` to `bigint` loses precision. The caller serializes connection attempts, retries failures with backoff and blocks reconnects while §10.3 recovery is pending.

```ts
type Cursor = { epoch: string | undefined; seq: bigint };
let applied: Cursor | undefined;

async function connectEvents(baseUrl: string, token: string, signal: AbortSignal) {
  const url = new URL("/v1/events", baseUrl);
  url.searchParams.set("work_state_events", "true");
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
- **Concurrency & Cancellation**: Executes on `ResourcePriority::Interactive` reserved fast slots so background Boost/Pro Work never starves typing completions. Dropping the HTTP connection or issuing a newer request with the same `editor_session_id` cancels any in-flight model call via `CancellationToken` (Latest-Wins).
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
