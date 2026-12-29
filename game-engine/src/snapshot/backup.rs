//! M9 §13.3 实验槽位备份、重新打开与回退演练。
//!
//! 本模块只复用 [`SnapshotSlotStore`] 的公开接口：`open`、`info`、`read_current`、
//! `read_previous`、`write`。所有写入目标必须是尚未存在的目录或空目录，绝不覆盖
//! 现有世界槽位；源槽位只读，任何错误都不会修改原档。备份目标在槽位数据之外
//! 额外保存有界的 `backup.meta`，记录源代次、目标代次、规范编码长度与摘要，
//! 重新打开时同时核对槽位清单、完整规范字节、源代次、长度与摘要。
//!
//! 摘要为 FNV-1a 64，用于损坏检测与演练核对，不抗恶意篡改。旧存档迁移与默认
//! 写入切换不在本模块范围内。

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

use super::{GlobalSnapshot, SlotError, SlotInfo, SnapshotSlotStore, MAX_ENCODED_BYTES};

/// 备份元数据文件名；位于目标槽位目录中，槽位读写不会删除未知文件。
pub const BACKUP_METADATA_FILE: &str = "backup.meta";
/// 备份元数据格式版本。
pub const BACKUP_METADATA_VERSION: u16 = 1;

const METADATA_MAGIC: &[u8; 8] = b"VXBKUP01";
const MAX_METADATA_BYTES: usize = 64;
const METADATA_LEN: usize = 8 + 2 + 1 + 8 + 8 + 8 + 8 + 8;

/// 备份来源：当前代或保留的上一代。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackupKind {
    /// 源槽位当前代。
    Current,
    /// 源槽位保留的上一代，用于回退演练。
    Previous,
}

impl BackupKind {
    const fn code(self) -> u8 {
        match self {
            Self::Current => 1,
            Self::Previous => 2,
        }
    }

    fn from_code(code: u8) -> Result<Self, BackupError> {
        match code {
            1 => Ok(Self::Current),
            2 => Ok(Self::Previous),
            _ => Err(BackupError::CorruptMetadata("backup origin")),
        }
    }
}

/// 写入新目标槽位后随备份保存的元数据，也作为备份操作的返回值。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackupMetadata {
    /// 源槽位中被备份/回退的代次。
    pub source_generation: u64,
    /// 新目标槽位中写出的代次（空目标首次写入为 1）。
    pub target_generation: u64,
    /// 源快照完整规范编码的字节长度。
    pub canonical_len: usize,
    /// 源快照完整规范编码的 FNV-1a 64 摘要。
    pub digest: u64,
    /// 备份来源类别。
    pub kind: BackupKind,
}

/// 重新打开备份槽位后通过全部校验的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReopenedBackup {
    /// 从目标槽位读回的元数据。
    pub metadata: BackupMetadata,
    /// 目标槽位当前代信息。
    pub info: SlotInfo,
    /// 目标槽位解码并验证后的逻辑快照。
    pub snapshot: GlobalSnapshot,
    /// 由快照重新生成的完整规范编码字节。
    pub canonical_bytes: Vec<u8>,
}

