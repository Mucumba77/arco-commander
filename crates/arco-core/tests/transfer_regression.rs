use arco_core::files::{self, Conflict, Transfer, TransferPolicy};
use std::{fs, sync::atomic::AtomicBool};
#[test]
fn branch_move_guards_all_sources_before_writing() {
    let dir = tempfile::tempdir().unwrap();
    let paths = ["A", "B"].map(|folder| {
        let p = dir.path().join(folder);
        fs::create_dir(&p).unwrap();
        let file = p.join("test.txt");
        fs::write(&file, folder).unwrap();
        file
    });
    let dst = dir.path().join("out");
    fs::create_dir(&dst).unwrap();
    let cancel = AtomicBool::new(false);
    assert!(
        files::transfer(
            &paths,
            &dst,
            Transfer::Move,
            Conflict::Replace,
            &cancel,
            None,
            |_| {}
        )
        .is_err()
    );
    assert!(paths.iter().all(|p| p.exists()));
    assert_eq!(fs::read_dir(&dst).unwrap().count(), 0);
    let report = files::transfer(
        &paths,
        &dst,
        Transfer::Move,
        TransferPolicy {
            verify: true,
            ..Conflict::Rename.into()
        },
        &cancel,
        None,
        |_| {},
    )
    .unwrap();
    assert_eq!(report.completed, 2);
    let mut values: Vec<_> = fs::read_dir(&dst)
        .unwrap()
        .map(|e| fs::read_to_string(e.unwrap().path()).unwrap())
        .collect();
    values.sort();
    assert_eq!(values, ["A", "B"]);
}
#[test]
fn mixed_native_move_and_replace_report_both_files() {
    let dir = tempfile::tempdir().unwrap();
    let paths = ["new", "old"].map(|name| dir.path().join(name));
    let dst = dir.path().join("target");
    fs::create_dir(&dst).unwrap();
    fs::write(&paths[0], [1; 9000]).unwrap();
    fs::write(&paths[1], [2; 1000]).unwrap();
    fs::write(dst.join("old"), "old").unwrap();
    let mut count = 0;
    let report = files::transfer(
        &paths,
        &dst,
        Transfer::Move,
        Conflict::Replace,
        &AtomicBool::new(false),
        Some(|a, b| fs::rename(a, b)),
        |p| {
            if p.total == p.copied {
                count += p.total
            }
        },
    )
    .unwrap();
    assert_eq!(report.completed, 2);
    assert_eq!(count, 10000);
}

#[test]
fn verified_append_preserves_both_parts_and_does_not_offer_undo() {
    let dir = tempfile::tempdir().unwrap();
    let dst = dir.path().join("dest");
    let source = dir.path().join("a.txt");
    fs::create_dir(&dst).unwrap();
    fs::write(&source, b"more").unwrap();
    fs::write(dst.join("a.txt"), b"before").unwrap();
    let policy = TransferPolicy {
        verify: true,
        created: Some(&|_, _| panic!("old target is not a new file")),
        ..Conflict::Append.into()
    };
    let result = files::transfer(
        std::slice::from_ref(&source),
        &dst,
        Transfer::Copy,
        policy,
        &AtomicBool::new(false),
        None,
        |_| {},
    )
    .unwrap();
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"beforemore");
    assert_eq!(fs::read(source).unwrap(), b"more");
}

#[test]
fn cancelled_verified_move_does_not_publish_or_delete() {
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir().unwrap();
    let dst = dir.path().join("dest");
    let source = dir.path().join("a.txt");
    fs::create_dir(&dst).unwrap();
    fs::write(&source, b"new").unwrap();
    fs::write(dst.join("a.txt"), b"old").unwrap();
    let policy = TransferPolicy {
        verify: true,
        ..Conflict::Replace.into()
    };
    let cancel = AtomicBool::new(false);
    let result = files::transfer(
        std::slice::from_ref(&source),
        &dst,
        Transfer::Move,
        policy,
        &cancel,
        None,
        |progress| {
            if progress.copied == progress.total {
                cancel.store(true, Ordering::Relaxed);
            }
        },
    )
    .unwrap();
    assert!(result.cancelled);
    assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"old");
    assert_eq!(fs::read(source).unwrap(), b"new");
    assert_eq!(fs::read_dir(dst).unwrap().count(), 1);
}

#[test]
fn selection_must_not_include_children_twice() {
    let dir = tempfile::tempdir().unwrap();
    let dst = dir.path().join("dest");
    let folder = dir.path().join("input");
    let child = folder.join("a.txt");
    fs::create_dir(&dst).unwrap();
    fs::create_dir(&folder).unwrap();
    fs::write(&child, b"test").unwrap();
    let sources = [child.clone(), folder];
    assert!(
        files::transfer_plan(
            &sources,
            &dst,
            "",
            Conflict::Rename,
            &AtomicBool::new(false)
        )
        .is_err()
    );
    assert_eq!(fs::read(&child).unwrap(), b"test");
    assert_eq!(fs::read_dir(dst).unwrap().count(), 0);
}

#[test]
fn skipped_files_produce_work_without_copying_data() {
    let dir = tempfile::tempdir().unwrap();
    let dst = dir.path().join("dest");
    let source = dir.path().join("a.txt");
    fs::create_dir(&dst).unwrap();
    fs::write(&source, b"source").unwrap();
    fs::write(dst.join("a.txt"), b"dest").unwrap();
    let mut phases = vec![];
    let result = files::transfer(
        std::slice::from_ref(&source),
        &dst,
        Transfer::Move,
        Conflict::Skip,
        &AtomicBool::new(false),
        None,
        |p| phases.push((p.phase, p.total)),
    )
    .unwrap();
    assert_eq!(result.skipped, 1);
    assert_eq!(phases, vec![(files::ProgressPhase::Skipped, 6)]);
    assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"dest");
    assert_eq!(fs::read(source).unwrap(), b"source");
}

