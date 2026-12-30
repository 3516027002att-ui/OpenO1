use std::cmp::Ordering;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use async_trait::async_trait;
use openo1_protocol::CapabilityKind;
use serde::Deserialize;
use serde_json::json;

use crate::context::ToolError;
use crate::context::ToolInvocation;
use crate::orchestrator::ApprovalRequirement;
use crate::registry::ToolHandler;
use crate::spec::FunctionToolSpec;
use crate::spec::ToolPayload;
use crate::spec::ToolResult;
use crate::spec::ToolSpec;

const DEFAULT_DEPTH: usize = 2;
const MAX_DEPTH: usize = 8;
const DEFAULT_OFFSET: usize = 1;
const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 500;

pub struct ListDirHandler;

#[derive(Deserialize)]
struct ListDirArgs {
    #[serde(default)]
    dir_path: Option<String>,
    #[serde(default)]
    depth: Option<usize>,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
}

fn parse_args(payload: &ToolPayload) -> Result<ListDirArgs, ToolError> {
    let ToolPayload::Function { arguments } = payload else {
        return Err(ToolError::RespondToModel(
            "list_dir expects JSON function arguments".to_string(),
        ));
    };
    if arguments.trim().is_empty() {
        return Ok(ListDirArgs {
            dir_path: None,
            depth: None,
            offset: None,
            limit: None,
        });
    }
    serde_json::from_str(arguments).map_err(|err| {
        ToolError::RespondToModel(format!("failed to parse list_dir arguments: {err}"))
    })
}

fn should_skip_dir(name: &str) -> bool {
    matches!(name, ".git" | "target" | "node_modules")
}

fn is_directory_link(entry: &fs::DirEntry, kind: fs::FileType) -> bool {
    kind.is_symlink() || (cfg!(windows) && kind.is_dir()
        && !entry.metadata().is_ok_and(|meta| !crate::project_file::linked(&meta)))
}

// Keep common names in the candidate itself. A long name retains its own
// allocation. Only traversable directories need the original filesystem
// path, which must not be reconstructed from the possibly lossy label.
// On 64-bit targets this leaves three bytes in a 24-byte entry for the
// length, leaf kind and variant tag. The ordinal stays a full usize.
const INLINE_BYTES: usize = 21;

#[derive(Clone, Copy)]
enum Leaf {
    File,
    Link,
    Directory,
}

enum Entry {
    Short {
        bytes: [u8; INLINE_BYTES],
        len: u8,
        kind: Leaf,
    },
    Long {
        name: Box<str>,
        kind: Leaf,
    },
    Descend(Box<(String, PathBuf)>),
}

impl Entry {
    fn leaf(name: String, kind: Leaf) -> Self {
        if name.len() > INLINE_BYTES {
            return Self::Long {
                name: name.into_boxed_str(),
                kind,
            };
        }
        let mut bytes = [0; INLINE_BYTES];
        bytes[..name.len()].copy_from_slice(name.as_bytes());
        Self::Short {
            bytes,
            len: name.len() as u8,
            kind,
        }
    }

    fn name(&self) -> &[u8] {
        match self {
            Self::Short { bytes, len, .. } => &bytes[..usize::from(*len)],
            Self::Long { name, .. } => name.as_bytes(),
            Self::Descend(dir) => dir.0.as_bytes(),
        }
    }

    fn directory(&self) -> Option<(&str, &Path)> {
        match self {
            Self::Descend(dir) => Some((&dir.0, &dir.1)),
            _ => None,
        }
    }

    fn render(&self, out: &mut String) {
        // The complete displayed UTF-8 name is copied, never a byte prefix.
        out.push_str(std::str::from_utf8(self.name()).expect("stored UTF-8 name"));
        match self {
            Self::Short { kind, .. } | Self::Long { kind, .. } => match kind {
                Leaf::File => {}
                Leaf::Link => out.push('@'),
                Leaf::Directory => out.push('/'),
            },
            Self::Descend(_) => out.push('/'),
        }
    }
}

struct Child {
    entry: Entry,
    ordinal: usize,
}

impl Child {
    // The byte order is str's order. Different non-UTF-8 names can have
    // identical labels, so preserve enumeration order across page boundaries.
    fn compare(&self, other: &Self) -> Ordering {
        self.entry
            .name()
            .cmp(other.entry.name())
            .then_with(|| self.ordinal.cmp(&other.ordinal))
    }
}