/// 备份、重新打开与回退演练错误。
#[derive(Debug)]
pub enum BackupError {
    Io(io::Error),
    Slot(SlotError),
    Snapshot(super::SnapshotError),
    SourceMissing,
    SourceInvalid(&'static str),
    NoSnapshot,
    NoPreviousSnapshot,
    SourceChanged,
    TargetNotEmpty,
    TargetMissing,
    TargetInvalid(&'static str),
    TargetInsideSource,
    MissingMetadata,
    CorruptMetadata(&'static str),
    SourceGenerationMismatch { expected: u64, actual: u64 },
    TargetGenerationMismatch { expected: u64, actual: u64 },
    UnexpectedTargetHistory,
    CanonicalLengthMismatch { expected: usize, actual: usize },
    CanonicalDigestMismatch { expected: u64, actual: u64 },
    CanonicalRoundTripMismatch,
}

impl std::fmt::Display for BackupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "备份 I/O 错误：{error}"),
            Self::Slot(error) => write!(f, "备份槽位错误：{error}"),
            Self::Snapshot(error) => write!(f, "备份快照错误：{error}"),
            Self::SourceMissing => write!(f, "源槽位不存在"),
            Self::SourceInvalid(what) => write!(f, "源槽位无效：{what}"),
            Self::NoSnapshot => write!(f, "源槽位没有当前快照"),
            Self::NoPreviousSnapshot => write!(f, "源槽位没有可回退的上一代快照"),
            Self::SourceChanged => write!(f, "读取期间源槽位代次发生变化，拒绝继续"),
            Self::TargetNotEmpty => write!(f, "备份目标不是空的新目录，拒绝覆盖"),
            Self::TargetMissing => write!(f, "备份目标槽位不存在或尚未初始化"),
            Self::TargetInvalid(what) => write!(f, "备份目标无效：{what}"),
            Self::TargetInsideSource => {
                write!(
                    f,
                    "备份目标位于源槽位目录内（含别名或 .. 解析后路径），拒绝写入"
                )
            }
            Self::MissingMetadata => write!(f, "备份目标缺少 backup.meta 元数据"),
            Self::CorruptMetadata(what) => write!(f, "备份元数据损坏：{what}"),
            Self::SourceGenerationMismatch { expected, actual } => {
                write!(f, "备份源代次不匹配：期望 {expected}，实际 {actual}")
            }
            Self::TargetGenerationMismatch { expected, actual } => {
                write!(f, "备份目标代次不匹配：期望 {expected}，实际 {actual}")
            }
            Self::UnexpectedTargetHistory => {
                write!(f, "备份目标存在非预期代次历史")
            }
            Self::CanonicalLengthMismatch { expected, actual } => {
                write!(f, "备份规范字节长度不匹配：期望 {expected}，实际 {actual}")
            }
            Self::CanonicalDigestMismatch { expected, actual } => {
                write!(
                    f,
                    "备份规范字节摘要不匹配：期望 {expected:016x}，实际 {actual:016x}"
                )
            }
            Self::CanonicalRoundTripMismatch => {
                write!(f, "快照规范编码往返校验不一致")
            }
        }
    }
}

impl std::error::Error for BackupError {}

impl From<io::Error> for BackupError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<SlotError> for BackupError {
    fn from(error: SlotError) -> Self {
        Self::Slot(error)
    }
}

impl From<super::SnapshotError> for BackupError {
    fn from(error: super::SnapshotError) -> Self {
        Self::Snapshot(error)
    }
}

