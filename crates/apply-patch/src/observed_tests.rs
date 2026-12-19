use std::sync::Mutex;

use tempfile::tempdir;

use super::*;

#[derive(Debug, PartialEq, Eq)]
struct Receipt(PathBuf, Option<Vec<u8>>, Option<Vec<u8>>);

#[derive(Default)]
struct Receipts(Mutex<Vec<Receipt>>);

impl PatchObserver for Receipts {
    fn on_write(&self, path: &Path, before: Option<&[u8]>, after: Option<&[u8]>) {
        assert!(path.is_absolute());
        self.0.lock().unwrap().push(Receipt(
            path.to_owned(),
            before.map(<[u8]>::to_vec),
            after.map(<[u8]>::to_vec),
        ));
    }
}

fn add(path: &str, contents: &str) -> Hunk {
    Hunk::AddFile {
        path: path.into(),
        contents: contents.into(),
    }
}

#[test]
fn receipts_use_each_committed_preimage_including_empty_and_binary_files() {
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let old = root.join("old.bin");
    let new = root.join("new").join("empty");
    let deleted = root.join("deleted.bin");
    fs::write(&old, [0xff, 0x00]).unwrap();
    fs::write(&deleted, [0xfe, 0x01]).unwrap();
    let receipts = Receipts::default();
    let hunks = [
        add("new/empty", ""),
        add("new/empty", "second"),
        add("old.bin", "first"),
        Hunk::DeleteFile {
            path: "old.bin".into(),
        },
        Hunk::DeleteFile {
            path: "deleted.bin".into(),
        },
    ];
    let summary = apply_hunks_with_observer(&hunks, &root, Some(&receipts)).unwrap();
    assert!(summary.unified_diff.is_empty());
    assert_eq!(fs::read(&new).unwrap(), b"second");
    assert!(!old.exists() && !deleted.exists());
    assert_eq!(
        receipts.0.into_inner().unwrap(),
        [
            Receipt(new.clone(), None, Some(vec![])),
            Receipt(new, Some(vec![]), Some(b"second".to_vec())),
            Receipt(old.clone(), Some(vec![0xff, 0x00]), Some(b"first".to_vec())),
            Receipt(old, Some(b"first".to_vec()), None),
            Receipt(deleted, Some(vec![0xfe, 0x01]), None),
        ]
    );
}

#[test]
fn move_receipts_preserve_crlf_and_overwritten_destination_in_disk_order() {
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let src = root.join("src");
    let dst = root.join("dst");
    fs::write(&src, b"before\r\n").unwrap();
    fs::write(&dst, b"\xff").unwrap();
    let patch = parse_patch(
        "*** Begin Patch\n*** Update File: src\n*** Move to: dst\n@@\n-before\n+after\n*** End Patch",
    ).unwrap();
    let receipts = Receipts::default();
    apply_hunks_with_observer(&patch.hunks, &root, Some(&receipts)).unwrap();
    assert_eq!(fs::read(&dst).unwrap(), b"after\r\n");
    assert!(!src.exists());
    assert_eq!(
        receipts.0.into_inner().unwrap(),
        [
            Receipt(dst, Some(vec![0xff]), Some(b"after\r\n".to_vec())),
            Receipt(src, Some(b"before\r\n".to_vec()), None),
        ]
    );
}

#[test]
fn self_move_is_a_single_in_place_update() {
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let src = root.join("source");
    fs::write(&src, b"old\n").unwrap();
    let patch = parse_patch(
        "*** Begin Patch\n*** Update File: source\n*** Move to: ./source\n@@\n-old\n+new\n*** End Patch",
    ).unwrap();
    let receipts = Receipts::default();
    apply_hunks_with_observer(&patch.hunks, &root, Some(&receipts)).unwrap();
    assert_eq!(fs::read(&src).unwrap(), b"new\n");
    assert_eq!(
        receipts.0.into_inner().unwrap(),
        [Receipt(
            src,
            Some(b"old\n".to_vec()),
            Some(b"new\n".to_vec())
        )]
    );
}

#[test]
fn no_receipt_on_preparation_error_then_previous_receipt_survives_commit_error() {
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let receipts = Receipts::default();
    let earlier = root.join("earlier");
    let hunks = [
        add("earlier", "new"),
        Hunk::DeleteFile {
            path: "missing".into(),
        },
    ];
    assert!(apply_hunks_with_observer(&hunks, &root, Some(&receipts)).is_err());
    assert!(!earlier.exists());
    assert!(receipts.0.lock().unwrap().is_empty());

    fs::create_dir(root.join("directory")).unwrap();
    let hunks = [add("earlier", "new"), add("directory", "unreachable")];
    assert!(apply_hunks_with_observer(&hunks, &root, Some(&receipts)).is_err());
    assert!(root.join("directory").is_dir());
    assert_eq!(fs::read(&earlier).unwrap(), b"new");
    assert_eq!(
        receipts.0.into_inner().unwrap(),
        [Receipt(earlier, None, Some(b"new".to_vec()))]
    );
}

#[test]
fn failed_write_reports_only_the_committed_prefix_even_when_empty() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("file");
    for n in [0, 2] {
        let mut sink = [0; 2];
        let receipts = Receipts::default();
        let error = write_observed_contents(&mut sink[..n], &path, Some(b"old"), b"new", &receipts)
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WriteZero);
        assert_eq!(&sink[..n], &b"new"[..n]);
        assert_eq!(
            receipts.0.into_inner().unwrap(),
            [Receipt(
                path.clone(),
                Some(b"old".to_vec()),
                Some(sink[..n].to_vec())
            )]
        );
    }
}

#[test]
fn verified_paths_reject_changed_or_reordered_targets_before_any_write() {
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::write(root.join("src"), b"old\n").unwrap();
    fs::write(root.join("dst"), b"untouched\n").unwrap();
    let patch = parse_patch(
        "*** Begin Patch\n*** Add File: first\n+new\n*** Update File: src\n*** Move to: dst\n@@\n-old\n+new\n*** End Patch",
    ).unwrap();
    let approved = verify_patch_paths(&patch.hunks, &root, &[]).unwrap();
    let receipts = Receipts::default();
    let mut swapped = approved.clone();
    swapped.swap(1, 2);
    let mut changed = approved.clone();
    changed[2] = root.join("other");
    let mut extra = approved.clone();
    extra.push(root.join("extra"));
    for paths in [&swapped[..], &changed, &extra, &approved[..2]] {
        assert!(matches!(
            apply_hunks_with_verified_paths(&patch.hunks, &root, paths, Some(&receipts)),
            Err(ApplyPatchError::TargetChanged)
        ));
    }
    assert!(receipts.0.into_inner().unwrap().is_empty());
    assert!(!root.join("first").exists());
    assert_eq!(fs::read(root.join("src")).unwrap(), b"old\n");
    assert_eq!(fs::read(root.join("dst")).unwrap(), b"untouched\n");
}

#[test]
fn relative_cwd_resolves_new_files_under_the_absolute_workspace() {
    let root = Path::new(".");
    let target = resolve_target_path(root, Path::new("new-uncreated-dir/file"));
    assert_eq!(
        target,
        root.canonicalize()
            .unwrap()
            .join("new-uncreated-dir")
            .join("file")
    );
    assert!(is_within_allowed_roots(&target, &[root.to_owned()]));
    assert!(!is_within_allowed_roots(
        &resolve_target_path(root, Path::new("../sibling")),
        &[root.to_owned()],
    ));
}