// The page is full. Keep exact totals without retaining, sorting or rendering
// siblings. Only directories that may be traversed need names and paths.
fn count_entries(root: &Path, depth: usize) -> std::io::Result<usize> {
    let mut count = 0usize;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        count = count.saturating_add(1);
        if depth > 1
            && kind.is_dir()
            && !is_directory_link(&entry, kind)
            && !should_skip_dir(&entry.file_name().to_string_lossy())
        {
            count = count.saturating_add(count_entries(&entry.path(), depth - 1)?);
        }
    }
    Ok(count)
}

fn retain_first(
    children: &mut Vec<Child>,
    keep: usize,
    depth: usize,
    deferred: &mut usize,
) -> std::io::Result<()> {
    // This pivot remains at keep - 1 while we append the next block. A
    // subsequent sibling with the same displayed name also sorts after it.
    children.select_nth_unstable_by(keep - 1, Child::compare);
    *deferred = deferred.saturating_add(children.len() - keep);
    for child in children.drain(keep..) {
        if let Some((_, path)) = child.entry.directory() {
            *deferred = deferred.saturating_add(count_entries(path, depth - 1)?);
        }
    }
    Ok(())
}

fn collect_entries(
    root: &Path,
    prefix: &mut String,
    depth: usize,
    state: &mut CollectionState,
) -> std::io::Result<()> {
    // Each sibling contributes at least one item to depth-first order. Its
    // descendants cannot bring a sibling beyond the first K into the page.
    let keep = state.end - state.total;
    debug_assert!(keep > 0);
    let mut children: Vec<Child> = Vec::new();
    let mut deferred = 0usize;
    for (ordinal, entry) in fs::read_dir(root)?.enumerate() {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .unwrap_or_else(|raw| raw.to_string_lossy().into_owned());
        let kind = entry.file_type()?;
        if deferred > 0 && name.as_bytes() >= children[keep - 1].entry.name() {
            deferred = deferred.saturating_add(1);
            if depth > 1 && kind.is_dir() && !is_directory_link(&entry, kind) && !should_skip_dir(&name) {
                deferred = deferred.saturating_add(count_entries(&entry.path(), depth - 1)?);
            }
            continue;
        }
        let entry = if is_directory_link(&entry, kind) {
            Entry::leaf(name, Leaf::Link)
        } else if kind.is_dir() && depth > 1 && !should_skip_dir(&name) {
            Entry::Descend(Box::new((name, entry.path())))
        } else if kind.is_dir() {
            Entry::leaf(name, Leaf::Directory)
        } else {
            Entry::leaf(name, Leaf::File)
        };
        children.push(Child { entry, ordinal });
        // Grow on demand, never reserve from a caller-provided offset.
        if children.len() == keep.saturating_mul(2) {
            retain_first(&mut children, keep, depth, &mut deferred)?;
        }
    }
    if children.len() > keep {
        retain_first(&mut children, keep, depth, &mut deferred)?;
    }

    // In a leaf directory each sibling contributes exactly one row. Skip a
    // deep page's leading rows without sorting or formatting the skipped names.
    let mut skip = 0;
    if state.total < state.start
        && children
            .iter()
            .all(|child| child.entry.directory().is_none())
    {
        skip = (state.start - state.total).min(children.len());
        if skip < children.len() {
            children.select_nth_unstable_by(skip, Child::compare);
        }
        state.total = state.total.saturating_add(skip);
    }
    children[skip..].sort_unstable_by(Child::compare);
    for child in &children[skip..] {
        if state.total >= state.start && state.total < state.end {
            state.selected.push_str(prefix);
            child.entry.render(&mut state.selected);
            state.selected.push('\n');
        }
        state.total = state.total.saturating_add(1);
        if let Some((name, path)) = child.entry.directory() {
            if state.total < state.end {
                let len = prefix.len();
                prefix.push_str(name);
                prefix.push('/');
                collect_entries(path, prefix, depth - 1, state)?;
                prefix.truncate(len);
            } else {
                state.total = state.total.saturating_add(count_entries(path, depth - 1)?);
            }
        }
    }
    // Deferred children belong strictly after the requested page. Counting
    // them earlier in state.total would shift the indices of retained rows.
    state.total = state.total.saturating_add(deferred);
    Ok(())
}