/// 与槽位数据摘要一致的 FNV-1a 64，用于备份元数据核对。
#[must_use]
pub fn snapshot_digest(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

struct SourceRead {
    source_generation: u64,
    snapshot: GlobalSnapshot,
    canonical_bytes: Vec<u8>,
    digest: u64,
}

/// 将源槽位当前代备份到空的新目标槽位；不修改源槽位。
pub fn backup_slot(
    source_root: impl AsRef<Path>,
    target_root: impl AsRef<Path>,
) -> Result<BackupMetadata, BackupError> {
    let source_root = source_root.as_ref();
    let target_root = target_root.as_ref();
    let source = read_source(source_root, BackupKind::Current)?;
    ensure_target_outside_source(source_root, target_root)?;
    write_new_target(target_root, &source, BackupKind::Current)
}

/// 将源槽位保留的上一代写入空的新目标槽位，作为回退演练。
pub fn rollback_slot(
    source_root: impl AsRef<Path>,
    target_root: impl AsRef<Path>,
) -> Result<BackupMetadata, BackupError> {
    let source_root = source_root.as_ref();
    let target_root = target_root.as_ref();
    let source = read_source(source_root, BackupKind::Previous)?;
    ensure_target_outside_source(source_root, target_root)?;
    write_new_target(target_root, &source, BackupKind::Previous)
}

/// 备份当前代后立即用全新句柄重新打开目标并完成全部校验。
pub fn backup_and_reopen(
    source_root: impl AsRef<Path>,
    target_root: impl AsRef<Path>,
) -> Result<ReopenedBackup, BackupError> {
    let metadata = backup_slot(source_root.as_ref(), target_root.as_ref())?;
    reopen_backup(target_root.as_ref(), metadata.source_generation)
}

/// 回退演练：把源槽位上一代写入新目标后立即重新打开并完成全部校验。
pub fn rollback_drill(
    source_root: impl AsRef<Path>,
    target_root: impl AsRef<Path>,
) -> Result<ReopenedBackup, BackupError> {
    let metadata = rollback_slot(source_root.as_ref(), target_root.as_ref())?;
    reopen_backup(target_root.as_ref(), metadata.source_generation)
}

/// 只读重新打开备份目标，校验槽位内容、元数据、源代次、完整规范字节与摘要。
pub fn reopen_backup(
    root: impl AsRef<Path>,
    expected_source_generation: u64,
) -> Result<ReopenedBackup, BackupError> {
    let root = root.as_ref();
    let Some(store) = SnapshotSlotStore::open_existing(root)? else {
        return Err(BackupError::TargetMissing);
    };
    let metadata = read_metadata(root)?;
    if metadata.source_generation != expected_source_generation {
        return Err(BackupError::SourceGenerationMismatch {
            expected: expected_source_generation,
            actual: metadata.source_generation,
        });
    }

    let info_before = store.info()?.ok_or(BackupError::NoSnapshot)?;
    let loaded = store.read_current()?.ok_or(BackupError::NoSnapshot)?;
    let info_after = store.info()?.ok_or(BackupError::NoSnapshot)?;
    if info_before != info_after
        || loaded.generation != info_after.generation
        || loaded.previous_generation != info_after.previous_generation
    {
        return Err(BackupError::SourceChanged);
    }
    if loaded.generation != metadata.target_generation {
        return Err(BackupError::TargetGenerationMismatch {
            expected: metadata.target_generation,
            actual: loaded.generation,
        });
    }
    if loaded.previous_generation.is_some() {
        return Err(BackupError::UnexpectedTargetHistory);
    }

    let canonical_bytes = canonical_bytes(&loaded.snapshot)?;
    if canonical_bytes.len() != metadata.canonical_len {
        return Err(BackupError::CanonicalLengthMismatch {
            expected: metadata.canonical_len,
            actual: canonical_bytes.len(),
        });
    }
    let actual_digest = snapshot_digest(&canonical_bytes);
    if actual_digest != metadata.digest {
        return Err(BackupError::CanonicalDigestMismatch {
            expected: metadata.digest,
            actual: actual_digest,
        });
    }

    Ok(ReopenedBackup {
        metadata,
        info: SlotInfo {
            generation: loaded.generation,
            previous_generation: loaded.previous_generation,
        },
        snapshot: loaded.snapshot,
        canonical_bytes,
    })
}

fn read_source(root: &Path, kind: BackupKind) -> Result<SourceRead, BackupError> {
    let Some(store) = SnapshotSlotStore::open_existing(root)? else {
        return Err(missing_source_error(root));
    };
    let info_before = store.info()?.ok_or(BackupError::NoSnapshot)?;
    let loaded = match kind {
        BackupKind::Current => store.read_current()?,
        BackupKind::Previous => store.read_previous()?,
    };
    let Some(loaded) = loaded else {
        return Err(match kind {
            BackupKind::Current => BackupError::NoSnapshot,
            BackupKind::Previous => BackupError::NoPreviousSnapshot,
        });
    };
    let info_after = store.info()?.ok_or(BackupError::NoSnapshot)?;
    if info_before != info_after {
        return Err(BackupError::SourceChanged);
    }
    match kind {
        BackupKind::Current => {
            if loaded.generation != info_after.generation
                || loaded.previous_generation != info_after.previous_generation
            {
                return Err(BackupError::SourceChanged);
            }
        }
        BackupKind::Previous => {
            if info_after.previous_generation != Some(loaded.generation)
                || loaded.previous_generation.is_some()
            {
                return Err(BackupError::SourceChanged);
            }
        }
    }

    let canonical_bytes = canonical_bytes(&loaded.snapshot)?;
    let digest = snapshot_digest(&canonical_bytes);
    Ok(SourceRead {
        source_generation: loaded.generation,
        snapshot: loaded.snapshot,
        canonical_bytes,
        digest,
    })
}

fn canonical_bytes(snapshot: &GlobalSnapshot) -> Result<Vec<u8>, BackupError> {
    let bytes = snapshot.encode()?;
    let decoded = GlobalSnapshot::decode(&bytes)?;
    if decoded != *snapshot {
        return Err(BackupError::CanonicalRoundTripMismatch);
    }
    Ok(bytes)
}

fn write_new_target(
    target: &Path,
    source: &SourceRead,
    kind: BackupKind,
) -> Result<BackupMetadata, BackupError> {
    ensure_empty_target(target)?;
    let store = SnapshotSlotStore::open(target)?;
    let info = store.write(0, &source.snapshot)?;
    if info.generation == 0 || info.previous_generation.is_some() {
        return Err(BackupError::UnexpectedTargetHistory);
    }
    let metadata = BackupMetadata {
        source_generation: source.source_generation,
        target_generation: info.generation,
        canonical_len: source.canonical_bytes.len(),
        digest: source.digest,
        kind,
    };
    write_metadata(target, &metadata)?;
    sync_dir(target)?;
    Ok(metadata)
}

fn missing_source_error(root: &Path) -> BackupError {
    match fs::symlink_metadata(root) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => BackupError::SourceMissing,
        Err(error) => BackupError::Io(error),
        Ok(metadata) if !metadata.file_type().is_dir() => {
            BackupError::SourceInvalid("源路径不是目录")
        }
        Ok(_) => BackupError::SourceInvalid("源槽位尚未初始化"),
    }
}

