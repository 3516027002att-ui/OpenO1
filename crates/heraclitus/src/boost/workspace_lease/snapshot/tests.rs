use super::*;
use tempfile::tempdir;

fn pair(bytes: &[u8]) -> (String, String) {
    let digest = sha256_hex(bytes);
    (format!("art_{}", &digest[..16]), digest)
}

#[test]
fn receipts_arriving_during_archival_survive_even_if_ineligible_or_net_zero() {
    let dir = tempdir().unwrap();
    let store = ArtifactStore::new(dir.path().join("store")).unwrap();
    let mut ledger = WorkFileChangeLedger::new("test");
    let mut before = BTreeMap::new();
    let mut current = BTreeMap::new();
    for path in ["changed", "removed", "new", "scan"] {
        fs::write(dir.path().join(path), b"measured").unwrap();
        current.insert(path.to_owned(), sha256_hex(b"measured"));
    }
    for path in ["changed", "removed"] {
        before.insert(path.to_owned(), sha256_hex(b"earlier"));
        ledger.record_change_pairs(path, None, Some(pair(b"earlier")));
        ledger.entries.get_mut(path).unwrap().rollback_eligible = false;
    }
    let mut visits = 0;
    WorkFileChangeLedger::reconcile_snapshot_files(
        dir.path(),
        &before,
        &current,
        &Default::default(),
        &store,
        |visit| {
            visits += 1;
            if visits == 2 {
                // Deterministic scheduling point after unlocked file I/O.
                assert_eq!(fs::read_dir(store.root_dir()).unwrap().count(), 1);
                ledger.record_change_pairs("new", None, Some(pair(b"receipt")));
                ledger.record_change_pairs(
                    "changed",
                    Some(pair(b"earlier")),
                    Some(pair(b"receipt")),
                );
                ledger.record_change_pairs("removed", Some(pair(b"earlier")), None);
                ledger.record_change_pairs("unrelated", None, Some(pair(b"another")));
            }
            visit(&mut ledger);
            Ok(())
        },
        |_, _| {},
    )
    .unwrap();
    assert_eq!(visits, 2);
    assert_eq!(ledger.len(), 4);
    assert_eq!(
        ledger.entries["new"].after_sha256,
        Some(sha256_hex(b"receipt"))
    );
    assert!(ledger.entries["new"].rollback_eligible);
    assert!(ledger.entries["unrelated"].rollback_eligible);
    assert!(!ledger.entries["changed"].rollback_eligible);
    assert_eq!(
        ledger.entries["changed"].after_sha256,
        Some(sha256_hex(b"receipt"))
    );
    assert!(!ledger.entries.contains_key("removed"));
    assert!(!ledger.entries["scan"].rollback_eligible);
}

#[test]
fn mixed_scan_keeps_order_earliest_before_and_empty_files_without_storing_drift() {
    let dir = tempdir().unwrap();
    let store = ArtifactStore::new(dir.path().join("store")).unwrap();
    let mut ledger = WorkFileChangeLedger::new("work");
    let empty = store.put_bytes("before", b"").unwrap();
    let old = store.put_bytes("before", b"old").unwrap();
    let originals = BTreeMap::from([("a".into(), pair(b"")), ("z".into(), pair(b"old"))]);
    let before = BTreeMap::from([
        ("a".into(), empty.sha256.clone()),
        ("same".into(), old.sha256.clone()),
        ("z".into(), old.sha256.clone()),
    ]);
    let current = BTreeMap::from([
        ("b".into(), empty.sha256.clone()),
        ("drift".into(), sha256_hex(b"measured")),
        ("same".into(), old.sha256.clone()),
        ("z".into(), sha256_hex(b"next")),
    ]);
    for (path, bytes) in [("b", ""), ("drift", "unrelated"), ("z", "next")] {
        fs::write(dir.path().join(path), bytes).unwrap();
    }
    let paths = ledger
        .record_snapshot_files(dir.path(), &before, &current, &originals, &store)
        .unwrap();
    assert_eq!(paths, ["b", "drift", "z", "a"]);
    assert_eq!(
        ledger.entries["a"].before_artifact_id,
        Some(empty.artifact_id.clone())
    );
    assert_eq!(ledger.entries["a"].after_sha256, None);
    assert_eq!(
        ledger.entries["b"].after_artifact_id,
        Some(empty.artifact_id)
    );
    assert_eq!(ledger.entries["drift"].after_artifact_id, None);
    assert_eq!(
        ledger.entries["drift"].after_sha256,
        Some(sha256_hex(b"measured"))
    );
    assert!(store.read_bytes(&pair(b"unrelated").0).is_err());
    let mut next = current.clone();
    next.remove("b");
    next.insert("z".into(), sha256_hex(b"third"));
    fs::write(dir.path().join("z"), b"third").unwrap();
    ledger
        .record_snapshot_files(dir.path(), &current, &next, &Default::default(), &store)
        .unwrap();
    assert!(!ledger.entries.contains_key("b"));
    assert_eq!(
        ledger.entries["z"].before_artifact_id,
        Some(old.artifact_id)
    );
    assert_eq!(ledger.entries["z"].after_sha256, Some(sha256_hex(b"third")));
    assert!(
        ledger
            .entries
            .values()
            .all(|entry| !entry.rollback_eligible)
    );
}

