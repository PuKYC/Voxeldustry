//! §8 PR6 实验独立槽位读写：与旧世界存档完全分离的新专用目录。
//!
//! 实验范围与平台限制：
//! - 只允许操作带本模块标记的新专用目录；非空且无标记的目录（例如旧存档目录）
//!   会被拒绝，绝不读取或写入 `world.meta` 与 region 文件。
//! - 使用 `std::fs::File::try_lock` 提供协作式独占写协调；只约束遵守锁的调用者，
//!   不是安全隔离，锁支持程度依赖平台/文件系统。
//! - 临时文件使用同目录唯一名 + 独占创建（`create_new`），绝不截断已存在文件或
//!   链接；失败清理只删除本事务创建的文件。已存在但未被清单引用的孤儿代次数据
//!   会被跳过且绝不覆盖，代次溢出显式拒绝。
//! - Unix 在数据 rename 后、清单发布前与发布后分别 fsync 目录；发布后的目录同步
//!   失败不会删除已提交文件，并以 [`SlotError::PublishedSyncFailed`] 区别于发布前失败。
//!   非 Unix 不承诺目录 fsync。
//! - 成功发布并完成目录同步后，在持锁且确认清单未再变化的前提下，仅回收本事务
//!   刚淘汰的旧 previous 数据文件；孤儿、未知文件以及当前/上一代数据永不删除，
//!   回收失败也不会改变已提交写入的成功结果。
//! - 清单切换依赖 `std::fs::rename` 原子覆盖：POSIX 上原子替换；不支持覆盖已存在
//!   目标的平台（典型为 Windows）会返回错误并保留旧清单，不能推进到下一代。
//! - 数据与清单写入后调用 `sync_all`；完整性校验为实验级 FNV-1a 64 损坏检测，
//!   不抗恶意篡改。

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use super::{GlobalSnapshot, SnapshotError, MAX_ENCODED_BYTES};

const MARKER_FILE: &str = "slot.marker";
const MARKER_BYTES: &[u8] = b"voxeldustry-snapshot-slot-v1\n";
const LOCK_FILE: &str = "slot.lock";
const MANIFEST_FILE: &str = "manifest.bin";
const MANIFEST_MAGIC: &[u8; 8] = b"VXSLOT01";
const MANIFEST_VERSION: u16 = 1;
const MAX_MANIFEST_BYTES: usize = 128;
const READ_RETRY_LIMIT: usize = 64;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 实验槽位操作错误。
#[derive(Debug)]
pub enum SlotError {
    Io(io::Error),
    Snapshot(SnapshotError),
    NotDedicated,
    LockBusy,
    GenerationMismatch {
        expected: u64,
        actual: u64,
    },
    GenerationOverflow,
    Corrupt(&'static str),
    OverBudget(&'static str),
    UnsupportedVersion(u16),
    /// 新清单已经发布并可见，但发布后的目录同步失败。
    ///
    /// 写入可能已经提交；上层应重新打开槽位确认实际代次，而不是按未提交重试同一代。
    PublishedSyncFailed(io::Error),
}

impl std::fmt::Display for SlotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "槽位 I/O 错误：{error}"),
            Self::Snapshot(error) => write!(f, "槽位快照错误：{error}"),
            Self::NotDedicated => write!(f, "目录不是快照槽位专用目录"),
            Self::LockBusy => write!(f, "槽位正被其他写者占用"),
            Self::GenerationMismatch { expected, actual } => {
                write!(f, "槽位代次不匹配：期望 {expected}，实际 {actual}")
            }
            Self::GenerationOverflow => write!(f, "槽位代次已溢出，无法再递增"),
            Self::Corrupt(what) => write!(f, "槽位损坏：{what}"),
            Self::OverBudget(what) => write!(f, "槽位读取超过预算：{what}"),
            Self::UnsupportedVersion(version) => write!(f, "不支持的槽位清单版本 {version}"),
            Self::PublishedSyncFailed(error) => {
                write!(f, "槽位清单已发布但目录同步失败：{error}")
            }
        }
    }
}

impl std::error::Error for SlotError {}

impl From<io::Error> for SlotError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<SnapshotError> for SlotError {
    fn from(error: SnapshotError) -> Self {
        Self::Snapshot(error)
    }
}

/// 当前/上代代次信息。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotInfo {
    pub generation: u64,
    pub previous_generation: Option<u64>,
}

/// 成功校验并解码的槽位快照。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedSnapshot {
    pub generation: u64,
    pub previous_generation: Option<u64>,
    pub snapshot: GlobalSnapshot,
}

/// 单个实验槽位目录的读写句柄。
pub struct SnapshotSlotStore {
    root: PathBuf,
}