fn ensure_target_outside_source(source_root: &Path, target_root: &Path) -> Result<(), BackupError> {
    let source_canonical = fs::canonicalize(source_root)?;
    let resolved_target = resolve_without_creating(target_root)?;
    if resolved_target.starts_with(&source_canonical) {
        return Err(BackupError::TargetInsideSource);
    }
    Ok(())
}

fn resolve_without_creating(path: &Path) -> Result<PathBuf, BackupError> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let components: Vec<Component<'_>> = absolute.components().collect();
    let mut prefix = PathBuf::new();
    let mut existing_end: Option<usize> = None;
    for (index, component) in components.iter().enumerate() {
        prefix.push(component.as_os_str());
        match fs::symlink_metadata(&prefix) {
            Ok(_) => existing_end = Some(index),
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(BackupError::Io(error)),
        }
    }
    let Some(existing_end) = existing_end else {
        return Err(BackupError::TargetInvalid("目标没有已存在的祖先目录"));
    };
    let mut existing_prefix = PathBuf::new();
    for component in &components[..=existing_end] {
        existing_prefix.push(component.as_os_str());
    }
    let mut resolved = fs::canonicalize(&existing_prefix).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            BackupError::TargetInvalid("目标祖先路径无法解析")
        } else {
            BackupError::Io(error)
        }
    })?;
    for component in &components[existing_end + 1..] {
        match component {
            Component::Normal(name) => resolved.push(name),
            _ => {
                return Err(BackupError::TargetInvalid("目标未创建路径包含非普通路径段"));
            }
        }
    }
    Ok(resolved)
}