#[test]
fn unchanged_maps_take_no_ledger_lock_and_protected_batches_need_no_io() {
    let dir = tempdir().unwrap();
    let store = ArtifactStore::new(dir.path().join("store")).unwrap();
    let missing = dir.path().join("missing");
    let mut ledger = WorkFileChangeLedger::new("test");
    let mut after = BTreeMap::new();
    for i in 0..(BATCH_SIZE * 2 + 1) {
        let path = format!("file-{i:04}");
        ledger.record_change_pairs(&path, None, Some(pair(b"receipt")));
        after.insert(path, sha256_hex(b"editor"));
    }
    let mut visits = 0;
    let mut differences = 0;
    for before in [&after, &BTreeMap::new()] {
        WorkFileChangeLedger::reconcile_snapshot_files(
            &missing,
            before,
            &after,
            &Default::default(),
            &store,
            |visit| {
                visits += 1;
                visit(&mut ledger);
                Ok(())
            },
            |_, _| differences += 1,
        )
        .unwrap();
    }
    assert_eq!(visits, 3);
    assert_eq!(differences, after.len());
    assert!(ledger.entries.values().all(|e| e.rollback_eligible));
    assert_eq!(fs::read_dir(store.root_dir()).unwrap().count(), 0);
}

#[test]
fn interrupted_scan_does_not_resurrect_a_net_zero_receipt_in_the_next_batch() {
    let dir = tempdir().unwrap();
    let store = ArtifactStore::new(dir.path().join("store")).unwrap();
    let mut ledger = WorkFileChangeLedger::new("test");
    let mut after = BTreeMap::new();
    for i in 0..BATCH_SIZE {
        let path = format!("file-{i:04}");
        ledger.record_change_pairs(&path, None, Some(pair(b"receipt")));
        after.insert(path, sha256_hex(b"editor"));
    }
    after.insert("z".into(), sha256_hex(b"transient"));
    let mut visits = 0;
    let result = WorkFileChangeLedger::reconcile_snapshot_files(
        dir.path(),
        &Default::default(),
        &after,
        &Default::default(),
        &store,
        |visit| {
            visits += 1;
            if visits == 2 {
                ledger.record_change_pairs("z", None, Some(pair(b"transient")));
                ledger.record_change_pairs("z", Some(pair(b"transient")), None);
                return Err(std::io::Error::from(std::io::ErrorKind::Interrupted).into());
            }
            visit(&mut ledger);
            Ok(())
        },
        |_, _| {},
    );
    assert!(
        matches!(result, Err(LeaseError::Io(err)) if err.kind() == std::io::ErrorKind::Interrupted)
    );
    assert_eq!(visits, 2);
    assert_eq!(ledger.len(), BATCH_SIZE);
    assert!(!ledger.entries.contains_key("z"));
}

#[test]
fn archive_failure_never_replaces_a_receipt_or_publishes_the_failed_batch() {
    let dir = tempdir().unwrap();
    let store = ArtifactStore::new(dir.path().join("store")).unwrap();
    let mut ledger = WorkFileChangeLedger::new("work");
    ledger.record_change_pairs("existing", None, Some(pair(b"receipt")));
    let original = ledger.clone();
    fs::write(dir.path().join("new"), b"other").unwrap();
    let after = BTreeMap::from([
        ("existing".into(), sha256_hex(b"editor")),
        ("new".into(), sha256_hex(b"other")),
    ]);
    fs::remove_dir(store.root_dir()).unwrap();
    assert!(matches!(
        ledger.record_snapshot_files(
            dir.path(),
            &Default::default(),
            &after,
            &Default::default(),
            &store
        ),
        Err(LeaseError::ArtifactStore(_))
    ));
    assert_eq!(ledger, original);
}
