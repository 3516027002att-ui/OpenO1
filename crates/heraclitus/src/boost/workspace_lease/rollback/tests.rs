use super::*;
use tempfile::{TempDir, tempdir};

struct Fixture {
    root: TempDir,
    _runtime: TempDir,
    artifacts: ArtifactStore,
    ledger: WorkFileChangeLedger,
}

impl Fixture {
    fn new() -> Self {
        let runtime = tempdir().unwrap();
        let artifacts = ArtifactStore::new(runtime.path().join("artifacts")).unwrap();
        let mut fixture = Self {
            root: tempdir().unwrap(),
            _runtime: runtime,
            artifacts,
            ledger: WorkFileChangeLedger::new("work"),
        };
        for rel in ["a", "b", "c", "d"] {
            let before = (rel != "b").then_some(b"before".as_slice());
            fixture
                .ledger
                .record_change(
                    fixture.root.path(),
                    rel,
                    before,
                    Some(b"after"),
                    &fixture.artifacts,
                )
                .unwrap();
            fixture.write(rel, if rel == "d" { "before" } else { "after" });
        }
        fixture
    }

    fn write(&self, path: &str, text: &str) {
        fs::write(self.root.path().join(path), text).unwrap();
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.root.path().join(path)).unwrap()
    }

    fn plan(&self, reviewed: Option<&[RollbackConflict]>) -> Plan<'_> {
        Plan::prepare(
            self.root.path(),
            &self.artifacts,
            &self.ledger.work_id,
            self.ledger.entries.values().collect(),
            reviewed,
        )
        .unwrap()
    }
}

#[test]
fn changed_clean_target_aborts_the_batch_before_any_writes() {
    let fixture = Fixture::new();
    let mut plan = fixture.plan(None);
    fixture.write("d", "editor");
    assert!(matches!(
        plan.verify_all(),
        Err(LeaseError::RollbackConflictsChanged)
    ));
    drop(plan);
    assert_eq!(fixture.read("a"), "after");
    assert_eq!(fixture.read("b"), "after");
    assert_eq!(fixture.read("d"), "editor");
    assert_eq!(fs::read_dir(fixture.root.path()).unwrap().count(), 4);
}

#[cfg(windows)]
#[test]
fn reject_windows_drive_components_streams_and_aliases_before_path_traversal() {
    let root = tempdir().unwrap();
    for rel in [
        "nested/C:file",
        "nested/file:stream",
        "alias./file",
        "alias /file",
    ] {
        assert!(normalize_rel_path(root.path(), rel).is_err(), "{rel}");
    }
}

#[test]
fn late_edit_blocks_each_operation_and_keeps_only_real_receipts() {
    for path in ["a", "b", "c", "d"] {
        let fixture = Fixture::new();
        let mut plan = fixture.plan(None);
        plan.verify_all().unwrap();
        fixture.write(path, if path == "d" { "editor" } else { "other" });
        let result = plan.apply();
        assert_eq!(
            fixture.read(path),
            if path == "d" { "editor" } else { "other" }
        );
        if path == "a" {
            assert!(matches!(result, Err(LeaseError::RollbackConflictsChanged)));
            assert_eq!(fixture.read("b"), "after");
            continue;
        }
        let Err(LeaseError::RollbackPartial(partial)) = result else {
            panic!("late change to {path} must stop the rollback");
        };
        assert_eq!(partial.failed_path.as_deref(), Some(path));
        assert_eq!(partial.work_id, "work");
        assert_eq!(partial.reason, RollbackStopReason::Conflict);
        assert!(partial.forced_conflicts.is_empty());
        assert_eq!(fixture.read("a"), "before");
        if path == "d" {
            assert_eq!(partial.restored_files, ["a", "c"]);
            assert_eq!(fixture.read("c"), "before");
        } else {
            assert_eq!(partial.restored_files, ["a"]);
        }
        if path == "b" {
            assert!(partial.deleted_files.is_empty());
            assert_eq!(fixture.read("c"), "after");
        } else {
            assert_eq!(partial.deleted_files, ["b"]);
            assert!(!fixture.root.path().join("b").exists());
        }
    }
}