fn ensure_empty_target(root: &Path) -> Result<(), BackupError> {
    match fs::symlink_metadata(root) {
        Ok(metadata) => {
            if !metadata.file_type().is_dir() {
                return Err(BackupError::TargetNotEmpty);
            }
            let mut entries = fs::read_dir(root)?;
            if entries.next().is_some() {
                return Err(BackupError::TargetNotEmpty);
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(BackupError::Io(error)),
    }
}

fn write_metadata(root: &Path, metadata: &BackupMetadata) -> Result<(), BackupError> {
    let bytes = encode_metadata(metadata);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(root.join(BACKUP_METADATA_FILE))?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    Ok(())
}

fn read_metadata(root: &Path) -> Result<BackupMetadata, BackupError> {
    let path = root.join(BACKUP_METADATA_FILE);
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(BackupError::MissingMetadata);
        }
        Err(error) => return Err(BackupError::Io(error)),
    };
    let mut bytes = Vec::new();
    file.take((MAX_METADATA_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_METADATA_BYTES {
        return Err(BackupError::CorruptMetadata("metadata length"));
    }
    decode_metadata(&bytes)
}

fn encode_metadata(metadata: &BackupMetadata) -> Vec<u8> {
    let mut out = Vec::with_capacity(METADATA_LEN);
    out.extend_from_slice(METADATA_MAGIC);
    out.extend_from_slice(&BACKUP_METADATA_VERSION.to_le_bytes());
    out.push(metadata.kind.code());
    out.extend_from_slice(&metadata.source_generation.to_le_bytes());
    out.extend_from_slice(&metadata.target_generation.to_le_bytes());
    out.extend_from_slice(&(metadata.canonical_len as u64).to_le_bytes());
    out.extend_from_slice(&metadata.digest.to_le_bytes());
    let checksum = snapshot_digest(&out);
    out.extend_from_slice(&checksum.to_le_bytes());
    out
}

fn decode_metadata(bytes: &[u8]) -> Result<BackupMetadata, BackupError> {
    if bytes.len() != METADATA_LEN {
        return Err(BackupError::CorruptMetadata("metadata length"));
    }
    let body_len = METADATA_LEN - 8;
    let stored_checksum = u64::from_le_bytes(
        bytes[body_len..]
            .try_into()
            .map_err(|_| BackupError::CorruptMetadata("metadata checksum"))?,
    );
    if snapshot_digest(&bytes[..body_len]) != stored_checksum {
        return Err(BackupError::CorruptMetadata("metadata checksum"));
    }
    if &bytes[..8] != METADATA_MAGIC {
        return Err(BackupError::CorruptMetadata("metadata magic"));
    }
    let version = u16::from_le_bytes([bytes[8], bytes[9]]);
    if version != BACKUP_METADATA_VERSION {
        return Err(BackupError::CorruptMetadata("metadata version"));
    }
    let kind = BackupKind::from_code(bytes[10])?;
    let source_generation = read_u64(bytes, 11);
    let target_generation = read_u64(bytes, 19);
    let canonical_len_u64 = read_u64(bytes, 27);
    let digest = read_u64(bytes, 35);
    let canonical_len = usize::try_from(canonical_len_u64)
        .map_err(|_| BackupError::CorruptMetadata("metadata canonical length"))?;
    if canonical_len == 0 || canonical_len > MAX_ENCODED_BYTES {
        return Err(BackupError::CorruptMetadata("metadata canonical length"));
    }
    if source_generation == 0 || target_generation == 0 {
        return Err(BackupError::CorruptMetadata("metadata generation"));
    }
    Ok(BackupMetadata {
        source_generation,
        target_generation,
        canonical_len,
        digest,
        kind,
    })
}

fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(
        bytes[offset..offset + 8]
            .try_into()
            .expect("fixed metadata length already checked"),
    )
}

#[cfg(unix)]
fn sync_dir(path: &Path) -> Result<(), BackupError> {
    File::open(path)?.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn sync_dir(_path: &Path) -> Result<(), BackupError> {
    Ok(())
}