struct CollectionState {
    start: usize,
    end: usize,
    total: usize,
    selected: String,
}

impl CollectionState {
    fn new(offset: usize, limit: usize) -> Self {
        let start = offset.saturating_sub(1);
        Self {
            start,
            end: start.saturating_add(limit),
            total: 0,
            selected: String::new(),
        }
    }
}

#[async_trait]
impl ToolHandler for ListDirHandler {
    fn name(&self) -> &'static str {
        "list_dir"
    }

    fn capability(&self) -> Option<CapabilityKind> {
        Some(CapabilityKind::Workspace)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "list_dir".to_string(),
            description: "Lists directory entries in deterministic lexicographical order."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "dir_path": {
                        "type": "string",
                        "description": "Directory path to list (defaults to `.`)."
                    },
                    "depth": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_DEPTH,
                        "description": "Maximum traversal depth (default 2, max 8)."
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-indexed entry offset (default 1)."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_LIMIT,
                        "description": "Maximum entries to return (default 50, max 500)."
                    }
                },
                "additionalProperties": false
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _invocation: &ToolInvocation) -> bool {
        false
    }

    fn replay_class(&self, _invocation: &ToolInvocation) -> crate::registry::ReplayClass {
        crate::registry::ReplayClass::StatefulExternalRead
    }

    fn approval_requirement(
        &self,
        invocation: &ToolInvocation,
    ) -> Result<ApprovalRequirement, ToolError> {
        let args = parse_args(&invocation.payload)?;
        let raw = args.dir_path.as_deref().unwrap_or(".");
        let path = invocation.context.resolve_path(raw);
        if !invocation.context.is_read_allowed(&path) {
            return Ok(ApprovalRequirement::Forbidden {
                reason: format!("list_dir path '{}' is outside workspace", path.display()),
            });
        }
        Ok(ApprovalRequirement::Skip)
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args = parse_args(&invocation.payload)?;
        let raw_dir = args.dir_path.clone().unwrap_or_else(|| ".".to_string());
        let path = invocation.context.resolve_path(&raw_dir);
        if !invocation.context.is_read_allowed(&path) {
            return Err(ToolError::RespondToModel("目录已不在授权范围。".into()));
        }
        let depth = args.depth.unwrap_or(DEFAULT_DEPTH).clamp(1, MAX_DEPTH);
        let offset = args.offset.unwrap_or(DEFAULT_OFFSET).max(1);
        let limit = args.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);

        let entries = tokio::task::spawn_blocking(move || {
            if !path.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("not a directory: {}", path.display()),
                ));
            }
            let mut state = CollectionState::new(offset, limit);
            collect_entries(&path, &mut String::new(), depth, &mut state)?;
            Ok(state)
        })
        .await
        .map_err(|err| ToolError::Fatal(format!("list_dir task panicked: {err}")))?
        .map_err(|err| ToolError::RespondToModel(format!("failed to list directory: {err}")))?;

        let total = entries.total;
        if total == 0 {
            return Ok(ToolResult::ok(format!("Directory `{raw_dir}` is empty.")));
        }
        if offset > total {
            return Err(ToolError::RespondToModel(format!(
                "offset {offset} exceeds total entry count {total}"
            )));
        }

        let end = entries.end.min(total);
        let mut out = format!(
            "Directory: {raw_dir} (entries {offset}-{end} of {total})\n{}",
            entries.selected
        );
        out.truncate(out.trim_end_matches('\n').len());
        Ok(ToolResult::ok(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    // Reference the original stable, per-directory traversal independently
    // from the bounded selection and count-only paths.
    fn sorted_walk(root: &Path, prefix: &str, depth: usize, rows: &mut Vec<String>) {
        let mut entries: Vec<_> = fs::read_dir(root).unwrap().map(Result::unwrap).collect();
        entries.sort_by_key(|entry| entry.file_name().to_string_lossy().into_owned());
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            let kind = entry.file_type().unwrap();
            if kind.is_symlink() {
                rows.push(format!("{prefix}{name}@"));
            } else if kind.is_dir() {
                let rel = format!("{prefix}{name}/");
                rows.push(rel.clone());
                if depth > 1 && !matches!(name.as_str(), ".git" | "target" | "node_modules") {
                    sorted_walk(&entry.path(), &rel, depth - 1, rows);
                }
            } else {
                rows.push(format!("{prefix}{name}"));
            }
        }
    }

    fn compare_pages(root: &Path, depth: usize) {
        let mut expected = Vec::new();
        sorted_walk(root, "", depth, &mut expected);
        for (offset, limit) in [
            (1, 1),
            (1, 3),
            (2, 1),
            (3, 2),
            (5, 3),
            (expected.len().max(1), 2),
            (expected.len() + 1, 1),
            (1, MAX_LIMIT),
            (usize::MAX, MAX_LIMIT),
        ] {
            let mut state = CollectionState::new(offset, limit);
            let mut prefix = String::new();
            collect_entries(root, &mut prefix, depth, &mut state).unwrap();
            assert!(prefix.is_empty());
            assert_eq!(state.total, expected.len());
            let mut page = String::new();
            for row in expected.iter().skip(offset - 1).take(limit) {
                page.push_str(row);
                page.push('\n');
            }
            assert_eq!(
                state.selected, page,
                "depth={depth}, offset={offset}, limit={limit}"
            );
        }
    }

    #[test]
    fn mixed_name_lengths_and_utf8_boundaries_match_stable_walk() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let shared = "a".repeat(INLINE_BYTES);
        for end in ["", "a", "ab", "z", "目录"] {
            fs::write(root.join(format!("{shared}{end}")), b"").unwrap();
        }
        for size in INLINE_BYTES - 1..=INLINE_BYTES + 1 {
            let name = format!("{}文", "b".repeat(size - "文".len()));
            fs::write(root.join(name), b"").unwrap();
        }
        let nested = root.join(format!("{shared}b"));
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("子项"), b"").unwrap();
        compare_pages(root, 1);
        compare_pages(root, 2);
    }

    #[test]
    fn selection_uses_full_ordinal_for_equal_labels_across_entry_kinds() {
        for name in ["�".to_owned(), "�".repeat(INLINE_BYTES)] {
            let mut children = vec![
                Child {
                    entry: Entry::leaf(name.clone(), Leaf::File),
                    ordinal: usize::MAX,
                },
                Child {
                    entry: Entry::Descend(Box::new((name.clone(), PathBuf::new()))),
                    ordinal: 1,
                },
                Child {
                    entry: Entry::leaf(name.clone(), Leaf::Link),
                    ordinal: 0,
                },
            ];
            let mut deferred = 0;
            retain_first(&mut children, 2, 2, &mut deferred).unwrap();
            assert_eq!(deferred, 1);
            assert_eq!(children[0].ordinal, 0);
            assert_eq!(children[1].ordinal, 1);
            let mut rendered = String::new();
            children[0].entry.render(&mut rendered);
            children[1].entry.render(&mut rendered);
            assert_eq!(rendered, format!("{name}@{name}/"));
        }
    }

    #[test]
    fn bounded_pages_and_count_only_subtrees_match_full_stable_walk() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        compare_pages(root, 1);
        for path in [
            "z/m/n/leaf",
            "z/node_modules/invisible",
            "a/target/invisible",
            "a/one",
            "a/three",
            "a/two",
            ".git/objects/invisible",
            "target/invisible",
            "node_modules/invisible",
            "b",
            "a.txt",
            "中文",
        ] {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"").unwrap();
        }
        for depth in [1, 2, 4, MAX_DEPTH] {
            compare_pages(root, depth);
        }
    }

    #[cfg(unix)]
    #[test]
    fn lossy_name_ties_keep_enumeration_order_and_links_are_never_followed() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::symlink;
        let dir = tempdir().unwrap();
        let root = dir.path();
        let sub = root.join(OsStr::from_bytes(b"\xff"));
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("nested"), b"").unwrap();
        fs::write(root.join(OsStr::from_bytes(b"\xfe")), b"").unwrap();
        symlink(root, root.join(OsStr::from_bytes(b"\xfd"))).unwrap();
        compare_pages(root, 1);
        compare_pages(root, MAX_DEPTH);
    }
}