impl SnapshotSlotStore {
    /// 打开/创建带专用标记的槽位目录。
    ///
    /// 仅目录缺失或为空时创建目录与标记；标记使用 `create_new(true)` 写入，
    /// 并发创建遇到已存在时重新验证既有标记，绝不截断。符号链接标记一律拒绝。
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, SlotError> {
        let root = root.into();
        if !ensure_root_directory(&root)? {
            fs::create_dir_all(&root)?;
            if !ensure_root_directory(&root)? {
                return Err(SlotError::NotDedicated);
            }
        }
        let marker = root.join(MARKER_FILE);
        if inspect_marker(&marker)?.is_none() {
            ensure_empty_directory(&root)?;
            match create_marker(&marker) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    if inspect_marker(&marker)?.is_none() {
                        return Err(SlotError::Corrupt("slot marker"));
                    }
                }
                Err(error) => return Err(SlotError::Io(error)),
            }
        }
        Ok(Self { root })
    }

    /// 打开已存在且带有效标记的槽位；仅打开过程不创建目录、标记、锁或临时文件。
    ///
    /// 仅根目录不存在或为空目录时返回 `Ok(None)`；非空且无槽位标记的目录（例如旧存档
    /// 目录）返回 [`SlotError::NotDedicated`]；标记损坏或是符号链接返回
    /// [`SlotError::Corrupt`]；其他路径或读取异常返回对应错误。
    ///
    /// 返回的句柄不持有写锁，也不自动授予写权限；宿主确认授权后可继续按预期代次
    /// 调用 `write` 等写入接口（例如 `game-core` 的 `SurvivalSlot::open` 流程），
    /// 写入仍由槽位代次、锁与清单校验保护。
    pub fn open_existing(root: &Path) -> Result<Option<Self>, SlotError> {
        if !ensure_root_directory(root)? {
            return Ok(None);
        }
        let marker = root.join(MARKER_FILE);
        if inspect_marker(&marker)?.is_some() {
            return Ok(Some(Self {
                root: root.to_path_buf(),
            }));
        }
        ensure_empty_directory(root)?;
        Ok(None)
    }

    /// 只读打开已存在且带有效标记的槽位并读取当前代，不创建任何文件或返回写句柄。
    ///
    /// 根目录不存在或为空目录时返回 `Ok(None)`；非空且无槽位标记的目录（例如旧存档
    /// 目录）返回 [`SlotError::NotDedicated`]。复用 [`Self::read_current`] 的有界读取、
    /// 摘要校验、解码与清单切换重试。
    pub(super) fn read_existing_current(root: &Path) -> Result<Option<LoadedSnapshot>, SlotError> {
        let Some(store) = Self::open_existing(root)? else {
            return Ok(None);
        };
        store.read_current()
    }

    /// 槽位目录。
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 只读取并校验清单元数据。
    pub fn info(&self) -> Result<Option<SlotInfo>, SlotError> {
        Ok(self.read_manifest()?.map(|manifest| manifest.info()))
    }

    /// 有界读取并校验当前代数据。
    ///
    /// 与写者回收旧 previous 并发时，若读取期间清单已经切换，会在最新清单上重试，
    /// 不会把已回收的旧数据误报为损坏。
    pub fn read_current(&self) -> Result<Option<LoadedSnapshot>, SlotError> {
        self.read_snapshot(|manifest| {
            Some((
                manifest.current,
                manifest.previous.map(|record| record.generation),
            ))
        })
    }

    /// 有界读取并校验保留的上代数据。
    ///
    /// 与写者回收旧 previous 并发时，若读取期间清单已经切换，会在最新清单上重试，
    /// 不会把已回收的旧数据误报为损坏。
    pub fn read_previous(&self) -> Result<Option<LoadedSnapshot>, SlotError> {
        self.read_snapshot(|manifest| manifest.previous.map(|previous| (previous, None)))
    }

    fn read_snapshot(
        &self,
        select: impl Fn(&SlotManifest) -> Option<(GenerationRecord, Option<u64>)>,
    ) -> Result<Option<LoadedSnapshot>, SlotError> {
        for _ in 0..READ_RETRY_LIMIT {
            let Some(manifest) = self.read_manifest()? else {
                return Ok(None);
            };
            let Some((record, previous_generation)) = select(&manifest) else {
                return Ok(None);
            };
            match self.read_verified(&record) {
                Ok(snapshot) => {
                    return Ok(Some(LoadedSnapshot {
                        generation: record.generation,
                        previous_generation,
                        snapshot,
                    }));
                }
                Err(error) => match self.read_manifest() {
                    // 清单未变化：这是真实的数据错误。
                    Ok(Some(latest)) if latest == manifest => return Err(error),
                    // 清单已切换/被移除：旧记录可能刚被安全回收，换最新清单重试。
                    Ok(_) => continue,
                    Err(manifest_error) => return Err(manifest_error),
                },
            }
        }
        // 不把持续切换导致的读取失败误报为数据损坏。
        Err(SlotError::Io(io::Error::new(
            io::ErrorKind::WouldBlock,
            "slot manifest changed continuously during read",
        )))
    }

    /// 校验期望代次后写入下一代，保留上代并在切换前重新读取验证。
    pub fn write(
        &self,
        expected_generation: u64,
        snapshot: &GlobalSnapshot,
    ) -> Result<SlotInfo, SlotError> {
        self.write_with_fault(expected_generation, snapshot, FaultPoint::None)
    }

    fn write_with_fault(
        &self,
        expected_generation: u64,
        snapshot: &GlobalSnapshot,
        fault: FaultPoint,
    ) -> Result<SlotInfo, SlotError> {
        let encoded = snapshot.encode()?;
        let data_digest = fnv1a64(&encoded);

        let _lock = self.acquire_lock()?;
        let manifest_before = self.read_manifest()?;
        let actual = manifest_before
            .as_ref()
            .map_or(0, |manifest| manifest.current.generation);
        if actual != expected_generation {
            return Err(SlotError::GenerationMismatch {
                expected: expected_generation,
                actual,
            });
        }
        // 损坏的现有槽位不得被覆盖。
        if let Some(manifest) = &manifest_before {
            self.read_verified(&manifest.current)?;
        }

        // 跳过已存在的数据代次（包括崩溃遗留的未引用孤儿），绝不覆盖。
        let mut next_generation = expected_generation
            .checked_add(1)
            .ok_or(SlotError::GenerationOverflow)?;
        loop {
            let candidate = self.root.join(data_file_name(next_generation));
            match fs::symlink_metadata(&candidate) {
                Ok(_) => {
                    next_generation = next_generation
                        .checked_add(1)
                        .ok_or(SlotError::GenerationOverflow)?;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                Err(error) => return Err(SlotError::Io(error)),
            }
        }
        let current = GenerationRecord {
            generation: next_generation,
            data_len: encoded.len() as u64,
            data_digest,
        };
        let next_manifest = SlotManifest {
            current,
            previous: manifest_before.as_ref().map(|manifest| manifest.current),
        };
        let manifest_bytes = encode_manifest(&next_manifest);

        let manifest_path = self.root.join(MANIFEST_FILE);
        let data_final = self.root.join(data_file_name(next_generation));
        let mut data_tmp: Option<PathBuf> = None;
        let mut manifest_tmp: Option<PathBuf> = None;
        let mut data_final_written = false;
        let mut switched = false;
        let result = (|| -> Result<SlotInfo, SlotError> {
            let (temp_data_path, mut data_file) = create_temp_file(&self.root, "data")?;
            data_tmp = Some(temp_data_path.clone());
            if fault == FaultPoint::DuringTempDataWrite {
                let partial = encoded.len() / 2;
                data_file.write_all(&encoded[..partial])?;
                data_file.sync_all()?;
                return Err(SlotError::Io(io::Error::other(
                    "injected temp data write interruption",
                )));
            }
            data_file.write_all(&encoded)?;
            data_file.sync_all()?;
            drop(data_file);

            let reread =
                read_bounded_path(&temp_data_path, MAX_ENCODED_BYTES, "temp snapshot data")?;
            if reread.len() as u64 != current.data_len || fnv1a64(&reread) != current.data_digest {
                return Err(SlotError::Corrupt("temp snapshot verification"));
            }
            GlobalSnapshot::decode(&reread)?;

            fs::rename(&temp_data_path, &data_final)?;
            data_final_written = true;
            data_tmp = None;
            sync_dir(&self.root)?;

            if fault == FaultPoint::PublishCompetingManifest {
                let competing = SlotManifest {
                    current,
                    previous: manifest_before.as_ref().map(|manifest| manifest.current),
                };
                write_file_sync(&manifest_path, &encode_manifest(&competing))?;
                return Err(SlotError::GenerationMismatch {
                    expected: expected_generation,
                    actual: next_generation,
                });
            }

            let (temp_manifest_path, mut manifest_file) = create_temp_file(&self.root, "manifest")?;
            manifest_tmp = Some(temp_manifest_path.clone());
            manifest_file.write_all(&manifest_bytes)?;
            manifest_file.sync_all()?;
            drop(manifest_file);
            if fault == FaultPoint::BeforeManifestSwitch {
                return Err(SlotError::Io(io::Error::other(
                    "injected failure before manifest switch",
                )));
            }
            let reread_manifest =
                read_bounded_path(&temp_manifest_path, MAX_MANIFEST_BYTES, "temp manifest")?;
            if decode_manifest(&reread_manifest)? != next_manifest {
                return Err(SlotError::Corrupt("temp manifest verification"));
            }

            // 切换前再次核对期望代次，防止锁外/异常写者改变原档。
            let latest = self.read_manifest()?;
            let latest_generation = latest
                .as_ref()
                .map_or(0, |manifest| manifest.current.generation);
            if latest_generation != expected_generation {
                return Err(SlotError::GenerationMismatch {
                    expected: expected_generation,
                    actual: latest_generation,
                });
            }

            fs::rename(&temp_manifest_path, &manifest_path)?;
            switched = true;
            manifest_tmp = None;
            if fault == FaultPoint::AfterManifestPublish {
                return Err(SlotError::PublishedSyncFailed(io::Error::other(
                    "injected post-publish directory sync failure",
                )));
            }
            sync_dir(&self.root).map_err(SlotError::PublishedSyncFailed)?;
            // 发布与目录同步都成功后才回收本事务刚淘汰的旧 previous。
            // 仍持有锁，回收任何失败都不改变已提交写入的成功结果。
            self.reclaim_evicted_previous(
                &next_manifest,
                manifest_before
                    .as_ref()
                    .and_then(|manifest| manifest.previous),
            );
            Ok(next_manifest.info())
        })();

        if !switched {
            if let Some(path) = &data_tmp {
                let _ = fs::remove_file(path);
            }
            if let Some(path) = &manifest_tmp {
                let _ = fs::remove_file(path);
            }
            if data_final_written && !self.manifest_references(next_generation) {
                let _ = fs::remove_file(&data_final);
            }
        }
        result
    }

    /// 持锁回收本事务刚淘汰的旧 previous。
    ///
    /// 仅当清单仍精确等于刚发布的版本，且目标不是当前/上一代、是槽位命名空间内的
    /// 普通数据文件时才删除。孤儿、未知文件与非普通文件一律保留；任何失败只跳过
    /// 回收，不向上层报告写入失败。
    fn reclaim_evicted_previous(
        &self,
        published: &SlotManifest,
        evicted: Option<GenerationRecord>,
    ) {
        let Some(evicted) = evicted else {
            return;
        };
        match self.read_manifest() {
            Ok(Some(latest)) if &latest == published => {}
            _ => return,
        }
        if published.current.generation == evicted.generation
            || published
                .previous
                .is_some_and(|previous| previous.generation == evicted.generation)
        {
            return;
        }
        let path = self.root.join(data_file_name(evicted.generation));
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            return;
        };
        if !metadata.file_type().is_file() {
            return;
        }
        if fs::remove_file(&path).is_ok() {
            let _ = sync_dir(&self.root);
        }
    }

    fn manifest_references(&self, generation: u64) -> bool {
        match self.read_manifest() {
            Ok(Some(manifest)) => {
                manifest.current.generation == generation
                    || manifest
                        .previous
                        .is_some_and(|previous| previous.generation == generation)
            }
            Ok(None) => false,
            Err(_) => true,
        }
    }

    fn acquire_lock(&self) -> Result<File, SlotError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.root.join(LOCK_FILE))?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(TryLockError::WouldBlock) => Err(SlotError::LockBusy),
            Err(TryLockError::Error(error)) => Err(SlotError::Io(error)),
        }
    }

    fn read_manifest(&self) -> Result<Option<SlotManifest>, SlotError> {
        let path = self.root.join(MANIFEST_FILE);
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(SlotError::Io(error)),
        };
        let bytes = read_bounded_file(file, MAX_MANIFEST_BYTES, "manifest")?;
        Ok(Some(decode_manifest(&bytes)?))
    }

    fn read_verified(&self, record: &GenerationRecord) -> Result<GlobalSnapshot, SlotError> {
        let path = self.root.join(data_file_name(record.generation));
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(SlotError::Corrupt("missing snapshot data"));
            }
            Err(error) => return Err(SlotError::Io(error)),
        };
        let bytes = read_bounded_file(file, MAX_ENCODED_BYTES, "snapshot data")?;
        if bytes.len() as u64 != record.data_len {
            return Err(SlotError::Corrupt("snapshot data length"));
        }
        if fnv1a64(&bytes) != record.data_digest {
            return Err(SlotError::Corrupt("snapshot data digest"));
        }
        Ok(GlobalSnapshot::decode(&bytes)?)
    }
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FaultPoint {
    None,
    DuringTempDataWrite,
    BeforeManifestSwitch,
    PublishCompetingManifest,
    AfterManifestPublish,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GenerationRecord {
    generation: u64,
    data_len: u64,
    data_digest: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SlotManifest {
    current: GenerationRecord,
    previous: Option<GenerationRecord>,
}

impl SlotManifest {
    fn info(&self) -> SlotInfo {
        SlotInfo {
            generation: self.current.generation,
            previous_generation: self.previous.map(|record| record.generation),
        }
    }
}

fn data_file_name(generation: u64) -> String {
    format!("data-{generation:016x}.bin")
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

fn ensure_root_directory(root: &Path) -> Result<bool, SlotError> {
    let root_meta = match fs::symlink_metadata(root) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(SlotError::Io(error)),
    };
    if root_meta.file_type().is_symlink() {
        match fs::metadata(root) {
            Ok(meta) if meta.is_dir() => Ok(true),
            Ok(_) => Err(SlotError::NotDedicated),
            Err(error) => Err(SlotError::Io(error)),
        }
    } else if root_meta.is_dir() {
        Ok(true)
    } else {
        Err(SlotError::NotDedicated)
    }
}

fn inspect_marker(marker: &Path) -> Result<Option<()>, SlotError> {
    let marker_meta = match fs::symlink_metadata(marker) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(SlotError::Io(error)),
    };
    if !marker_meta.file_type().is_file() {
        return Err(SlotError::Corrupt("slot marker"));
    }
    let bytes = read_bounded_path(marker, MARKER_BYTES.len(), "slot marker")?;
    if bytes.as_slice() != MARKER_BYTES {
        return Err(SlotError::Corrupt("slot marker"));
    }
    Ok(Some(()))
}

fn ensure_empty_directory(root: &Path) -> Result<(), SlotError> {
    let mut entries = fs::read_dir(root)?;
    if entries.next().is_some() {
        return Err(SlotError::NotDedicated);
    }
    Ok(())
}

fn create_marker(marker: &Path) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(marker)?;
    file.write_all(MARKER_BYTES)?;
    file.sync_all()
}