#[test]
fn undo_receipts_only_describe_new_files_and_use_the_actual_free_name() {
    use std::cell::RefCell;
    let dir = tempfile::tempdir().unwrap();
    let dst = dir.path().join("dest");
    let source = dir.path().join("a.txt");
    fs::create_dir(&dst).unwrap();
    fs::write(&source, b"new").unwrap();
    fs::write(dst.join("a.txt"), b"before").unwrap();
    let receipts = RefCell::new(Vec::new());
    let record = |from: &std::path::Path, to: &std::path::Path| {
        receipts.borrow_mut().push((from.to_owned(), to.to_owned()))
    };
    for conflict in [Conflict::Replace, Conflict::Rename] {
        let policy = TransferPolicy {
            verify: true,
            created: Some(&record),
            ..conflict.into()
        };
        let result = files::transfer(
            std::slice::from_ref(&source),
            &dst,
            Transfer::Copy,
            policy,
            &AtomicBool::new(false),
            None,
            |_| {},
        )
        .unwrap();
        assert_eq!(result.completed, 1);
    }
    let entries = receipts.into_inner();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].0, source);
    assert_ne!(entries[0].1.file_name().unwrap(), "a.txt");
    assert_eq!(fs::read(&entries[0].1).unwrap(), b"new");
}

#[test]
fn locked_or_malformed_profile_is_not_overwritten() {
    use arco_core::profile::Profile;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("profile.json");
    let mut profile = Profile::load(&file).unwrap();
    profile.save(&file).unwrap();
    let original = fs::read(&file).unwrap();
    let lock = fs::OpenOptions::new()
        .write(true)
        .open(dir.path().join("profile.json.lock"))
        .unwrap();
    lock.try_lock().unwrap();
    profile.accent = 3;
    assert!(profile.save(&file).is_err());
    assert_eq!(fs::read(&file).unwrap(), original);
    drop(lock);
    profile.save(&file).unwrap();
    let backup = dir.path().join("profile.json.bak");
    assert_eq!(fs::read(&backup).unwrap(), original);
    fs::write(&file, b"{broken").unwrap();
    profile.density = 2;
    assert!(profile.save(&file).is_err());
    assert_eq!(fs::read(&file).unwrap(), b"{broken");
    assert_eq!(fs::read(&backup).unwrap(), original);
}

#[test]
fn large_batch_validates_late_collisions_without_writes() {
    let dir = tempfile::tempdir().unwrap();
    let dst = dir.path().join("dest");
    let extra = dir.path().join("extra");
    fs::create_dir(&dst).unwrap();
    fs::create_dir(&extra).unwrap();
    let mut sources = (0..10000)
        .map(|i| dir.path().join(format!("{i:05}.txt")))
        .collect::<Vec<_>>();
    sources.push(extra.join("00000.txt"));
    let error = files::transfer_plan(
        &sources,
        &dst,
        "",
        Conflict::Replace,
        &AtomicBool::new(false),
    )
    .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read_dir(dst).unwrap().count(), 0);
}

#[test]
fn undo_records_one_complete_tree_for_copy_and_both_move_paths() {
    for (operation, native) in [
        (Transfer::Copy, false),
        (Transfer::Move, false),
        (Transfer::Move, true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("tree");
        let target = dir.path().join("out");
        fs::create_dir_all(source.join("sub/empty")).unwrap();
        fs::write(source.join("sub/data"), "original").unwrap();
        fs::create_dir(&target).unwrap();
        let entries = std::cell::RefCell::new(Vec::new());
        let record = |a: &std::path::Path, b: &std::path::Path| {
            entries.borrow_mut().push((a.to_owned(), b.to_owned()))
        };
        let report = files::transfer(
            std::slice::from_ref(&source),
            &target,
            operation,
            TransferPolicy {
                verify: true,
                created: Some(&record),
                ..Conflict::Fail.into()
            },
            &AtomicBool::new(false),
            if native {
                Some(|a, b| fs::rename(a, b))
            } else {
                None
            },
            |_| {},
        )
        .unwrap();
        assert_eq!(report.completed, 1, "{:?}", report.errors);
        assert!(target.join("tree/sub/empty").is_dir());
        assert_eq!(source.exists(), operation == Transfer::Copy);
        assert_eq!(
            entries.into_inner(),
            vec![(source, fs::canonicalize(target.join("tree")).unwrap())]
        );
    }
}

#[test]
fn undo_does_not_claim_merged_or_concurrently_extended_trees() {
    for merged in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("tree");
        let target = dir.path().join("out");
        fs::create_dir_all(source.join("sub")).unwrap();
        fs::write(source.join("sub/data"), "example").unwrap();
        fs::create_dir(&target).unwrap();
        let extra = target.join("tree/extra");
        if merged {
            fs::create_dir(target.join("tree")).unwrap();
            fs::write(&extra, "other").unwrap();
        }
        let report = files::transfer(
            &[source],
            &target,
            Transfer::Copy,
            TransferPolicy {
                verify: true,
                created: Some(&|_, _| panic!("tree not exclusively created by transfer")),
                ..Conflict::Replace.into()
            },
            &AtomicBool::new(false),
            None,
            |_| {
                if target.join("tree").is_dir() && !extra.exists() {
                    fs::write(&extra, "other").unwrap();
                }
            },
        )
        .unwrap();
        assert_eq!(report.completed, 1, "{:?}", report.errors);
        assert_eq!(fs::read(extra).unwrap(), b"other");
    }
}
