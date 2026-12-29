# Third-Party Notices

This repository incorporates and adapts components derived from **OpenAI Codex**
(`https://github.com/openai/codex`), licensed under the **Apache License, Version 2.0**.

- Upstream repository: `https://github.com/openai/codex`
- Pinned upstream commit: `74d685f14c11ba00b6e2b53e727348cf23be168d`
- Upstream copyright: `Copyright 2025 OpenAI`

## Adapted / Ported Components

1. `crates/apply-patch` (`openo1-apply-patch`)
   - Derived from `codex-rs/apply-patch` (`parser.rs`, `streaming_parser.rs`,
     `seek_sequence.rs`, `text_file.rs`, `file_update.rs`, `lib.rs`).
2. `crates/protocol/src/truncation.rs` and `crates/protocol/src/plan.rs`
   - Derived from `codex-rs/utils/string/src/truncate.rs`,
     `codex-rs/utils/output-truncation`, and `codex-rs/protocol`.
3. `crates/tools` (`openo1-tools`)
   - Includes `assets/apply_patch.lark` copied from
     `codex-rs/core/assets/tools/apply_patch.lark`.
   - Tool routing, approval orchestration, parallel/mutating execution gating,
     and handler specs (`apply_patch`, `exec_command`, `shell_command`,
     `update_plan`) adapted from `codex-rs/core/src/tools` and
     `codex-rs/shell-command`.
4. `crates/core` (`openo1-core`)
   - Submission queue, turn execution loop, and call/output history pairing
     adapted from `codex-rs/core/src/session` (`submission.rs`, `session.rs`,
     `turn.rs`) and `codex-rs/core/src/context_manager` (`history.rs`,
     `normalize.rs`).

All modifications and OpenO1-specific extensions are also provided under the
terms of the Apache License, Version 2.0.

---

# OpenUI (`thesysdev/openui`)

`crates/openui` (`openo1-openui`) implements OpenUI Lang semantics aligned with
**OpenUI** (`https://github.com/thesysdev/openui`), licensed under the **MIT License**.

- Upstream repository: `https://github.com/thesysdev/openui`
- Pinned upstream baseline commit: `b9ed7d22afcdb964241ae584d20343eef964e049`
- Specification targets: `spec/language.md` 1.1, `spec/prompt.md` 1.0,
  `@openuidev/lang-core` 1.4.2.

No JavaScript runtime or Cloud Bundle script execution (`]]>openui:scripts` /
`openui-js`) is included in OpenO1.
