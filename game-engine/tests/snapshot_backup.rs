//! M9 §13.3：独立新槽备份、重新打开与回退演练集成测试。
//!
//! 全部通过公开的 `SnapshotSlotStore` 与 `snapshot::{backup_*, rollback_*, reopen_backup}` 重导出接口操作真实目录：
//! 覆盖源代次/规范字节/摘要校验、仅写空的新目标、错误保持原档与损坏拒绝。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use game_engine::definition::FieldId;
use game_engine::identity::StableEntityId;
use game_engine::ids::StableTypeId;
use game_engine::snapshot::{
    backup_and_reopen, backup_slot, reopen_backup, rollback_drill, rollback_slot, snapshot_digest,
    BackupError, BackupKind, ComponentSnapshot, EntitySnapshot, FieldSnapshot, FieldValue,
    GlobalSnapshot, ModuleSnapshot, SlotError, SnapshotSlotStore, BACKUP_METADATA_FILE,
};

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        Self {
            path: std::env::temp_dir().join(format!(
                "voxeldustry-snapshot-backup-{tag}-{}-{nanos}-{sequence}",
                std::process::id(),
            )),
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn fixture(tick: u64, value: i32) -> GlobalSnapshot {
    GlobalSnapshot {
        tick,
        fixed_hz: 60,
        next_entity_id: 10,
        definition: b"m9-backup-test-definition".to_vec(),
        modules: vec![ModuleSnapshot {
            id: "core:backup".to_string(),
            version: 1,
            payload: vec![tick as u8, 0xAA, 0x55],
        }],
        entities: vec![EntitySnapshot {
            id: StableEntityId(1),
            components: vec![ComponentSnapshot {
                type_id: StableTypeId::new(7001),
                version: 1,
                fields: vec![
                    FieldSnapshot {
                        field_id: FieldId::new(1),
                        value: FieldValue::I32(value),
                    },
                    FieldSnapshot {
                        field_id: FieldId::new(2),
                        value: FieldValue::Bool(true),
                    },
                ],
            }],
        }],
        rule_timers: Vec::new(),
        entered: Vec::new(),
    }
}

fn write_generations(root: &Path, snapshots: &[GlobalSnapshot]) {
    let store = SnapshotSlotStore::open(root).expect("打开测试源槽位");
    for (index, snapshot) in snapshots.iter().enumerate() {
        let info = store.write(index as u64, snapshot).expect("写入测试代次");
        assert_eq!(info.generation, index as u64 + 1);
    }
}

fn fingerprint(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut entries: Vec<(String, Vec<u8>)> = fs::read_dir(root)
        .expect("读取目录")
        .map(|entry| {
            let entry = entry.expect("读取目录项");
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let bytes = if path.is_file() {
                fs::read(&path).expect("读取文件字节")
            } else {
                Vec::new()
            };
            (name, bytes)
        })
        .collect();
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    entries
}

#[test]
fn backup_reopens_verifies_canonical_bytes_and_never_overwrites_existing_targets() {
    let source = TempDir::new("source");
    let older = fixture(10, 100);
    let current = fixture(20, 200);
    write_generations(source.path(), &[older.clone(), current.clone()]);
    let source_before = fingerprint(source.path());
    let expected_bytes = current.encode().unwrap();
    let expected_digest = snapshot_digest(&expected_bytes);

    let backup = TempDir::new("backup");
    let metadata = backup_slot(source.path(), backup.path()).unwrap();
    assert_eq!(
        metadata,
        game_engine::snapshot::BackupMetadata {
            source_generation: 2,
            target_generation: 1,
            canonical_len: expected_bytes.len(),
            digest: expected_digest,
            kind: BackupKind::Current,
        }
    );
    assert_eq!(fingerprint(source.path()), source_before);

    let reopened = reopen_backup(backup.path(), 2).unwrap();
    assert_eq!(reopened.metadata, metadata);
    assert_eq!(reopened.info.generation, 1);
    assert_eq!(reopened.info.previous_generation, None);
    assert_eq!(reopened.snapshot, current);
    assert_eq!(reopened.canonical_bytes, expected_bytes);
    assert_eq!(fingerprint(source.path()), source_before);

    assert!(matches!(
        reopen_backup(backup.path(), 1),
        Err(BackupError::SourceGenerationMismatch {
            expected: 1,
            actual: 2,
        })
    ));
    assert_eq!(fingerprint(source.path()), source_before);

    // 已存在的备份槽位（非空目录）不得被再次写入或覆盖。
    let backup_before = fingerprint(backup.path());
    assert!(matches!(
        backup_slot(source.path(), backup.path()),
        Err(BackupError::TargetNotEmpty)
    ));
    assert_eq!(fingerprint(backup.path()), backup_before);
    assert_eq!(fingerprint(source.path()), source_before);

    // 旧世界目录即使没有槽位标记也一律拒绝，且不改动其中任何文件。
    let world = TempDir::new("world");
    fs::create_dir_all(world.path()).unwrap();
    fs::write(world.path().join("world.meta"), b"old-world").unwrap();
    let world_before = fingerprint(world.path());
    assert!(matches!(
        backup_slot(source.path(), world.path()),
        Err(BackupError::TargetNotEmpty)
    ));
    assert_eq!(fingerprint(world.path()), world_before);
    assert_eq!(fingerprint(source.path()), source_before);

    // 已有有效槽位也不能作为备份目标被追加代次。
    let existing_slot = TempDir::new("existing-slot");
    write_generations(existing_slot.path(), &[fixture(1, 1)]);
    let existing_before = fingerprint(existing_slot.path());
    assert!(matches!(
        backup_slot(source.path(), existing_slot.path()),
        Err(BackupError::TargetNotEmpty)
    ));
    assert_eq!(fingerprint(existing_slot.path()), existing_before);
    assert_eq!(fingerprint(source.path()), source_before);
}

#[test]
fn reopen_rejects_tampered_metadata_and_corrupt_backup_without_touching_source() {
    let source = TempDir::new("source-corrupt");
    write_generations(source.path(), &[fixture(10, 100), fixture(20, 200)]);
    let source_before = fingerprint(source.path());

    let tampered = TempDir::new("tampered-meta");
    backup_slot(source.path(), tampered.path()).unwrap();
    let meta_path = tampered.path().join(BACKUP_METADATA_FILE);
    let mut meta = fs::read(&meta_path).unwrap();
    let last = meta.len() - 1;
    meta[last] ^= 0xFF;
    fs::write(&meta_path, meta).unwrap();
    assert!(matches!(
        reopen_backup(tampered.path(), 2),
        Err(BackupError::CorruptMetadata("metadata checksum"))
    ));
    assert_eq!(fingerprint(source.path()), source_before);

    let corrupt = TempDir::new("corrupt-data");
    backup_slot(source.path(), corrupt.path()).unwrap();
    let data_path = corrupt.path().join("data-0000000000000001.bin");
    let mut data = fs::read(&data_path).unwrap();
    data[0] ^= 0xFF;
    fs::write(&data_path, data).unwrap();
    assert!(matches!(
        reopen_backup(corrupt.path(), 2),
        Err(BackupError::Slot(SlotError::Corrupt(
            "snapshot data digest"
        )))
    ));
    assert_eq!(fingerprint(source.path()), source_before);
}

#[test]
fn rollback_drill_restores_previous_generation_to_new_slot_only() {
    let source = TempDir::new("source-rollback");
    let older = fixture(10, 100);
    let current = fixture(20, 200);
    write_generations(source.path(), &[older.clone(), current.clone()]);
    let source_before = fingerprint(source.path());

    let rollback = TempDir::new("rollback-target");
    let reopened = rollback_drill(source.path(), rollback.path()).unwrap();
    assert_eq!(reopened.metadata.kind, BackupKind::Previous);
    assert_eq!(reopened.metadata.source_generation, 1);
    assert_eq!(reopened.metadata.target_generation, 1);
    assert_eq!(reopened.info.generation, 1);
    assert_eq!(reopened.info.previous_generation, None);
    assert_eq!(reopened.snapshot, older);
    assert_eq!(reopened.canonical_bytes, older.encode().unwrap());
    assert_eq!(fingerprint(source.path()), source_before);

    // 源槽位仍保留当前代与上一代，回退目标没有反向覆盖源世界。
    let source_store = SnapshotSlotStore::open(source.path()).unwrap();
    assert_eq!(
        source_store.read_current().unwrap().unwrap().snapshot,
        current
    );
    assert_eq!(
        source_store.read_previous().unwrap().unwrap().snapshot,
        older
    );
    assert_eq!(fingerprint(source.path()), source_before);

    let backup = TempDir::new("current-backup");
    let reopened = backup_and_reopen(source.path(), backup.path()).unwrap();
    assert_eq!(reopened.metadata.kind, BackupKind::Current);
    assert_eq!(reopened.metadata.source_generation, 2);
    assert_eq!(reopened.snapshot, current);
    assert_eq!(fingerprint(source.path()), source_before);
}

#[test]
fn missing_previous_or_invalid_source_and_nonempty_targets_keep_originals() {
    let single = TempDir::new("single-gen");
    write_generations(single.path(), &[fixture(10, 100)]);
    let single_before = fingerprint(single.path());
    let rollback_target = TempDir::new("no-previous-target");
    assert!(matches!(
        rollback_slot(single.path(), rollback_target.path()),
        Err(BackupError::NoPreviousSnapshot)
    ));
    assert!(!rollback_target.path().exists());
    assert_eq!(fingerprint(single.path()), single_before);

    let missing_source = TempDir::new("missing-source");
    let target = TempDir::new("missing-source-target");
    assert!(matches!(
        backup_slot(missing_source.path(), target.path()),
        Err(BackupError::SourceMissing)
    ));
    assert!(!target.path().exists());

    let legacy = TempDir::new("legacy-source");
    fs::create_dir_all(legacy.path()).unwrap();
    fs::write(legacy.path().join("world.meta"), b"legacy").unwrap();
    let legacy_before = fingerprint(legacy.path());
    let legacy_target = TempDir::new("legacy-target");
    assert!(matches!(
        backup_slot(legacy.path(), legacy_target.path()),
        Err(BackupError::Slot(SlotError::NotDedicated))
    ));
    assert_eq!(fingerprint(legacy.path()), legacy_before);
    assert!(!legacy_target.path().exists());

    let empty_source = TempDir::new("empty-source");
    fs::create_dir_all(empty_source.path()).unwrap();
    let empty_target = TempDir::new("empty-target");
    assert!(matches!(
        backup_slot(empty_source.path(), empty_target.path()),
        Err(BackupError::SourceInvalid(_))
    ));
    assert_eq!(fs::read_dir(empty_source.path()).unwrap().count(), 0);
    assert!(!empty_target.path().exists());

    let nonempty_target = TempDir::new("nonempty-rollback-target");
    fs::create_dir_all(nonempty_target.path()).unwrap();
    fs::write(nonempty_target.path().join("keep.txt"), b"keep").unwrap();
    let target_before = fingerprint(nonempty_target.path());
    assert!(matches!(
        rollback_slot(single.path(), nonempty_target.path()),
        Err(BackupError::NoPreviousSnapshot)
    ));
    assert_eq!(fingerprint(nonempty_target.path()), target_before);

    let source = TempDir::new("two-gen-target-check");
    write_generations(source.path(), &[fixture(10, 100), fixture(20, 200)]);
    let source_before = fingerprint(source.path());
    assert!(matches!(
        rollback_slot(source.path(), nonempty_target.path()),
        Err(BackupError::TargetNotEmpty)
    ));
    assert_eq!(fingerprint(nonempty_target.path()), target_before);
    assert_eq!(fingerprint(source.path()), source_before);
}

#[test]
fn backup_rejects_nested_and_dotdot_targets_without_creating_paths() {
    let source = TempDir::new("nested-source");
    write_generations(source.path(), &[fixture(10, 100), fixture(20, 200)]);
    let source_before = fingerprint(source.path());

    let nested = source.path().join("nested").join("backup");
    assert!(matches!(
        backup_slot(source.path(), &nested),
        Err(BackupError::TargetInsideSource)
    ));
    assert!(!source.path().join("nested").exists());
    assert!(matches!(
        rollback_slot(source.path(), source.path().join("rollback-nested")),
        Err(BackupError::TargetInsideSource)
    ));
    assert!(!source.path().join("rollback-nested").exists());
    assert_eq!(fingerprint(source.path()), source_before);

    assert!(matches!(
        backup_slot(source.path(), source.path()),
        Err(BackupError::TargetInsideSource)
    ));
    assert_eq!(fingerprint(source.path()), source_before);

    let existing_empty_child = source.path().join("empty-child");
    fs::create_dir(&existing_empty_child).unwrap();
    let source_with_child = fingerprint(source.path());
    assert!(matches!(
        backup_slot(source.path(), &existing_empty_child),
        Err(BackupError::TargetInsideSource)
    ));
    assert_eq!(fs::read_dir(&existing_empty_child).unwrap().count(), 0);
    assert_eq!(fingerprint(source.path()), source_with_child);

    let sibling = TempDir::new("dotdot-sibling");
    fs::create_dir_all(sibling.path()).unwrap();
    let source_name = source.path().file_name().unwrap();
    let dotdot_target = sibling
        .path()
        .join("..")
        .join(source_name)
        .join("dotdot-new");
    assert!(matches!(
        backup_slot(source.path(), &dotdot_target),
        Err(BackupError::TargetInsideSource)
    ));
    assert!(!source.path().join("dotdot-new").exists());
    assert_eq!(fingerprint(source.path()), source_with_child);

    let dangling_dotdot = source.path().join("ghost").join("..").join("outside");
    assert!(matches!(
        backup_slot(source.path(), &dangling_dotdot),
        Err(BackupError::TargetInvalid(_))
    ));
    assert!(!source.path().join("ghost").exists());
    assert_eq!(fingerprint(source.path()), source_with_child);
}

#[test]
fn reopen_and_empty_source_checks_do_not_create_files_or_markers() {
    let empty_target = TempDir::new("empty-reopen-target");
    fs::create_dir_all(empty_target.path()).unwrap();
    assert!(matches!(
        reopen_backup(empty_target.path(), 1),
        Err(BackupError::TargetMissing)
    ));
    assert_eq!(fs::read_dir(empty_target.path()).unwrap().count(), 0);

    let missing_target = TempDir::new("missing-reopen-target");
    assert!(matches!(
        reopen_backup(missing_target.path(), 1),
        Err(BackupError::TargetMissing)
    ));
    assert!(!missing_target.path().exists());

    let empty_source = TempDir::new("empty-read-source");
    fs::create_dir_all(empty_source.path()).unwrap();
    let outside_target = TempDir::new("empty-read-target");
    assert!(matches!(
        backup_slot(empty_source.path(), outside_target.path()),
        Err(BackupError::SourceInvalid(_))
    ));
    assert_eq!(fs::read_dir(empty_source.path()).unwrap().count(), 0);
    assert!(!outside_target.path().exists());
}

#[cfg(unix)]
#[test]
fn backup_rejects_symlink_parent_aliases_into_source_but_allows_outside_alias() {
    use std::os::unix::fs::symlink;

    let source = TempDir::new("symlink-source");
    write_generations(source.path(), &[fixture(10, 100), fixture(20, 200)]);
    let source_before = fingerprint(source.path());

    let alias_holder = TempDir::new("symlink-alias-holder");
    fs::create_dir_all(alias_holder.path()).unwrap();
    let source_alias = alias_holder.path().join("source-alias");
    symlink(source.path(), &source_alias).unwrap();

    let through_parent_alias = source_alias.join("nested");
    assert!(matches!(
        backup_slot(source.path(), &through_parent_alias),
        Err(BackupError::TargetInsideSource)
    ));
    assert!(!source.path().join("nested").exists());
    assert_eq!(fingerprint(source.path()), source_before);

    let source_via_alias_target = source.path().join("nested-via-alias");
    assert!(matches!(
        backup_slot(&source_alias, &source_via_alias_target),
        Err(BackupError::TargetInsideSource)
    ));
    assert!(!source.path().join("nested-via-alias").exists());
    assert_eq!(fingerprint(source.path()), source_before);

    let outside_parent = TempDir::new("symlink-outside-parent");
    fs::create_dir_all(outside_parent.path()).unwrap();
    let link_holder = TempDir::new("symlink-link-holder");
    fs::create_dir_all(link_holder.path()).unwrap();
    let parent_alias = link_holder.path().join("parent-alias");
    symlink(outside_parent.path(), &parent_alias).unwrap();
    let target_through_outside_alias = parent_alias.join("backup");
    let reopened = backup_and_reopen(source.path(), &target_through_outside_alias).unwrap();
    assert_eq!(reopened.snapshot, fixture(20, 200));
    assert!(outside_parent.path().join("backup").is_dir());
    assert_eq!(fingerprint(source.path()), source_before);
}

#[cfg(unix)]
#[test]
fn slot_open_and_open_existing_reject_symlink_marker_consistently() {
    use std::os::unix::fs::symlink;

    let directory = TempDir::new("symlink-marker-slot");
    fs::create_dir_all(directory.path()).unwrap();
    let marker_target_holder = TempDir::new("symlink-marker-target");
    fs::create_dir_all(marker_target_holder.path()).unwrap();
    let real_marker = marker_target_holder.path().join("real-marker");
    fs::write(&real_marker, b"voxeldustry-snapshot-slot-v1\n").unwrap();
    let marker_link = directory.path().join("slot.marker");
    symlink(&real_marker, &marker_link).unwrap();

    assert!(matches!(
        SnapshotSlotStore::open_existing(directory.path()),
        Err(SlotError::Corrupt("slot marker"))
    ));
    assert!(matches!(
        SnapshotSlotStore::open(directory.path()),
        Err(SlotError::Corrupt("slot marker"))
    ));
    assert!(fs::symlink_metadata(&marker_link)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(
        fs::read(&real_marker).unwrap(),
        b"voxeldustry-snapshot-slot-v1\n"
    );

    let valid = TempDir::new("regular-marker-slot");
    SnapshotSlotStore::open(valid.path()).unwrap();
    assert!(SnapshotSlotStore::open_existing(valid.path())
        .unwrap()
        .is_some());
}