fn write_file_sync(path: &Path, bytes: &[u8]) -> Result<(), SlotError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

fn create_temp_file(root: &Path, kind: &str) -> Result<(PathBuf, File), SlotError> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    for _ in 0..64 {
        let sequence = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = root.join(format!(
            ".tmp-{kind}-{}-{nanos}-{sequence}",
            std::process::id()
        ));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(SlotError::Io(error)),
        }
    }
    Err(SlotError::Io(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "temporary file name exhausted",
    )))
}

#[cfg(unix)]
fn sync_dir(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

#[cfg(not(unix))]
fn sync_dir(_path: &Path) -> io::Result<()> {
    Ok(())
}

fn read_bounded_path(path: &Path, limit: usize, what: &'static str) -> Result<Vec<u8>, SlotError> {
    let file = File::open(path)?;
    read_bounded_file(file, limit, what)
}

fn read_bounded_file(file: File, limit: usize, what: &'static str) -> Result<Vec<u8>, SlotError> {
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(SlotError::OverBudget(what));
    }
    Ok(bytes)
}

fn encode_manifest(manifest: &SlotManifest) -> Vec<u8> {
    let mut out = Vec::with_capacity(MAX_MANIFEST_BYTES);
    out.extend_from_slice(MANIFEST_MAGIC);
    out.extend_from_slice(&MANIFEST_VERSION.to_le_bytes());
    put_record(&mut out, manifest.current);
    match manifest.previous {
        Some(previous) => {
            out.push(1);
            put_record(&mut out, previous);
        }
        None => out.push(0),
    }
    let digest = fnv1a64(&out);
    out.extend_from_slice(&digest.to_le_bytes());
    out
}