#[test]
fn reviewed_force_never_overwrites_a_new_edit_or_claims_an_unapplied_conflict() {
    let fixture = Fixture::new();
    fixture.write("a", "reviewed");
    fixture.write("c", "reviewed");
    let Err(LeaseError::RollbackConflict { conflicts }) =
        fixture
            .ledger
            .rollback_cas(fixture.root.path(), &fixture.artifacts, None, false)
    else {
        panic!("expected conflicts");
    };
    assert_eq!(conflicts.len(), 2);
    let mut plan = fixture.plan(Some(&conflicts));
    plan.verify_all().unwrap();
    fixture.write("c", "unseen!!");
    let Err(LeaseError::RollbackPartial(partial)) = plan.apply() else {
        panic!("reviewed force must stop on changed content");
    };
    assert_eq!(partial.forced_conflicts, conflicts[..1]);
    assert_eq!(partial.failed_path.as_deref(), Some("c"));
    assert_eq!(partial.restored_files, ["a"]);
    assert_eq!(partial.deleted_files, ["b"]);
    assert_eq!(fixture.read("c"), "unseen!!");
}

#[test]
fn changed_staged_image_is_never_published() {
    let fixture = Fixture::new();
    let mut plan = fixture.plan(None);
    plan.verify_all().unwrap();
    fs::write(plan.targets[2].replacement.as_ref().unwrap(), b"broken").unwrap();
    let Err(LeaseError::RollbackPartial(partial)) = plan.apply() else {
        panic!("tampered staging must stop publication");
    };
    assert_eq!(partial.reason, RollbackStopReason::Conflict);
    assert_eq!(partial.failed_path.as_deref(), Some("c"));
    assert_eq!(partial.restored_files, ["a"]);
    assert_eq!(partial.deleted_files, ["b"]);
    assert_eq!(fixture.read("c"), "after");
}

#[test]
fn final_validation_rechecks_applied_and_skipped_paths_even_after_the_scan() {
    for path in ["a", "b", "d"] {
        let fixture = Fixture::new();
        let mut plan = fixture.plan(None);
        plan.verify_all().unwrap();
        let applied = plan.apply().unwrap();
        let snapshot = WorkspaceCleanlinessSnapshot::capture_verified(fixture.root.path());
        fixture.write(path, "editor");
        let Err(LeaseError::RollbackPartial(partial)) = applied.finish(snapshot) else {
            panic!("change to {path} must invalidate the result");
        };
        assert_eq!(partial.failed_path.as_deref(), Some(path));
        assert_eq!(partial.reason, RollbackStopReason::Conflict);
        assert_eq!(partial.restored_files, ["a", "c"]);
        assert_eq!(partial.deleted_files, ["b"]);
        assert_eq!(fixture.read(path), "editor");
    }
}

#[test]
fn final_scan_must_see_ordinary_files_even_if_they_reappear_before_validation() {
    let fixture = Fixture::new();
    let mut plan = fixture.plan(None);
    plan.verify_all().unwrap();
    let applied = plan.apply().unwrap();
    fs::remove_file(fixture.root.path().join("d")).unwrap();
    let snapshot = WorkspaceCleanlinessSnapshot::capture_verified(fixture.root.path());
    fixture.write("d", "before");
    let Err(LeaseError::RollbackPartial(partial)) = applied.finish(snapshot) else {
        panic!("the fingerprint missed a selected file");
    };
    assert_eq!(partial.failed_path.as_deref(), Some("d"));
    assert_eq!(partial.reason, RollbackStopReason::Conflict);
    assert_eq!(partial.restored_files, ["a", "c"]);
    assert_eq!(partial.deleted_files, ["b"]);
}