fn put_record(out: &mut Vec<u8>, record: GenerationRecord) {
    out.extend_from_slice(&record.generation.to_le_bytes());
    out.extend_from_slice(&record.data_len.to_le_bytes());
    out.extend_from_slice(&record.data_digest.to_le_bytes());
}

fn decode_manifest(bytes: &[u8]) -> Result<SlotManifest, SlotError> {
    if bytes.len() < 8 + 2 + 24 + 1 + 8 || bytes.len() > MAX_MANIFEST_BYTES {
        return Err(SlotError::Corrupt("manifest length"));
    }
    let body_len = bytes.len() - 8;
    let stored_digest = u64::from_le_bytes(
        bytes[body_len..]
            .try_into()
            .map_err(|_| SlotError::Corrupt("manifest digest"))?,
    );
    if fnv1a64(&bytes[..body_len]) != stored_digest {
        return Err(SlotError::Corrupt("manifest digest"));
    }
    let mut cursor = ManifestCursor::new(&bytes[..body_len]);
    if cursor.take(8)? != MANIFEST_MAGIC {
        return Err(SlotError::Corrupt("manifest magic"));
    }
    let version = cursor.u16()?;
    if version != MANIFEST_VERSION {
        return Err(SlotError::UnsupportedVersion(version));
    }
    let current = cursor.record()?;
    let previous = match cursor.u8()? {
        0 => None,
        1 => Some(cursor.record()?),
        _ => return Err(SlotError::Corrupt("manifest previous flag")),
    };
    if !cursor.is_empty() {
        return Err(SlotError::Corrupt("manifest trailing"));
    }
    validate_record(current)?;
    if let Some(previous) = previous {
        validate_record(previous)?;
        if previous.generation >= current.generation {
            return Err(SlotError::Corrupt("manifest generation order"));
        }
    }
    Ok(SlotManifest { current, previous })
}

fn validate_record(record: GenerationRecord) -> Result<(), SlotError> {
    if record.generation == 0 || record.data_len == 0 || record.data_len > MAX_ENCODED_BYTES as u64
    {
        return Err(SlotError::Corrupt("manifest record"));
    }
    Ok(())
}

struct ManifestCursor<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> ManifestCursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    fn is_empty(&self) -> bool {
        self.position == self.bytes.len()
    }

    fn take(&mut self, length: usize) -> Result<&'a [u8], SlotError> {
        let end = self
            .position
            .checked_add(length)
            .ok_or(SlotError::Corrupt("manifest overflow"))?;
        let bytes = self
            .bytes
            .get(self.position..end)
            .ok_or(SlotError::Corrupt("manifest truncated"))?;
        self.position = end;
        Ok(bytes)
    }

    fn u8(&mut self) -> Result<u8, SlotError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, SlotError> {
        let bytes: [u8; 2] = self
            .take(2)?
            .try_into()
            .map_err(|_| SlotError::Corrupt("manifest u16"))?;
        Ok(u16::from_le_bytes(bytes))
    }

    fn u64(&mut self) -> Result<u64, SlotError> {
        let bytes: [u8; 8] = self
            .take(8)?
            .try_into()
            .map_err(|_| SlotError::Corrupt("manifest u64"))?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn record(&mut self) -> Result<GenerationRecord, SlotError> {
        Ok(GenerationRecord {
            generation: self.u64()?,
            data_len: self.u64()?,
            data_digest: self.u64()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::FieldId;
    use crate::identity::StableEntityId;
    use crate::ids::StableTypeId;
    use crate::snapshot::{
        ComponentSnapshot, EntitySnapshot, FieldSnapshot, FieldValue, GlobalSnapshot,
        ModuleSnapshot, MAX_ENCODED_BYTES, MAX_MODULES,
    };
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_root(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "voxeldustry-snapshot-slot-{tag}-{}-{nanos}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn fixture(tick: u64) -> GlobalSnapshot {
        GlobalSnapshot {
            tick,
            fixed_hz: 60,
            next_entity_id: 10,
            definition: b"incubator-def-v1".to_vec(),
            modules: Vec::new(),
            entities: vec![EntitySnapshot {
                id: StableEntityId(1),
                components: vec![ComponentSnapshot {
                    type_id: StableTypeId::new(7001),
                    version: 1,
                    fields: vec![FieldSnapshot {
                        field_id: FieldId::new(1),
                        value: FieldValue::I32(tick as i32),
                    }],
                }],
            }],
            rule_timers: Vec::new(),
            entered: Vec::new(),
        }
    }

    fn manifest_bytes(store: &SnapshotSlotStore) -> Vec<u8> {
        fs::read(store.root().join(MANIFEST_FILE)).unwrap()
    }

    fn data_bytes(store: &SnapshotSlotStore, generation: u64) -> Vec<u8> {
        fs::read(store.root().join(data_file_name(generation))).unwrap()
    }

    fn temp_files(store: &SnapshotSlotStore) -> Vec<PathBuf> {
        fs::read_dir(store.root())
            .unwrap()
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(".tmp-"))
            })
            .collect()
    }

    #[test]
    fn slot_roundtrip_retains_previous_and_rejects_old_world_dirs() {
        let root = temp_root("roundtrip");
        let store = SnapshotSlotStore::open(&root).unwrap();
        assert_eq!(store.info().unwrap(), None);
        assert_eq!(store.read_current().unwrap(), None);
        assert_eq!(store.read_previous().unwrap(), None);

        let first = fixture(10);
        assert_eq!(
            store.write(0, &first).unwrap(),
            SlotInfo {
                generation: 1,
                previous_generation: None
            }
        );
        let loaded = store.read_current().unwrap().unwrap();
        assert_eq!(loaded.generation, 1);
        assert_eq!(loaded.previous_generation, None);
        assert_eq!(loaded.snapshot, first);

        let second = fixture(20);
        assert_eq!(
            store.write(1, &second).unwrap(),
            SlotInfo {
                generation: 2,
                previous_generation: Some(1)
            }
        );
        let loaded = store.read_current().unwrap().unwrap();
        assert_eq!(loaded.generation, 2);
        assert_eq!(loaded.previous_generation, Some(1));
        assert_eq!(loaded.snapshot, second);
        let previous = store.read_previous().unwrap().unwrap();
        assert_eq!(previous.generation, 1);
        assert_eq!(previous.snapshot, first);
        assert!(store.root().join(data_file_name(1)).is_file());
        assert!(store.root().join(data_file_name(2)).is_file());
        fs::remove_dir_all(&root).unwrap();

        // 旧世界目录（非空且无槽位标记）必须拒绝，且不被写入任何文件。
        let legacy = temp_root("legacy");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("world.meta"), b"old-world").unwrap();
        let before: Vec<_> = fs::read_dir(&legacy)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(matches!(
            SnapshotSlotStore::open(&legacy),
            Err(SlotError::NotDedicated)
        ));
        assert_eq!(fs::read(legacy.join("world.meta")).unwrap(), b"old-world");
        let after: Vec<_> = fs::read_dir(&legacy)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(before, after);
        assert!(!legacy.join(MARKER_FILE).exists());
        fs::remove_dir_all(&legacy).unwrap();
    }

    #[test]
    fn write_skips_orphan_generations_and_ignores_stale_temp_files() {
        let root = temp_root("orphan");
        let store = SnapshotSlotStore::open(&root).unwrap();
        let first = fixture(10);
        store.write(0, &first).unwrap();

        // 模拟 data rename 后崩溃留下的未引用代次与 stale 临时文件。
        fs::write(store.root().join(data_file_name(2)), b"orphan-gen2").unwrap();
        fs::write(store.root().join("data.tmp"), b"stale-data").unwrap();
        fs::write(store.root().join("manifest.tmp"), b"stale-manifest").unwrap();

        let second = fixture(20);
        assert_eq!(
            store.write(1, &second).unwrap(),
            SlotInfo {
                generation: 3,
                previous_generation: Some(1)
            }
        );
        assert_eq!(data_bytes(&store, 2), b"orphan-gen2");
        assert_eq!(
            fs::read(store.root().join("data.tmp")).unwrap(),
            b"stale-data"
        );
        assert_eq!(
            fs::read(store.root().join("manifest.tmp")).unwrap(),
            b"stale-manifest"
        );
        assert_eq!(store.read_current().unwrap().unwrap().snapshot, second);
        assert_eq!(store.read_previous().unwrap().unwrap().snapshot, first);
        assert!(temp_files(&store).is_empty());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn generation_overflow_is_rejected_without_touching_slot() {
        let root = temp_root("overflow");
        let store = SnapshotSlotStore::open(&root).unwrap();
        let snapshot = fixture(10);
        let encoded = snapshot.encode().unwrap();
        let record = GenerationRecord {
            generation: u64::MAX,
            data_len: encoded.len() as u64,
            data_digest: fnv1a64(&encoded),
        };
        write_file_sync(&store.root().join(data_file_name(u64::MAX)), &encoded).unwrap();
        let manifest = SlotManifest {
            current: record,
            previous: None,
        };
        write_file_sync(
            &store.root().join(MANIFEST_FILE),
            &encode_manifest(&manifest),
        )
        .unwrap();
        assert!(matches!(
            store.write(u64::MAX, &fixture(20)),
            Err(SlotError::GenerationOverflow)
        ));
        assert_eq!(store.read_current().unwrap().unwrap().snapshot, snapshot);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn write_rejects_stale_generation_lock_and_corruption_without_overwriting() {
        let root = temp_root("guards");
        let store = SnapshotSlotStore::open(&root).unwrap();
        let first = fixture(10);
        store.write(0, &first).unwrap();
        let original_manifest = manifest_bytes(&store);
        let original_data = data_bytes(&store, 1);

        let error = store.write(0, &fixture(20)).unwrap_err();
        assert!(matches!(
            error,
            SlotError::GenerationMismatch {
                expected: 0,
                actual: 1
            }
        ));
        assert_eq!(manifest_bytes(&store), original_manifest);
        assert_eq!(data_bytes(&store, 1), original_data);
        assert_eq!(store.read_current().unwrap().unwrap().snapshot, first);

        let held = OpenOptions::new()
            .read(true)
            .write(true)
            .open(store.root().join(LOCK_FILE))
            .unwrap();
        held.try_lock().unwrap();
        assert!(matches!(
            store.write(1, &fixture(20)),
            Err(SlotError::LockBusy)
        ));
        drop(held);
        assert_eq!(manifest_bytes(&store), original_manifest);
        assert_eq!(data_bytes(&store, 1), original_data);

        // 损坏当前数据：读取失败，写入拒绝且不改清单/数据，也不产生新代数据。
        let data_path = store.root().join(data_file_name(1));
        let mut corrupted = original_data.clone();
        corrupted[0] ^= 0xFF;
        fs::write(&data_path, &corrupted).unwrap();
        assert!(store.read_current().is_err());
        assert!(store.write(1, &fixture(20)).is_err());
        assert_eq!(manifest_bytes(&store), original_manifest);
        assert_eq!(fs::read(&data_path).unwrap(), corrupted);
        assert!(!store.root().join(data_file_name(2)).exists());
        fs::remove_dir_all(&root).unwrap();

        // 损坏清单：读取/写入都拒绝，原清单字节不被覆盖。
        let root = temp_root("manifest-corrupt");
        let store = SnapshotSlotStore::open(&root).unwrap();
        store.write(0, &fixture(10)).unwrap();
        let path = store.root().join(MANIFEST_FILE);
        let mut bad = fs::read(&path).unwrap();
        bad[10] ^= 0x01;
        fs::write(&path, &bad).unwrap();
        assert!(store.read_current().is_err());
        assert!(store.write(1, &fixture(20)).is_err());
        assert_eq!(fs::read(&path).unwrap(), bad);
        assert!(!store.root().join(data_file_name(2)).exists());
        fs::remove_dir_all(&root).unwrap();

        // 有界读取：超大 data 文件只读取预算+1 并拒绝。
        let root = temp_root("bounded");
        let store = SnapshotSlotStore::open(&root).unwrap();
        store.write(0, &fixture(10)).unwrap();
        let manifest = manifest_bytes(&store);
        fs::write(
            store.root().join(data_file_name(1)),
            vec![0u8; MAX_ENCODED_BYTES + 1],
        )
        .unwrap();
        assert!(matches!(
            store.read_current(),
            Err(SlotError::OverBudget("snapshot data"))
        ));
        assert!(store.write(1, &fixture(20)).is_err());
        assert_eq!(manifest_bytes(&store), manifest);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn injected_write_failures_before_switch_preserve_original_slot() {
        let root = temp_root("faults");
        let store = SnapshotSlotStore::open(&root).unwrap();
        let first = fixture(10);
        store.write(0, &first).unwrap();
        let manifest = manifest_bytes(&store);
        let data = data_bytes(&store, 1);

        assert!(store
            .write_with_fault(1, &fixture(20), FaultPoint::DuringTempDataWrite)
            .is_err());
        assert_eq!(manifest_bytes(&store), manifest);
        assert_eq!(data_bytes(&store, 1), data);
        assert!(!store.root().join(data_file_name(2)).exists());
        assert!(temp_files(&store).is_empty());
        assert_eq!(store.read_current().unwrap().unwrap().snapshot, first);

        assert!(store
            .write_with_fault(1, &fixture(20), FaultPoint::BeforeManifestSwitch)
            .is_err());
        assert_eq!(manifest_bytes(&store), manifest);
        assert_eq!(data_bytes(&store, 1), data);
        assert!(!store.root().join(data_file_name(2)).exists());
        assert!(temp_files(&store).is_empty());
        assert_eq!(store.read_current().unwrap().unwrap().snapshot, first);

        let second = fixture(20);
        assert_eq!(
            store.write(1, &second).unwrap(),
            SlotInfo {
                generation: 2,
                previous_generation: Some(1)
            }
        );
        assert_eq!(store.read_current().unwrap().unwrap().snapshot, second);
        assert_eq!(store.read_previous().unwrap().unwrap().snapshot, first);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn post_publish_sync_failure_and_competing_manifest_keep_committed_data() {
        let root = temp_root("post-publish");
        let store = SnapshotSlotStore::open(&root).unwrap();
        let first = fixture(10);
        store.write(0, &first).unwrap();
        let second = fixture(20);
        store.write(1, &second).unwrap();
        let third = fixture(30);
        let error = store
            .write_with_fault(2, &third, FaultPoint::AfterManifestPublish)
            .unwrap_err();
        // 发布后同步失败必须可辨识，且清单已经切换：不得删除已提交数据或误报损坏。
        assert!(
            matches!(error, SlotError::PublishedSyncFailed(_)),
            "{error:?}"
        );
        assert_eq!(
            store.info().unwrap(),
            Some(SlotInfo {
                generation: 3,
                previous_generation: Some(2),
            })
        );
        assert_eq!(store.read_current().unwrap().unwrap().snapshot, third);
        assert_eq!(store.read_previous().unwrap().unwrap().snapshot, second);
        assert_eq!(store.write(3, &fixture(40)).unwrap().generation, 4);
        // 上次同步失败时没有回收 gen1，它此后成为孤儿也必须保留；本次仅回收 gen2。
        assert!(store.root().join(data_file_name(1)).is_file());
        assert!(!store.root().join(data_file_name(2)).exists());
        assert!(store.root().join(data_file_name(3)).is_file());
        assert!(store.root().join(data_file_name(4)).is_file());
        assert!(temp_files(&store).is_empty());
        fs::remove_dir_all(&root).unwrap();

        let root = temp_root("competing");
        let store = SnapshotSlotStore::open(&root).unwrap();
        let first = fixture(10);
        store.write(0, &first).unwrap();
        let second = fixture(20);
        store.write(1, &second).unwrap();
        let third = fixture(30);
        let error = store
            .write_with_fault(2, &third, FaultPoint::PublishCompetingManifest)
            .unwrap_err();
        assert!(matches!(
            error,
            SlotError::GenerationMismatch {
                expected: 2,
                actual: 3
            }
        ));
        // 另一个清单已经引用了新数据代次：清理不得删除该文件或旧 previous。
        assert!(store.root().join(data_file_name(1)).is_file());
        assert!(store.root().join(data_file_name(2)).is_file());
        assert!(store.root().join(data_file_name(3)).is_file());
        assert_eq!(store.read_current().unwrap().unwrap().snapshot, third);
        assert_eq!(store.read_previous().unwrap().unwrap().snapshot, second);
        assert!(temp_files(&store).is_empty());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn consecutive_generations_reclaim_only_evicted_previous() {
        let root = temp_root("consecutive");
        let store = SnapshotSlotStore::open(&root).unwrap();
        let snapshots: Vec<_> = (1..=5u64)
            .map(|generation| fixture(generation * 10))
            .collect();
        assert_eq!(
            store.write(0, &snapshots[0]).unwrap(),
            SlotInfo {
                generation: 1,
                previous_generation: None,
            }
        );
        for generation in 2..=5u64 {
            let info = store
                .write(generation - 1, &snapshots[(generation - 1) as usize])
                .unwrap();
            assert_eq!(
                info,
                SlotInfo {
                    generation,
                    previous_generation: Some(generation - 1),
                }
            );
            assert!(store.root().join(data_file_name(generation - 1)).is_file());
            assert!(store.root().join(data_file_name(generation)).is_file());
            if generation >= 3 {
                assert!(!store.root().join(data_file_name(generation - 2)).exists());
            }
            let current = store.read_current().unwrap().unwrap();
            assert_eq!(current.generation, generation);
            assert_eq!(current.snapshot, snapshots[(generation - 1) as usize]);
            let previous = store.read_previous().unwrap().unwrap();
            assert_eq!(previous.generation, generation - 1);
            assert_eq!(previous.snapshot, snapshots[(generation - 2) as usize]);
        }
        assert!(!store.root().join(data_file_name(1)).exists());
        assert!(!store.root().join(data_file_name(2)).exists());
        assert!(!store.root().join(data_file_name(3)).exists());
        assert!(store.root().join(data_file_name(4)).is_file());
        assert!(store.root().join(data_file_name(5)).is_file());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn failed_switch_does_not_reclaim_previous_or_referenced_data() {
        let root = temp_root("switch-fail");
        let store = SnapshotSlotStore::open(&root).unwrap();
        let first = fixture(10);
        let second = fixture(20);
        store.write(0, &first).unwrap();
        store.write(1, &second).unwrap();
        let manifest = manifest_bytes(&store);
        let third = fixture(30);
        assert!(matches!(
            store.write_with_fault(2, &third, FaultPoint::BeforeManifestSwitch),
            Err(SlotError::Io(_))
        ));
        assert_eq!(manifest_bytes(&store), manifest);
        assert!(store.root().join(data_file_name(1)).is_file());
        assert!(store.root().join(data_file_name(2)).is_file());
        assert!(!store.root().join(data_file_name(3)).exists());
        assert_eq!(store.read_current().unwrap().unwrap().snapshot, second);
        assert_eq!(store.read_previous().unwrap().unwrap().snapshot, first);
        assert!(temp_files(&store).is_empty());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn orphan_and_unknown_files_are_never_deleted() {
        let root = temp_root("orphan-reclaim");
        let store = SnapshotSlotStore::open(&root).unwrap();
        let first = fixture(10);
        let second = fixture(20);
        let third = fixture(30);
        store.write(0, &first).unwrap();
        fs::write(store.root().join(data_file_name(2)), b"orphan-gen2").unwrap();
        fs::write(store.root().join("unknown-notes.txt"), b"keep-me").unwrap();
        fs::write(store.root().join("data-unknown.bin"), b"also-keep").unwrap();

        assert_eq!(
            store.write(1, &second).unwrap(),
            SlotInfo {
                generation: 3,
                previous_generation: Some(1),
            }
        );
        assert_eq!(
            store.write(3, &third).unwrap(),
            SlotInfo {
                generation: 4,
                previous_generation: Some(3),
            }
        );
        assert!(!store.root().join(data_file_name(1)).exists());
        assert_eq!(data_bytes(&store, 2), b"orphan-gen2");
        assert_eq!(
            fs::read(store.root().join("unknown-notes.txt")).unwrap(),
            b"keep-me"
        );
        assert_eq!(
            fs::read(store.root().join("data-unknown.bin")).unwrap(),
            b"also-keep"
        );
        assert!(store.root().join(data_file_name(3)).is_file());
        assert!(store.root().join(data_file_name(4)).is_file());
        assert_eq!(store.read_current().unwrap().unwrap().snapshot, third);
        assert_eq!(store.read_previous().unwrap().unwrap().snapshot, second);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn reclamation_failure_does_not_fail_committed_write() {
        let root = temp_root("reclaim-fail");
        let store = SnapshotSlotStore::open(&root).unwrap();
        let first = fixture(10);
        let second = fixture(20);
        let third = fixture(30);
        store.write(0, &first).unwrap();
        store.write(1, &second).unwrap();
        let blocked = store.root().join(data_file_name(1));
        fs::remove_file(&blocked).unwrap();
        fs::create_dir(&blocked).unwrap();
        fs::write(blocked.join("keep-child"), b"keep").unwrap();

        let info = store.write(2, &third).unwrap();
        assert_eq!(
            info,
            SlotInfo {
                generation: 3,
                previous_generation: Some(2),
            }
        );
        assert!(blocked.is_dir());
        assert_eq!(fs::read(blocked.join("keep-child")).unwrap(), b"keep");
        assert_eq!(store.read_current().unwrap().unwrap().snapshot, third);
        assert_eq!(store.read_previous().unwrap().unwrap().snapshot, second);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn concurrent_reads_do_not_report_false_corruption_during_reclamation() {
        let root = temp_root("concurrent-read");
        let store = SnapshotSlotStore::open(&root).unwrap();
        let initial = fixture(10);
        store.write(0, &initial).unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let mut readers = Vec::new();
        for _ in 0..2 {
            let root = root.clone();
            let done = Arc::clone(&done);
            readers.push(std::thread::spawn(move || {
                let reader = SnapshotSlotStore::open(&root).unwrap();
                let mut observed = 0usize;
                while !done.load(Ordering::Acquire) {
                    match reader.read_current() {
                        Ok(Some(loaded)) => {
                            assert_eq!(loaded.snapshot, fixture(loaded.generation * 10));
                            observed += 1;
                        }
                        Ok(None) => {}
                        Err(error) => panic!("并发读取当前代误报：{error:?}"),
                    }
                    match reader.read_previous() {
                        Ok(Some(loaded)) => {
                            assert_eq!(loaded.snapshot, fixture(loaded.generation * 10));
                            assert_eq!(loaded.previous_generation, None);
                            observed += 1;
                        }
                        Ok(None) => {}
                        Err(error) => panic!("并发读取上一代误报：{error:?}"),
                    }
                }
                assert!(reader.read_current().unwrap().is_some());
                observed
            }));
        }
        let total_generations = 40u64;
        for generation in 2..=total_generations {
            let info = store
                .write(generation - 1, &fixture(generation * 10))
                .unwrap();
            assert_eq!(info.generation, generation);
            assert_eq!(info.previous_generation, Some(generation - 1));
        }
        done.store(true, Ordering::Release);
        for reader in readers {
            assert!(reader.join().unwrap() > 0);
        }
        assert_eq!(
            store.info().unwrap(),
            Some(SlotInfo {
                generation: total_generations,
                previous_generation: Some(total_generations - 1),
            })
        );
        assert!(store
            .root()
            .join(data_file_name(total_generations))
            .is_file());
        assert!(store
            .root()
            .join(data_file_name(total_generations - 1))
            .is_file());
        assert!(!store.root().join(data_file_name(1)).exists());
        assert!(!store
            .root()
            .join(data_file_name(total_generations - 2))
            .exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn module_records_persist_and_slot_rejects_corruption_and_invalid_input() {
        let root = temp_root("modules");
        let store = SnapshotSlotStore::open(&root).unwrap();
        let mut snapshot = fixture(30);
        snapshot.modules = vec![
            ModuleSnapshot {
                id: "core:inventory".into(),
                version: 2,
                payload: vec![1, 2, 3, 4],
            },
            ModuleSnapshot {
                id: "lab:weather".into(),
                version: 1,
                payload: vec![5, 6, 7],
            },
        ];
        let info = store.write(0, &snapshot).unwrap();
        assert_eq!(info.generation, 1);
        let loaded = store.read_current().unwrap().unwrap();
        assert_eq!(loaded.snapshot, snapshot);
        assert_eq!(loaded.snapshot.modules, snapshot.modules);
        let persisted = data_bytes(&store, 1);
        assert!(persisted.windows(4).any(|window| window == [1, 2, 3, 4]));
        let manifest = manifest_bytes(&store);

        // 非法模块输入必须在写入任何新代次前被拒绝。
        let mut invalid = snapshot.clone();
        invalid.modules[0].id = "missing_namespace".into();
        assert!(matches!(
            store.write(1, &invalid),
            Err(SlotError::Snapshot(SnapshotError::Invalid(_)))
        ));
        let mut invalid = snapshot.clone();
        invalid.modules[0].version = 0;
        assert!(matches!(
            store.write(1, &invalid),
            Err(SlotError::Snapshot(SnapshotError::Invalid(_)))
        ));
        let mut invalid = snapshot.clone();
        invalid.modules = (0..=MAX_MODULES)
            .map(|index| ModuleSnapshot {
                id: format!("lab:module_{index}"),
                version: 1,
                payload: Vec::new(),
            })
            .collect();
        assert!(matches!(
            store.write(1, &invalid),
            Err(SlotError::Snapshot(SnapshotError::OverBudget("modules")))
        ));
        assert_eq!(manifest_bytes(&store), manifest);
        assert!(!store.root().join(data_file_name(2)).exists());

        // 损坏已提交模块负载的磁盘数据必须被读取拒绝，且不覆盖现有槽位。
        let data_path = store.root().join(data_file_name(1));
        let mut corrupted = persisted.clone();
        let position = corrupted
            .windows(4)
            .position(|window| window == [1, 2, 3, 4])
            .expect("module payload bytes");
        corrupted[position] ^= 0xFF;
        fs::write(&data_path, &corrupted).unwrap();
        assert!(matches!(
            store.read_current(),
            Err(SlotError::Corrupt("snapshot data digest"))
        ));
        assert!(store.write(1, &fixture(40)).is_err());
        assert_eq!(fs::read(&data_path).unwrap(), corrupted);
        assert_eq!(manifest_bytes(&store), manifest);
        assert!(!store.root().join(data_file_name(2)).exists());
        fs::remove_dir_all(&root).unwrap();
    }
}