#[test]
fn ignored_directories_match_the_scanner_but_still_require_live_checks() {
    for edit in [false, true] {
        let mut fixture = Fixture::new();
        let root = fixture.root.path();
        for rel in ["src/target", "targets/file", "pkg/target/file"] {
            fs::create_dir_all(root.join(rel).parent().unwrap()).unwrap();
            fixture.write(rel, "after");
            fixture
                .ledger
                .record_change(
                    root,
                    rel,
                    Some(b"before"),
                    Some(b"after"),
                    &fixture.artifacts,
                )
                .unwrap();
        }
        let mut plan = fixture.plan(None);
        plan.verify_all().unwrap();
        let applied = plan.apply().unwrap();
        let snapshot = WorkspaceCleanlinessSnapshot::capture_verified(root).unwrap();
        assert!(snapshot.files.contains_key("src/target"));
        assert!(snapshot.files.contains_key("targets/file"));
        assert!(!snapshot.files.contains_key("pkg/target/file"));
        if edit {
            fixture.write("pkg/target/file", "editor");
            let Err(LeaseError::RollbackPartial(partial)) = applied.finish(Ok(snapshot)) else {
                panic!("the live check must include ignored targets");
            };
            assert_eq!(partial.failed_path.as_deref(), Some("pkg/target/file"));
            assert_eq!(partial.reason, RollbackStopReason::Conflict);
        } else {
            let result = applied.finish(Ok(snapshot)).unwrap();
            assert_eq!(result.skipped_already_clean, ["d"]);
            assert_eq!(fixture.read("pkg/target/file"), "before");
        }
    }
}

#[test]
fn missing_staged_file_after_a_write_is_an_io_interruption() {
    let fixture = Fixture::new();
    let mut plan = fixture.plan(None);
    plan.verify_all().unwrap();
    fs::remove_file(plan.targets[2].replacement.as_ref().unwrap()).unwrap();
    let Err(LeaseError::RollbackPartial(partial)) = plan.apply() else {
        panic!("lost staging must preserve earlier receipts");
    };
    assert_eq!(partial.reason, RollbackStopReason::Io);
    assert_eq!(partial.failed_path.as_deref(), Some("c"));
    assert_eq!(partial.restored_files, ["a"]);
    assert_eq!(partial.deleted_files, ["b"]);
    assert_eq!(fixture.read("c"), "after");
}

#[cfg(unix)]
#[test]
fn symlink_replacing_a_clean_file_is_never_accepted_as_clean() {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new();
    let outside = tempdir().unwrap();
    let file = outside.path().join("file");
    fs::write(&file, b"before").unwrap();
    let mut plan = fixture.plan(None);
    plan.verify_all().unwrap();
    let clean = fixture.root.path().join("d");
    fs::remove_file(&clean).unwrap();
    symlink(&file, &clean).unwrap();
    let Err(LeaseError::RollbackPartial(partial)) = plan.apply() else {
        panic!("link with matching bytes must be rejected");
    };
    assert_eq!(partial.failed_path.as_deref(), Some("d"));
    assert_eq!(partial.reason, RollbackStopReason::Conflict);
    assert_eq!(fs::read(file).unwrap(), b"before");
    assert!(clean.is_symlink());
}

#[cfg(unix)]
#[test]
fn cleanup_does_not_follow_a_replaced_parent_to_an_external_file() {
    use std::os::unix::fs::symlink;
    let mut fixture = Fixture::new();
    let outside = tempdir().unwrap();
    let root = fixture.root.path();
    fixture
        .ledger
        .record_change(
            root,
            "nested/file",
            Some(b"before"),
            None,
            &fixture.artifacts,
        )
        .unwrap();
    let mut plan = fixture.plan(None);
    let staged = plan.targets.last().unwrap().replacement.as_ref().unwrap();
    let decoy = outside.path().join(staged.file_name().unwrap());
    fs::write(&decoy, b"external").unwrap();
    fs::rename(root.join("nested"), root.join("moved")).unwrap();
    symlink(outside.path(), root.join("nested")).unwrap();
    assert!(matches!(
        plan.verify_all(),
        Err(LeaseError::RollbackConflictsChanged)
    ));
    drop(plan);
    assert_eq!(fs::read(decoy).unwrap(), b"external");
    assert!(root.join("nested").is_symlink());
    assert!(!outside.path().join("file").exists());
}
