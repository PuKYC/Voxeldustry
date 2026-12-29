//! §8.1–8.3 通用保存归属：Global / Partition(provider, key) / Transient。
//!
//! 常驻实体保持 [`GlobalSnapshot`] 原有顶层字段与线格式；分区实体按
//! `(provider, key)` 分组后，复用现有 `EntitySnapshot`、`RuleTimer`、`RuleEntered`
//! 编解码写入有界、版本化的 [`ModuleSnapshot`] 记录，与常驻快照一起放入同代
//! `GlobalSnapshot` 容器。临时实体只允许不携带模拟状态、也不被计时器或进入状态
//! 引用的可丢弃实例。其他模块记录原样保留。
//!
//! 本模块不读取旧存档、不涉及体素，也不依赖 `World`；重组后的
//! [`OwnedSnapshot::snapshot`] 已移除归属模块，非归属模块按原位置保留，须由
//! 宿主消费并校验后再交给 `simulation::runtime::restore_candidate`。

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use super::slot::{SlotError, SlotInfo, SnapshotSlotStore};
use super::{
    EntitySnapshot, GlobalSnapshot, ModuleSnapshot, RuleEntered, RuleTimer, SnapshotError,
    MAX_ENTITIES, MAX_MODULE_PAYLOAD_BYTES,
};
use crate::identity::StableEntityId;

/// 归属模块 ID 的保留前缀（`snapshot:ownership_<fnv64>`）。
const OWNERSHIP_MODULE_PREFIX: &str = "snapshot:ownership_";
/// 归属模块记录的格式版本。
pub const OWNERSHIP_MODULE_VERSION: u32 = 1;
/// 分区负载魔数。
const PARTITION_PAYLOAD_MAGIC: &[u8; 8] = b"VXOWNP01";
/// 分区负载格式版本。
const PARTITION_PAYLOAD_VERSION: u16 = 1;
/// provider 与 key 的 UTF-8 字节上限。
pub const MAX_PARTITION_LABEL_BYTES: usize = 64;
/// 复用 `GlobalSnapshot::encode` 承载分区实体时使用的占位定义标识。
const PARTITION_INNER_DEFINITION: &[u8] = b"partition";

/// 单个实体的显式保存归属。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SaveOwnership {
    /// 常驻实体，留在 `GlobalSnapshot` 顶层原格式中。
    Global,
    /// 由模块管理的分区实体，写入按 `(provider, key)` 分段的归属模块。
    Partition { provider: String, key: String },
    /// 明确允许丢弃的临时实体；影响未来模拟时拒绝保存。
    Transient,
}

impl SaveOwnership {
    /// 构造分区归属。
    #[must_use]
    pub fn partition(provider: impl Into<String>, key: impl Into<String>) -> Self {
        Self::Partition {
            provider: provider.into(),
            key: key.into(),
        }
    }
}

/// 稳定实体 ID 到保存归属的映射。
///
/// 内部按数值 ID 排序，保证校验、编码与错误报告与调用方插入顺序无关。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OwnershipMap {
    entries: BTreeMap<u64, SaveOwnership>,
}

impl OwnershipMap {
    /// 空归属表。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 插入或替换一个实体的归属。
    pub fn insert(
        &mut self,
        id: StableEntityId,
        ownership: SaveOwnership,
    ) -> Option<SaveOwnership> {
        self.entries.insert(id.0, ownership)
    }

    /// 查询实体归属。
    #[must_use]
    pub fn get(&self, id: &StableEntityId) -> Option<&SaveOwnership> {
        self.entries.get(&id.0)
    }

    /// 是否存在该实体的归属。
    #[must_use]
    pub fn contains_key(&self, id: &StableEntityId) -> bool {
        self.entries.contains_key(&id.0)
    }

    /// 移除实体归属。
    pub fn remove(&mut self, id: &StableEntityId) -> Option<SaveOwnership> {
        self.entries.remove(&id.0)
    }

    /// 归属条目数量。
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 按稳定实体 ID 升序遍历归属。
    pub fn iter(&self) -> impl Iterator<Item = (StableEntityId, &SaveOwnership)> {
        self.entries
            .iter()
            .map(|(&id, owner)| (StableEntityId(id), owner))
    }
}

impl FromIterator<(StableEntityId, SaveOwnership)> for OwnershipMap {
    fn from_iter<I: IntoIterator<Item = (StableEntityId, SaveOwnership)>>(iter: I) -> Self {
        let mut map = Self::new();
        for (id, owner) in iter {
            map.insert(id, owner);
        }
        map
    }
}

impl<const N: usize> From<[(StableEntityId, SaveOwnership); N]> for OwnershipMap {
    fn from(items: [(StableEntityId, SaveOwnership); N]) -> Self {
        items.into_iter().collect()
    }
}

/// 归属注册与数量预算。
///
/// 只有显式注册的 `(provider, key)` 才允许出现；默认不允许任何临时实体，
/// 需要调用 [`Self::with_budgets`] 显式放开并有界约束。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnershipRegistry {
    max_total_entities: usize,
    max_global_entities: usize,
    max_transient_entities: usize,
    partitions: BTreeMap<(String, String), usize>,
}

impl Default for OwnershipRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl OwnershipRegistry {
    /// 默认预算：总量与常驻上限为 [`MAX_ENTITIES`]，不允许临时实体，分区未注册。
    #[must_use]
    pub fn new() -> Self {
        Self {
            max_total_entities: MAX_ENTITIES,
            max_global_entities: MAX_ENTITIES,
            max_transient_entities: 0,
            partitions: BTreeMap::new(),
        }
    }

    /// 显式设置已保存实体总量、常驻实体与临时实体预算。
    #[must_use]
    pub fn with_budgets(
        mut self,
        max_total_entities: usize,
        max_global_entities: usize,
        max_transient_entities: usize,
    ) -> Self {
        self.max_total_entities = max_total_entities;
        self.max_global_entities = max_global_entities;
        self.max_transient_entities = max_transient_entities;
        self
    }

    /// 显式允许一个 `(provider, key)` 分区并设置其实体数量上限。
    pub fn register_partition(
        &mut self,
        provider: &str,
        key: &str,
        max_entities: usize,
    ) -> Result<(), OwnershipError> {
        validate_label("provider", provider)?;
        validate_label("key", key)?;
        let pair = (provider.to_owned(), key.to_owned());
        if self.partitions.contains_key(&pair) {
            return Err(OwnershipError::DuplicatePartitionRegistration {
                provider: provider.to_owned(),
                key: key.to_owned(),
            });
        }
        self.partitions.insert(pair, max_entities);
        Ok(())
    }

    /// 已注册分区的数量预算；未注册时为 `None`。
    #[must_use]
    pub fn partition_budget(&self, provider: &str, key: &str) -> Option<usize> {
        self.partitions
            .get(&(provider.to_owned(), key.to_owned()))
            .copied()
    }
}

/// 归属校验、分解/重组与持久化错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OwnershipError {
    /// 底层 `GlobalSnapshot` 校验或编解码失败。
    Snapshot(SnapshotError),
    /// provider/key 标签为空、过长或含控制字符。
    InvalidLabel(&'static str),
    /// 同一 `(provider, key)` 被重复注册。
    DuplicatePartitionRegistration { provider: String, key: String },
    /// 分区未在注册表中显式允许。
    UnknownPartition { provider: String, key: String },
    /// 快照中的实体缺少保存归属。
    MissingOwnership(StableEntityId),
    /// 归属表引用了快照中不存在且非临时的实体。
    UnknownEntity(StableEntityId),
    /// 实体 ID 0 非法。
    InvalidEntityId(StableEntityId),
    /// 同一实体 ID 同时出现在多个段中。
    CrossSegmentDuplicate(StableEntityId),
    /// 同一分区出现多个归属模块段。
    DuplicatePartitionSegment { provider: String, key: String },
    /// 临时实体仍携带模拟组件或规则计时/进入状态。
    TransientAffectsSimulation(StableEntityId),
    /// 某类实体的数量超过注册预算。
    BudgetExceeded {
        scope: String,
        limit: usize,
        actual: usize,
    },
    /// 调用方模块使用了保留的归属模块 ID 前缀。
    ReservedModuleId(String),
    /// 归属模块版本不受支持。
    UnsupportedModuleVersion { module: String, version: u32 },
    /// 归属模块负载损坏或结构不符。
    CorruptModule(&'static str),
    /// 归属模块 ID 与其负载中的 `(provider, key)` 不一致。
    ModuleIdMismatch,
    /// 新归属模块 ID 与已有模块 ID 冲突。
    ModuleIdCollision(String),
}

impl fmt::Display for OwnershipError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Snapshot(error) => write!(f, "快照错误：{error}"),
            Self::InvalidLabel(field) => write!(f, "{field} 必须非空、至多 64 字节且不含控制字符"),
            Self::DuplicatePartitionRegistration { provider, key } => {
                write!(f, "重复注册分区 {provider}/{key}")
            }
            Self::UnknownPartition { provider, key } => {
                write!(f, "未注册的分区 {provider}/{key}")
            }
            Self::MissingOwnership(id) => write!(f, "实体 {} 缺少保存归属", id.0),
            Self::UnknownEntity(id) => write!(f, "归属表引用不存在的实体 {}", id.0),
            Self::InvalidEntityId(id) => write!(f, "非法实体 ID {}", id.0),
            Self::CrossSegmentDuplicate(id) => {
                write!(f, "实体 {} 在多个保存段中重复出现", id.0)
            }
            Self::DuplicatePartitionSegment { provider, key } => {
                write!(f, "分区 {provider}/{key} 出现重复段")
            }
            Self::TransientAffectsSimulation(id) => {
                write!(f, "临时实体 {} 仍影响未来模拟，拒绝丢弃", id.0)
            }
            Self::BudgetExceeded {
                scope,
                limit,
                actual,
            } => write!(f, "{scope} 超出预算：{actual} > {limit}"),
            Self::ReservedModuleId(id) => write!(f, "模块 ID {id} 使用了归属保留前缀"),
            Self::UnsupportedModuleVersion { module, version } => {
                write!(f, "归属模块 {module} 版本 {version} 不受支持")
            }
            Self::CorruptModule(what) => write!(f, "归属模块损坏：{what}"),
            Self::ModuleIdMismatch => write!(f, "归属模块 ID 与分区分段不一致"),
            Self::ModuleIdCollision(id) => write!(f, "归属模块 ID {id} 与已有模块冲突"),
        }
    }
}

impl std::error::Error for OwnershipError {}

impl From<SnapshotError> for OwnershipError {
    fn from(error: SnapshotError) -> Self {
        Self::Snapshot(error)
    }
}

/// 组装后的逻辑快照：可直接交给 `restore_candidate` 的常驻/分区合并快照
/// 与恢复后的归属表。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnedSnapshot {
    /// 已移除归属模块的所有实体、计时、entered，以及按原相对位置保留的非归属模块。
    ///
    /// 非归属模块仍需宿主消费并校验；未认领模块会继续被 `restore_candidate` 拒绝。
    pub snapshot: GlobalSnapshot,
    /// 恢复后每个已保存实体的归属（不含已丢弃的 Transient）。
    pub ownership: OwnershipMap,
}

impl OwnedSnapshot {
    /// 按当前归属重新分解为写入同代容器的 `GlobalSnapshot`。
    pub fn stored(&self, registry: &OwnershipRegistry) -> Result<GlobalSnapshot, OwnershipError> {
        decompose(&self.snapshot, &self.ownership, registry)
    }

    /// 在同一快照代次内原子地把实体移动到新归属。
    ///
    /// 先完整校验目标注册、预算、临时实体限制及跨段唯一性，并对候选调用
    /// [`Self::stored`] 验证实际模块数、负载与编码字节预算；任何失败都不修改
    /// 当前快照。成功后在重新分解出的单个 `GlobalSnapshot` 中旧段删除与新段写入
    /// 同时生效，不会出现跨代或双份权威数据。
    pub fn move_entity(
        &mut self,
        entity: StableEntityId,
        target: SaveOwnership,
        registry: &OwnershipRegistry,
    ) -> Result<(), OwnershipError> {
        if !self.snapshot.entities.iter().any(|item| item.id == entity) {
            return Err(OwnershipError::UnknownEntity(entity));
        }
        if !self.ownership.contains_key(&entity) {
            return Err(OwnershipError::MissingOwnership(entity));
        }
        let mut candidate_ownership = self.ownership.clone();
        candidate_ownership.insert(entity, target.clone());
        validate_ownership(&self.snapshot, &candidate_ownership, registry)?;
        let mut candidate_snapshot = self.snapshot.clone();
        if matches!(target, SaveOwnership::Transient) {
            candidate_snapshot.entities.retain(|item| item.id != entity);
            candidate_snapshot
                .rule_timers
                .retain(|item| item.entity != entity);
            candidate_snapshot
                .entered
                .retain(|item| item.entity != entity);
            candidate_snapshot.validate()?;
            candidate_ownership.remove(&entity);
        }
        let candidate = Self {
            snapshot: candidate_snapshot,
            ownership: candidate_ownership,
        };
        // 以实际分解结果校验模块数量、负载与总编码字节预算后才提交。
        let _ = candidate.stored(registry)?;
        self.snapshot = candidate.snapshot;
        self.ownership = candidate.ownership;
        Ok(())
    }

    /// 将当前代次写入独立槽位的下一代。
    pub fn write_slot(
        &self,
        store: &SnapshotSlotStore,
        expected_generation: u64,
        registry: &OwnershipRegistry,
    ) -> Result<SlotInfo, OwnershipPersistError> {
        let stored = self.stored(registry)?;
        store
            .write(expected_generation, &stored)
            .map_err(OwnershipPersistError::Slot)
    }

    /// 读取并校验槽位当前代次，重组为可恢复的逻辑快照。
    pub fn read_slot(
        store: &SnapshotSlotStore,
        registry: &OwnershipRegistry,
    ) -> Result<Option<LoadedOwnedSnapshot>, OwnershipPersistError> {
        let Some(loaded) = store.read_current().map_err(OwnershipPersistError::Slot)? else {
            return Ok(None);
        };
        let owned = recompose(&loaded.snapshot, registry)?;
        Ok(Some(LoadedOwnedSnapshot {
            generation: loaded.generation,
            previous_generation: loaded.previous_generation,
            owned,
        }))
    }
}

/// 从槽位读出的重组逻辑快照及代次信息。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedOwnedSnapshot {
    pub generation: u64,
    pub previous_generation: Option<u64>,
    pub owned: OwnedSnapshot,
}

/// 槽位读写时的归属/槽位错误。
#[derive(Debug)]
pub enum OwnershipPersistError {
    Ownership(OwnershipError),
    Slot(SlotError),
}

impl fmt::Display for OwnershipPersistError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ownership(error) => write!(f, "归属快照错误：{error}"),
            Self::Slot(error) => write!(f, "槽位错误：{error}"),
        }
    }
}

impl std::error::Error for OwnershipPersistError {}

impl From<OwnershipError> for OwnershipPersistError {
    fn from(error: OwnershipError) -> Self {
        Self::Ownership(error)
    }
}

impl From<SlotError> for OwnershipPersistError {
    fn from(error: SlotError) -> Self {
        Self::Slot(error)
    }
}

/// 把一份逻辑 `GlobalSnapshot` 按归属分解为同代存储用的 `GlobalSnapshot`。
///
/// `Global` 实体、计时和 entered 保持顶层原格式；`Partition(provider, key)` 实体
/// 分段写入版本化 `ModuleSnapshot`；`Transient` 不写入但必须不携带模拟状态。
/// 输入中已有的其他模块记录原样保留。
pub fn decompose(
    snapshot: &GlobalSnapshot,
    ownership: &OwnershipMap,
    registry: &OwnershipRegistry,
) -> Result<GlobalSnapshot, OwnershipError> {
    snapshot.validate()?;
    validate_ownership(snapshot, ownership, registry)?;

    for module in &snapshot.modules {
        if module.id.starts_with(OWNERSHIP_MODULE_PREFIX) {
            return Err(OwnershipError::ReservedModuleId(module.id.clone()));
        }
    }

    let mut global_entities = Vec::new();
    let mut segments: BTreeMap<(String, String), PartitionSegment> = BTreeMap::new();
    for entity in &snapshot.entities {
        match ownership
            .get(&entity.id)
            .ok_or(OwnershipError::MissingOwnership(entity.id))?
        {
            SaveOwnership::Global => global_entities.push(entity.clone()),
            SaveOwnership::Partition { provider, key } => segments
                .entry((provider.clone(), key.clone()))
                .or_default()
                .entities
                .push(entity.clone()),
            SaveOwnership::Transient => {}
        }
    }

    let mut global_timers = Vec::new();
    for timer in &snapshot.rule_timers {
        match ownership
            .get(&timer.entity)
            .ok_or(OwnershipError::MissingOwnership(timer.entity))?
        {
            SaveOwnership::Global => global_timers.push(timer.clone()),
            SaveOwnership::Partition { provider, key } => segments
                .entry((provider.clone(), key.clone()))
                .or_default()
                .rule_timers
                .push(timer.clone()),
            SaveOwnership::Transient => {
                return Err(OwnershipError::TransientAffectsSimulation(timer.entity));
            }
        }
    }

    let mut global_entered = Vec::new();
    for entry in &snapshot.entered {
        match ownership
            .get(&entry.entity)
            .ok_or(OwnershipError::MissingOwnership(entry.entity))?
        {
            SaveOwnership::Global => global_entered.push(entry.clone()),
            SaveOwnership::Partition { provider, key } => segments
                .entry((provider.clone(), key.clone()))
                .or_default()
                .entered
                .push(entry.clone()),
            SaveOwnership::Transient => {
                return Err(OwnershipError::TransientAffectsSimulation(entry.entity));
            }
        }
    }

    let mut modules = snapshot.modules.clone();
    let mut module_ids: BTreeSet<String> = modules.iter().map(|module| module.id.clone()).collect();
    for ((provider, key), segment) in segments {
        let payload = encode_partition_payload(&provider, &key, &segment)?;
        let id = partition_module_id(&provider, &key);
        if !module_ids.insert(id.clone()) {
            return Err(OwnershipError::ModuleIdCollision(id));
        }
        modules.push(ModuleSnapshot {
            id,
            version: OWNERSHIP_MODULE_VERSION,
            payload,
        });
    }

    let stored = GlobalSnapshot {
        tick: snapshot.tick,
        fixed_hz: snapshot.fixed_hz,
        next_entity_id: snapshot.next_entity_id,
        definition: snapshot.definition.clone(),
        modules,
        entities: global_entities,
        rule_timers: global_timers,
        entered: global_entered,
    };
    stored.validate()?;
    let _ = stored.encode()?;
    Ok(stored)
}

/// 从同代存储的 `GlobalSnapshot` 重组可恢复逻辑快照。
///
/// 校验容器、版本、注册归属、分区块大小与跨段重复；移除归属模块后，非归属模块
/// 按原相对位置保留在 [`OwnedSnapshot::snapshot`] 的 `modules` 中，必须由宿主
/// 消费并校验，未认领模块仍会被 `restore_candidate` 拒绝。
pub fn recompose(
    stored: &GlobalSnapshot,
    registry: &OwnershipRegistry,
) -> Result<OwnedSnapshot, OwnershipError> {
    stored.validate()?;

    let mut entities: BTreeMap<u64, EntitySnapshot> = BTreeMap::new();
    let mut ownership = OwnershipMap::new();
    for entity in &stored.entities {
        entities.insert(entity.id.0, entity.clone());
        ownership.insert(entity.id, SaveOwnership::Global);
    }
    if stored.entities.len() > registry.max_global_entities {
        return Err(OwnershipError::BudgetExceeded {
            scope: "global entities".to_owned(),
            limit: registry.max_global_entities,
            actual: stored.entities.len(),
        });
    }
    let mut timers = stored.rule_timers.clone();
    let mut entered = stored.entered.clone();
    let mut preserved_modules = Vec::new();
    let mut seen_segments: BTreeSet<(String, String)> = BTreeSet::new();

    for module in &stored.modules {
        if !module.id.starts_with(OWNERSHIP_MODULE_PREFIX) {
            preserved_modules.push(module.clone());
            continue;
        }
        if module.version != OWNERSHIP_MODULE_VERSION {
            return Err(OwnershipError::UnsupportedModuleVersion {
                module: module.id.clone(),
                version: module.version,
            });
        }
        let (provider, key, inner) = decode_partition_payload(&module.payload)?;
        if module.id != partition_module_id(&provider, &key) {
            return Err(OwnershipError::ModuleIdMismatch);
        }
        let budget = registry.partition_budget(&provider, &key).ok_or_else(|| {
            OwnershipError::UnknownPartition {
                provider: provider.clone(),
                key: key.clone(),
            }
        })?;
        let count = inner.entities.len();
        if count > budget {
            return Err(OwnershipError::BudgetExceeded {
                scope: format!("partition {provider}/{key}"),
                limit: budget,
                actual: count,
            });
        }
        let segment_key = (provider.clone(), key.clone());
        if !seen_segments.insert(segment_key.clone()) {
            return Err(OwnershipError::DuplicatePartitionSegment { provider, key });
        }
        for entity in inner.entities {
            if entities.contains_key(&entity.id.0) {
                return Err(OwnershipError::CrossSegmentDuplicate(entity.id));
            }
            let id = entity.id;
            entities.insert(id.0, entity);
            ownership.insert(
                id,
                SaveOwnership::Partition {
                    provider: provider.clone(),
                    key: key.clone(),
                },
            );
        }
        timers.extend(inner.rule_timers);
        entered.extend(inner.entered);
    }

    if entities.len() > registry.max_total_entities {
        return Err(OwnershipError::BudgetExceeded {
            scope: "total entities".to_owned(),
            limit: registry.max_total_entities,
            actual: entities.len(),
        });
    }

    timers.sort_by(|a, b| (a.entity.0, a.rule.as_str()).cmp(&(b.entity.0, b.rule.as_str())));
    entered.sort_by(|a, b| (a.entity.0, a.rule.as_str()).cmp(&(b.entity.0, b.rule.as_str())));
    let snapshot = GlobalSnapshot {
        tick: stored.tick,
        fixed_hz: stored.fixed_hz,
        next_entity_id: stored.next_entity_id,
        definition: stored.definition.clone(),
        modules: preserved_modules,
        entities: entities.into_values().collect(),
        rule_timers: timers,
        entered,
    };
    snapshot.validate()?;
    Ok(OwnedSnapshot {
        snapshot,
        ownership,
    })
}

#[derive(Default)]
struct PartitionSegment {
    entities: Vec<EntitySnapshot>,
    rule_timers: Vec<RuleTimer>,
    entered: Vec<RuleEntered>,
}

fn validate_label(field: &'static str, value: &str) -> Result<(), OwnershipError> {
    if value.is_empty()
        || value.len() > MAX_PARTITION_LABEL_BYTES
        || value.chars().any(char::is_control)
    {
        return Err(OwnershipError::InvalidLabel(field));
    }
    Ok(())
}

fn validate_ownership(
    snapshot: &GlobalSnapshot,
    ownership: &OwnershipMap,
    registry: &OwnershipRegistry,
) -> Result<(), OwnershipError> {
    let entity_ids: BTreeSet<u64> = snapshot.entities.iter().map(|entity| entity.id.0).collect();
    for (&raw_id, owner) in &ownership.entries {
        if raw_id == 0 {
            return Err(OwnershipError::InvalidEntityId(StableEntityId(raw_id)));
        }
        match owner {
            SaveOwnership::Partition { provider, key } => {
                validate_label("provider", provider)?;
                validate_label("key", key)?;
                if registry.partition_budget(provider, key).is_none() {
                    return Err(OwnershipError::UnknownPartition {
                        provider: provider.clone(),
                        key: key.clone(),
                    });
                }
            }
            SaveOwnership::Global | SaveOwnership::Transient => {}
        }
        if !entity_ids.contains(&raw_id) && !matches!(owner, SaveOwnership::Transient) {
            return Err(OwnershipError::UnknownEntity(StableEntityId(raw_id)));
        }
    }

    let mut global_count = 0usize;
    let mut transient_count = 0usize;
    let mut partition_counts: BTreeMap<(String, String), usize> = BTreeMap::new();
    for entity in &snapshot.entities {
        match ownership
            .get(&entity.id)
            .ok_or(OwnershipError::MissingOwnership(entity.id))?
        {
            SaveOwnership::Global => global_count += 1,
            SaveOwnership::Partition { provider, key } => {
                *partition_counts
                    .entry((provider.clone(), key.clone()))
                    .or_insert(0) += 1;
            }
            SaveOwnership::Transient => {
                if !entity.components.is_empty() {
                    return Err(OwnershipError::TransientAffectsSimulation(entity.id));
                }
                transient_count += 1;
            }
        }
    }
    for (&raw_id, owner) in &ownership.entries {
        if !entity_ids.contains(&raw_id) && matches!(owner, SaveOwnership::Transient) {
            transient_count += 1;
        }
    }
    for timer in &snapshot.rule_timers {
        let owner = ownership
            .get(&timer.entity)
            .ok_or(OwnershipError::MissingOwnership(timer.entity))?;
        if matches!(owner, SaveOwnership::Transient) {
            return Err(OwnershipError::TransientAffectsSimulation(timer.entity));
        }
    }
    for entry in &snapshot.entered {
        let owner = ownership
            .get(&entry.entity)
            .ok_or(OwnershipError::MissingOwnership(entry.entity))?;
        if matches!(owner, SaveOwnership::Transient) {
            return Err(OwnershipError::TransientAffectsSimulation(entry.entity));
        }
    }

    let partition_total = partition_counts
        .values()
        .try_fold(0usize, |total, &count| total.checked_add(count))
        .ok_or(OwnershipError::Snapshot(SnapshotError::Overflow(
            "partition entity count",
        )))?;
    let total = global_count
        .checked_add(partition_total)
        .ok_or(OwnershipError::Snapshot(SnapshotError::Overflow(
            "entity count",
        )))?;
    if total > registry.max_total_entities {
        return Err(OwnershipError::BudgetExceeded {
            scope: "total entities".to_owned(),
            limit: registry.max_total_entities,
            actual: total,
        });
    }
    if global_count > registry.max_global_entities {
        return Err(OwnershipError::BudgetExceeded {
            scope: "global entities".to_owned(),
            limit: registry.max_global_entities,
            actual: global_count,
        });
    }
    if transient_count > registry.max_transient_entities {
        return Err(OwnershipError::BudgetExceeded {
            scope: "transient entities".to_owned(),
            limit: registry.max_transient_entities,
            actual: transient_count,
        });
    }
    for ((provider, key), count) in partition_counts {
        let limit = registry.partition_budget(&provider, &key).ok_or_else(|| {
            OwnershipError::UnknownPartition {
                provider: provider.clone(),
                key: key.clone(),
            }
        })?;
        if count > limit {
            return Err(OwnershipError::BudgetExceeded {
                scope: format!("partition {provider}/{key}"),
                limit,
                actual: count,
            });
        }
    }
    Ok(())
}

fn partition_module_id(provider: &str, key: &str) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for part in [provider.as_bytes(), b"\0", key.as_bytes()] {
        for &byte in part {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    format!("{OWNERSHIP_MODULE_PREFIX}{hash:016x}")
}

fn encode_partition_payload(
    provider: &str,
    key: &str,
    segment: &PartitionSegment,
) -> Result<Vec<u8>, OwnershipError> {
    validate_label("provider", provider)?;
    validate_label("key", key)?;
    let mut entities = segment.entities.clone();
    entities.sort_by_key(|entity| entity.id.0);
    let next_entity_id = entities
        .last()
        .map(|entity| entity.id.0)
        .unwrap_or(0)
        .checked_add(1)
        .ok_or(OwnershipError::Snapshot(SnapshotError::Overflow(
            "partition next_entity_id",
        )))?;
    let mut timers = segment.rule_timers.clone();
    timers.sort_by(|a, b| (a.entity.0, a.rule.as_str()).cmp(&(b.entity.0, b.rule.as_str())));
    let mut entered = segment.entered.clone();
    entered.sort_by(|a, b| (a.entity.0, a.rule.as_str()).cmp(&(b.entity.0, b.rule.as_str())));
    let inner = GlobalSnapshot {
        tick: 0,
        fixed_hz: 1,
        next_entity_id,
        definition: PARTITION_INNER_DEFINITION.to_vec(),
        modules: Vec::new(),
        entities,
        rule_timers: timers,
        entered,
    };
    let body = inner.encode()?;
    let mut payload = Vec::with_capacity(
        PARTITION_PAYLOAD_MAGIC.len() + 2 + 4 + provider.len() + 4 + key.len() + body.len(),
    );
    payload.extend_from_slice(PARTITION_PAYLOAD_MAGIC);
    payload.extend_from_slice(&PARTITION_PAYLOAD_VERSION.to_le_bytes());
    write_label(&mut payload, provider)?;
    write_label(&mut payload, key)?;
    payload.extend_from_slice(&body);
    if payload.len() > MAX_MODULE_PAYLOAD_BYTES {
        return Err(OwnershipError::Snapshot(SnapshotError::OverBudget(
            "module payload",
        )));
    }
    Ok(payload)
}

fn write_label(out: &mut Vec<u8>, value: &str) -> Result<(), OwnershipError> {
    validate_label("label", value)?;
    let length = u32::try_from(value.len())
        .map_err(|_| OwnershipError::Snapshot(SnapshotError::OverBudget("partition label")))?;
    out.extend_from_slice(&length.to_le_bytes());
    out.extend_from_slice(value.as_bytes());
    Ok(())
}

fn decode_partition_payload(
    payload: &[u8],
) -> Result<(String, String, GlobalSnapshot), OwnershipError> {
    if payload.len() > MAX_MODULE_PAYLOAD_BYTES {
        return Err(OwnershipError::Snapshot(SnapshotError::OverBudget(
            "module payload",
        )));
    }
    let mut cursor = PayloadCursor::new(payload);
    if cursor.take(PARTITION_PAYLOAD_MAGIC.len())? != PARTITION_PAYLOAD_MAGIC {
        return Err(OwnershipError::CorruptModule("partition payload magic"));
    }
    if cursor.u16()? != PARTITION_PAYLOAD_VERSION {
        return Err(OwnershipError::CorruptModule("partition payload version"));
    }
    let provider = cursor.label()?;
    let key = cursor.label()?;
    let body = cursor.remaining();
    if body.is_empty() {
        return Err(OwnershipError::CorruptModule("partition payload body"));
    }
    let inner = GlobalSnapshot::decode(body)?;
    if !inner.modules.is_empty()
        || inner.tick != 0
        || inner.fixed_hz != 1
        || inner.definition.as_slice() != PARTITION_INNER_DEFINITION
    {
        return Err(OwnershipError::CorruptModule("partition payload header"));
    }
    Ok((provider, key, inner))
}

struct PayloadCursor<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> PayloadCursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    fn take(&mut self, length: usize) -> Result<&'a [u8], OwnershipError> {
        let end = self
            .position
            .checked_add(length)
            .ok_or(OwnershipError::CorruptModule("partition payload overflow"))?;
        let slice = self
            .bytes
            .get(self.position..end)
            .ok_or(OwnershipError::CorruptModule("partition payload truncated"))?;
        self.position = end;
        Ok(slice)
    }

    fn u16(&mut self) -> Result<u16, OwnershipError> {
        let bytes: [u8; 2] = self
            .take(2)?
            .try_into()
            .map_err(|_| OwnershipError::CorruptModule("partition payload u16"))?;
        Ok(u16::from_le_bytes(bytes))
    }

    fn u32(&mut self) -> Result<u32, OwnershipError> {
        let bytes: [u8; 4] = self
            .take(4)?
            .try_into()
            .map_err(|_| OwnershipError::CorruptModule("partition payload u32"))?;
        Ok(u32::from_le_bytes(bytes))
    }

    fn label(&mut self) -> Result<String, OwnershipError> {
        let length = self.u32()? as usize;
        if length == 0 || length > MAX_PARTITION_LABEL_BYTES {
            return Err(OwnershipError::CorruptModule("partition label length"));
        }
        let value = std::str::from_utf8(self.take(length)?)
            .map_err(|_| OwnershipError::CorruptModule("partition label UTF-8"))?;
        validate_label("partition label", value)
            .map_err(|_| OwnershipError::CorruptModule("partition label"))?;
        Ok(value.to_owned())
    }

    fn remaining(&self) -> &'a [u8] {
        &self.bytes[self.position..]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::rules::RuleCapabilities;
    use crate::definition::{DeclarationFile, FieldId, HostAuthorization};
    use crate::dynamic::{DynamicValue, DynamicWorld};
    use crate::identity::StableEntityId;
    use crate::ids::StableTypeId;
    use crate::modding::{preflight_api4, ManifestInput};
    use crate::simulation::runtime::{capture, install, restore_candidate, Budget};
    use crate::snapshot::{
        ComponentSnapshot, FieldSnapshot, FieldValue, MAX_MODULES, MAX_MODULE_PAYLOAD_BYTES,
    };
    use bevy::prelude::{App, FixedUpdate, MinimalPlugins};
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_root(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "voxeldustry-ownership-{tag}-{}-{nanos}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn entity(id: u64, type_id: u32, value: i32) -> EntitySnapshot {
        EntitySnapshot {
            id: StableEntityId(id),
            components: vec![ComponentSnapshot {
                type_id: StableTypeId::new(type_id),
                version: 1,
                fields: vec![
                    FieldSnapshot {
                        field_id: FieldId::new(1),
                        value: FieldValue::I32(value),
                    },
                    FieldSnapshot {
                        field_id: FieldId::new(2),
                        value: FieldValue::Raw {
                            tag: 9,
                            payload: vec![1, 2, 3],
                        },
                    },
                ],
            }],
        }
    }

    fn snapshot_with_entities(entities: Vec<EntitySnapshot>) -> GlobalSnapshot {
        let next = entities.iter().map(|item| item.id.0).max().unwrap_or(0) + 1;
        GlobalSnapshot {
            tick: 7,
            fixed_hz: 60,
            next_entity_id: next,
            definition: b"ownership-test-def".to_vec(),
            modules: Vec::new(),
            entities,
            rule_timers: Vec::new(),
            entered: Vec::new(),
        }
    }

    fn registry_north_south() -> OwnershipRegistry {
        let mut registry = OwnershipRegistry::new().with_budgets(16, 4, 2);
        registry.register_partition("region", "north", 2).unwrap();
        registry.register_partition("region", "south", 2).unwrap();
        registry
    }

    #[test]
    fn decompose_and_recompose_roundtrip_preserves_format_and_other_modules() {
        let mut logical = snapshot_with_entities(vec![
            entity(1, 100, 11),
            entity(2, 200, 22),
            entity(3, 300, 33),
            EntitySnapshot {
                id: StableEntityId(5),
                components: Vec::new(),
            },
        ]);
        logical.rule_timers = vec![
            RuleTimer {
                entity: StableEntityId(1),
                rule: "lab:global".into(),
                remaining_ticks: 3,
            },
            RuleTimer {
                entity: StableEntityId(2),
                rule: "lab:north".into(),
                remaining_ticks: 2,
            },
        ];
        logical.entered = vec![
            RuleEntered {
                entity: StableEntityId(1),
                rule: "lab:enter_global".into(),
            },
            RuleEntered {
                entity: StableEntityId(3),
                rule: "lab:enter_south".into(),
            },
        ];
        logical.modules = vec![
            ModuleSnapshot {
                id: "core:inventory".into(),
                version: 2,
                payload: vec![4, 5, 6],
            },
            ModuleSnapshot {
                id: "lab:weather".into(),
                version: 1,
                payload: vec![7, 8],
            },
        ];
        let ownership = OwnershipMap::from([
            (StableEntityId(1), SaveOwnership::Global),
            (
                StableEntityId(2),
                SaveOwnership::partition("region", "north"),
            ),
            (
                StableEntityId(3),
                SaveOwnership::partition("region", "south"),
            ),
            (StableEntityId(5), SaveOwnership::Transient),
            (StableEntityId(4), SaveOwnership::Transient),
        ]);
        let registry = registry_north_south();

        let stored = decompose(&logical, &ownership, &registry).unwrap();
        assert_eq!(
            stored.entities,
            vec![entity(1, 100, 11)],
            "常驻实体保持顶层原格式"
        );
        assert_eq!(
            stored.rule_timers,
            vec![RuleTimer {
                entity: StableEntityId(1),
                rule: "lab:global".into(),
                remaining_ticks: 3,
            }]
        );
        assert_eq!(
            stored.entered,
            vec![RuleEntered {
                entity: StableEntityId(1),
                rule: "lab:enter_global".into(),
            }]
        );
        assert_eq!(stored.modules[0], logical.modules[0]);
        assert_eq!(stored.modules[1], logical.modules[1]);
        let ownership_modules: Vec<_> = stored
            .modules
            .iter()
            .filter(|module| module.id.starts_with(OWNERSHIP_MODULE_PREFIX))
            .collect();
        assert_eq!(ownership_modules.len(), 2);
        for module in &ownership_modules {
            assert_eq!(module.version, OWNERSHIP_MODULE_VERSION);
            assert!(module.payload.len() <= MAX_MODULE_PAYLOAD_BYTES);
        }
        assert!(stored
            .entities
            .iter()
            .all(|item| item.id != StableEntityId(2) && item.id != StableEntityId(3)));

        let bytes = stored.encode().unwrap();
        let decoded = GlobalSnapshot::decode(&bytes).unwrap();
        assert_eq!(decoded.encode().unwrap(), bytes);
        let owned = recompose(&decoded, &registry).unwrap();
        assert_eq!(
            owned.snapshot.modules, logical.modules,
            "非归属模块应原样保留在重组快照中"
        );
        assert_eq!(owned.snapshot.tick, logical.tick);
        assert_eq!(owned.snapshot.fixed_hz, logical.fixed_hz);
        assert_eq!(owned.snapshot.next_entity_id, logical.next_entity_id);
        assert_eq!(owned.snapshot.definition, logical.definition);
        assert_eq!(
            owned.snapshot.entities,
            vec![entity(1, 100, 11), entity(2, 200, 22), entity(3, 300, 33)]
        );
        assert_eq!(
            owned.snapshot.rule_timers,
            vec![
                RuleTimer {
                    entity: StableEntityId(1),
                    rule: "lab:global".into(),
                    remaining_ticks: 3,
                },
                RuleTimer {
                    entity: StableEntityId(2),
                    rule: "lab:north".into(),
                    remaining_ticks: 2,
                },
            ]
        );
        assert_eq!(
            owned.snapshot.entered,
            vec![
                RuleEntered {
                    entity: StableEntityId(1),
                    rule: "lab:enter_global".into(),
                },
                RuleEntered {
                    entity: StableEntityId(3),
                    rule: "lab:enter_south".into(),
                },
            ]
        );
        assert_eq!(owned.ownership.len(), 3);
        assert_eq!(
            owned.ownership.get(&StableEntityId(1)),
            Some(&SaveOwnership::Global)
        );
        assert_eq!(
            owned.ownership.get(&StableEntityId(2)),
            Some(&SaveOwnership::partition("region", "north"))
        );
        assert_eq!(
            owned.ownership.get(&StableEntityId(3)),
            Some(&SaveOwnership::partition("region", "south"))
        );
        assert!(!owned.ownership.contains_key(&StableEntityId(4)));
        assert!(!owned.ownership.contains_key(&StableEntityId(5)));
        assert!(owned.snapshot.validate().is_ok());
    }

    #[test]
    fn validation_rejects_unknown_missing_duplicate_transient_and_budget_errors() {
        let base = snapshot_with_entities(vec![entity(1, 100, 1), entity(2, 200, 2)]);
        let base_ownership = OwnershipMap::from([
            (StableEntityId(1), SaveOwnership::Global),
            (
                StableEntityId(2),
                SaveOwnership::partition("region", "north"),
            ),
        ]);
        let registry = registry_north_south();

        let mut duplicate_registration = OwnershipRegistry::new();
        duplicate_registration
            .register_partition("region", "north", 1)
            .unwrap();
        assert_eq!(
            duplicate_registration.register_partition("region", "north", 1),
            Err(OwnershipError::DuplicatePartitionRegistration {
                provider: "region".into(),
                key: "north".into(),
            })
        );
        assert_eq!(
            duplicate_registration.register_partition("", "north", 1),
            Err(OwnershipError::InvalidLabel("provider"))
        );
        assert_eq!(
            duplicate_registration.register_partition("region", "bad\nkey", 1),
            Err(OwnershipError::InvalidLabel("key"))
        );

        let mut missing = base_ownership.clone();
        missing.remove(&StableEntityId(2));
        assert_eq!(
            decompose(&base, &missing, &registry),
            Err(OwnershipError::MissingOwnership(StableEntityId(2)))
        );

        let mut unknown = base_ownership.clone();
        unknown.insert(StableEntityId(2), SaveOwnership::partition("moon", "far"));
        assert_eq!(
            decompose(&base, &unknown, &registry),
            Err(OwnershipError::UnknownPartition {
                provider: "moon".into(),
                key: "far".into(),
            })
        );

        let mut extra = base_ownership.clone();
        extra.insert(StableEntityId(99), SaveOwnership::Global);
        assert_eq!(
            decompose(&base, &extra, &registry),
            Err(OwnershipError::UnknownEntity(StableEntityId(99)))
        );

        let mut duplicate = base.clone();
        duplicate.entities.push(entity(2, 200, 2));
        assert!(matches!(
            decompose(&duplicate, &base_ownership, &registry),
            Err(OwnershipError::Snapshot(SnapshotError::Invalid(_)))
        ));

        let mut component_transient = snapshot_with_entities(vec![
            entity(1, 100, 1),
            entity(2, 200, 2),
            entity(3, 300, 3),
        ]);
        let mut transient_map = base_ownership.clone();
        transient_map.insert(StableEntityId(3), SaveOwnership::Transient);
        let mut transient_registry = OwnershipRegistry::new().with_budgets(16, 4, 1);
        transient_registry
            .register_partition("region", "north", 2)
            .unwrap();
        assert_eq!(
            decompose(&component_transient, &transient_map, &transient_registry),
            Err(OwnershipError::TransientAffectsSimulation(StableEntityId(
                3
            )))
        );

        component_transient.entities[2].components.clear();
        component_transient.rule_timers.push(RuleTimer {
            entity: StableEntityId(3),
            rule: "lab:tick".into(),
            remaining_ticks: 1,
        });
        assert_eq!(
            decompose(&component_transient, &transient_map, &transient_registry),
            Err(OwnershipError::TransientAffectsSimulation(StableEntityId(
                3
            )))
        );

        let mut default_transient = OwnershipMap::from([
            (StableEntityId(1), SaveOwnership::Global),
            (
                StableEntityId(2),
                SaveOwnership::partition("region", "north"),
            ),
            (StableEntityId(3), SaveOwnership::Transient),
        ]);
        let plain = snapshot_with_entities(vec![
            entity(1, 100, 1),
            entity(2, 200, 2),
            EntitySnapshot {
                id: StableEntityId(3),
                components: Vec::new(),
            },
        ]);
        let mut no_transient = OwnershipRegistry::new().with_budgets(16, 4, 0);
        no_transient
            .register_partition("region", "north", 2)
            .unwrap();
        assert_eq!(
            decompose(&plain, &default_transient, &no_transient),
            Err(OwnershipError::BudgetExceeded {
                scope: "transient entities".into(),
                limit: 0,
                actual: 1,
            })
        );

        let mut small_partition = OwnershipRegistry::new().with_budgets(16, 4, 0);
        small_partition
            .register_partition("region", "north", 1)
            .unwrap();
        assert_eq!(
            decompose(
                &snapshot_with_entities(vec![entity(1, 100, 1), entity(2, 200, 2)]),
                &OwnershipMap::from([
                    (
                        StableEntityId(1),
                        SaveOwnership::partition("region", "north"),
                    ),
                    (
                        StableEntityId(2),
                        SaveOwnership::partition("region", "north"),
                    ),
                ]),
                &small_partition,
            ),
            Err(OwnershipError::BudgetExceeded {
                scope: "partition region/north".into(),
                limit: 1,
                actual: 2,
            })
        );

        let mut small_global = OwnershipRegistry::new().with_budgets(16, 0, 0);
        small_global
            .register_partition("region", "north", 2)
            .unwrap();
        assert_eq!(
            decompose(&base, &base_ownership, &small_global),
            Err(OwnershipError::BudgetExceeded {
                scope: "global entities".into(),
                limit: 0,
                actual: 1,
            })
        );

        let mut small_total = OwnershipRegistry::new().with_budgets(1, 1, 0);
        small_total
            .register_partition("region", "north", 2)
            .unwrap();
        assert_eq!(
            decompose(&base, &base_ownership, &small_total),
            Err(OwnershipError::BudgetExceeded {
                scope: "total entities".into(),
                limit: 1,
                actual: 2,
            })
        );

        let mut reserved = base.clone();
        reserved.modules.push(ModuleSnapshot {
            id: format!("{OWNERSHIP_MODULE_PREFIX}deadbeefdeadbeef"),
            version: 1,
            payload: Vec::new(),
        });
        assert!(matches!(
            decompose(&reserved, &base_ownership, &registry),
            Err(OwnershipError::ReservedModuleId(_))
        ));

        // 临时表项但无实体：计入临时预算并允许丢弃。
        default_transient.remove(&StableEntityId(3));
        default_transient.insert(StableEntityId(77), SaveOwnership::Transient);
        let mut transient_registry = OwnershipRegistry::new().with_budgets(16, 4, 1);
        transient_registry
            .register_partition("region", "north", 2)
            .unwrap();
        let stored = decompose(&base, &default_transient, &transient_registry).unwrap();
        assert_eq!(stored.entities.len(), 1);
    }

    #[test]
    fn recompose_rejects_cross_segment_duplicates_and_corrupt_records() {
        let base = snapshot_with_entities(vec![entity(1, 100, 1), entity(2, 200, 2)]);
        let ownership = OwnershipMap::from([
            (StableEntityId(1), SaveOwnership::Global),
            (
                StableEntityId(2),
                SaveOwnership::partition("region", "north"),
            ),
        ]);
        let registry = registry_north_south();
        let stored = decompose(&base, &ownership, &registry).unwrap();

        let empty_registry = OwnershipRegistry::new();
        assert_eq!(
            recompose(&stored, &empty_registry),
            Err(OwnershipError::UnknownPartition {
                provider: "region".into(),
                key: "north".into(),
            })
        );

        // 顶层的 Global 实体与分区段重复。
        let duplicate_module = stored
            .modules
            .iter()
            .find(|module| module.id.starts_with(OWNERSHIP_MODULE_PREFIX))
            .unwrap()
            .clone();
        let mut cross_duplicate = stored.clone();
        cross_duplicate.entities.push(entity(2, 200, 2));
        cross_duplicate.entities.sort_by_key(|item| item.id.0);
        assert_eq!(
            recompose(&cross_duplicate, &registry),
            Err(OwnershipError::CrossSegmentDuplicate(StableEntityId(2)))
        );

        let mut bad_version = stored.clone();
        for module in &mut bad_version.modules {
            if module.id.starts_with(OWNERSHIP_MODULE_PREFIX) {
                module.version = 2;
            }
        }
        assert!(matches!(
            recompose(&bad_version, &registry),
            Err(OwnershipError::UnsupportedModuleVersion { version: 2, .. })
        ));

        let mut bad_magic = stored.clone();
        for module in &mut bad_magic.modules {
            if module.id.starts_with(OWNERSHIP_MODULE_PREFIX) {
                module.payload[0] ^= 0xFF;
            }
        }
        assert_eq!(
            recompose(&bad_magic, &registry),
            Err(OwnershipError::CorruptModule("partition payload magic"))
        );

        let mut bad_id = stored.clone();
        for module in &mut bad_id.modules {
            if module.id.starts_with(OWNERSHIP_MODULE_PREFIX) {
                module.id = format!("{OWNERSHIP_MODULE_PREFIX}0000000000000001");
            }
        }
        assert_eq!(
            recompose(&bad_id, &registry),
            Err(OwnershipError::ModuleIdMismatch)
        );

        let mut truncated = stored.clone();
        for module in &mut truncated.modules {
            if module.id.starts_with(OWNERSHIP_MODULE_PREFIX) {
                module.payload.truncate(module.payload.len() - 1);
            }
        }
        assert!(recompose(&truncated, &registry).is_err());

        // 手工构造：两个不同分区段都带实体 2 但顶层没有重复。
        let segment = PartitionSegment {
            entities: vec![entity(2, 200, 2)],
            rule_timers: Vec::new(),
            entered: Vec::new(),
        };
        let payload = encode_partition_payload("region", "north", &segment).unwrap();
        let mut duplicate_segments = GlobalSnapshot {
            tick: 7,
            fixed_hz: 60,
            next_entity_id: 5,
            definition: b"ownership-test-def".to_vec(),
            modules: vec![ModuleSnapshot {
                id: partition_module_id("region", "north"),
                version: 1,
                payload,
            }],
            entities: Vec::new(),
            rule_timers: Vec::new(),
            entered: Vec::new(),
        };
        assert!(recompose(&duplicate_segments, &registry).is_ok());
        // 同段重复实体由内层快照校验拒绝。
        let mut inner_dup_payload = duplicate_segments.modules[0].payload.clone();
        inner_dup_payload[0] ^= 0xFF;
        duplicate_segments.modules[0].payload = inner_dup_payload;
        assert!(recompose(&duplicate_segments, &registry).is_err());
        assert!(duplicate_module.payload.len() <= MAX_MODULE_PAYLOAD_BYTES);
    }

    #[test]
    fn move_entity_is_atomic_across_partitions_and_generations() {
        let mut logical = snapshot_with_entities(vec![
            entity(1, 100, 1),
            entity(2, 200, 2),
            entity(3, 300, 3),
        ]);
        logical.rule_timers = vec![RuleTimer {
            entity: StableEntityId(2),
            rule: "lab:move".into(),
            remaining_ticks: 2,
        }];
        logical.entered = vec![RuleEntered {
            entity: StableEntityId(2),
            rule: "lab:enter_move".into(),
        }];
        let ownership = OwnershipMap::from([
            (StableEntityId(1), SaveOwnership::Global),
            (
                StableEntityId(2),
                SaveOwnership::partition("region", "north"),
            ),
            (
                StableEntityId(3),
                SaveOwnership::partition("region", "south"),
            ),
        ]);
        let mut registry = OwnershipRegistry::new().with_budgets(4, 2, 0);
        registry.register_partition("region", "north", 2).unwrap();
        registry.register_partition("region", "south", 1).unwrap();
        let stored = decompose(&logical, &ownership, &registry).unwrap();
        let mut owned = recompose(&stored, &registry).unwrap();

        // south 预算已满：失败必须保持所有状态不变。
        let before = owned.clone();
        assert_eq!(
            owned.move_entity(
                StableEntityId(2),
                SaveOwnership::partition("region", "south"),
                &registry,
            ),
            Err(OwnershipError::BudgetExceeded {
                scope: "partition region/south".into(),
                limit: 1,
                actual: 2,
            })
        );
        assert_eq!(owned, before);

        // 未知分区失败同样不得改动。
        assert_eq!(
            owned.move_entity(
                StableEntityId(2),
                SaveOwnership::partition("region", "west"),
                &registry,
            ),
            Err(OwnershipError::UnknownPartition {
                provider: "region".into(),
                key: "west".into(),
            })
        );
        assert_eq!(owned, before);

        // 先把 3 从 south 移到 north，腾出 south。
        owned
            .move_entity(
                StableEntityId(3),
                SaveOwnership::partition("region", "north"),
                &registry,
            )
            .unwrap();
        assert_eq!(
            owned.ownership.get(&StableEntityId(3)),
            Some(&SaveOwnership::partition("region", "north"))
        );

        // 再把 2 从 north 移到 south；实体、计时与 entered 一起原子迁移。
        owned
            .move_entity(
                StableEntityId(2),
                SaveOwnership::partition("region", "south"),
                &registry,
            )
            .unwrap();
        assert_eq!(
            owned.ownership.get(&StableEntityId(2)),
            Some(&SaveOwnership::partition("region", "south"))
        );
        let moved_stored = owned.stored(&registry).unwrap();
        let north_module = moved_stored
            .modules
            .iter()
            .find(|module| module.id == partition_module_id("region", "north"))
            .unwrap();
        let south_module = moved_stored
            .modules
            .iter()
            .find(|module| module.id == partition_module_id("region", "south"))
            .unwrap();
        let (_, _, north_inner) = decode_partition_payload(&north_module.payload).unwrap();
        let (_, _, south_inner) = decode_partition_payload(&south_module.payload).unwrap();
        assert!(north_inner
            .entities
            .iter()
            .all(|item| item.id != StableEntityId(2)));
        assert!(north_inner
            .rule_timers
            .iter()
            .all(|item| item.entity != StableEntityId(2)));
        assert!(north_inner
            .entered
            .iter()
            .all(|item| item.entity != StableEntityId(2)));
        assert!(south_inner
            .entities
            .iter()
            .any(|item| item.id == StableEntityId(2)));
        assert_eq!(south_inner.rule_timers.len(), 1);
        assert_eq!(south_inner.entered.len(), 1);
        let recomposed = recompose(&moved_stored, &registry).unwrap();
        assert_eq!(
            recomposed.snapshot.entities.len(),
            3,
            "移动后实体只出现一次"
        );

        // 同一代槽位写入后再移动，新代次只有新归属，上一代仍是旧归属。
        let root = temp_root("move");
        let store = SnapshotSlotStore::open(&root).unwrap();
        let first = owned.stored(&registry).unwrap();
        let info = store.write(0, &first).unwrap();
        assert_eq!(info.generation, 1);
        owned
            .move_entity(
                StableEntityId(2),
                SaveOwnership::partition("region", "north"),
                &registry,
            )
            .unwrap();
        let info = owned.write_slot(&store, 1, &registry).unwrap();
        assert_eq!(info.generation, 2);
        assert_eq!(info.previous_generation, Some(1));
        let loaded = OwnedSnapshot::read_slot(&store, &registry)
            .unwrap()
            .unwrap();
        assert_eq!(loaded.generation, 2);
        assert_eq!(
            loaded.owned.ownership.get(&StableEntityId(2)),
            Some(&SaveOwnership::partition("region", "north"))
        );
        let previous = store.read_previous().unwrap().unwrap();
        let previous_owned = recompose(&previous.snapshot, &registry).unwrap();
        assert_eq!(
            previous_owned.ownership.get(&StableEntityId(2)),
            Some(&SaveOwnership::partition("region", "south"))
        );
        drop(store);
        fs::remove_dir_all(&root).unwrap();

        // 移回 Global 后分区内不再保存该实体。
        owned
            .move_entity(StableEntityId(2), SaveOwnership::Global, &registry)
            .unwrap();
        let global_stored = owned.stored(&registry).unwrap();
        assert!(global_stored
            .entities
            .iter()
            .any(|item| item.id == StableEntityId(2)));
        let recomposed = recompose(&global_stored, &registry).unwrap();
        assert_eq!(
            recomposed.ownership.get(&StableEntityId(2)),
            Some(&SaveOwnership::Global)
        );
    }

    fn large_raw_entity(id: u64) -> EntitySnapshot {
        EntitySnapshot {
            id: StableEntityId(id),
            components: vec![ComponentSnapshot {
                type_id: StableTypeId::new(500),
                version: 1,
                fields: (1..=15)
                    .map(|field_id| FieldSnapshot {
                        field_id: FieldId::new(field_id),
                        value: FieldValue::Raw {
                            tag: 9,
                            payload: vec![field_id as u8; 16 * 1024],
                        },
                    })
                    .collect(),
            }],
        }
    }

    #[test]
    fn move_entity_rejects_candidate_exceeding_module_or_payload_budgets() {
        // 模块数量：已有 63 个其他模块，north 占第 64 个；把其中一个实体移到
        // south 会新增第 65 个模块，必须在提交前被拒绝。
        let mut modules: Vec<ModuleSnapshot> = (0..MAX_MODULES - 1)
            .map(|index| ModuleSnapshot {
                id: format!("lab:m{index}"),
                version: 1,
                payload: Vec::new(),
            })
            .collect();
        modules.sort_by(|a, b| a.id.cmp(&b.id));
        let mut count_snapshot = snapshot_with_entities(vec![entity(1, 100, 1), entity(2, 200, 2)]);
        count_snapshot.modules = modules;
        let mut registry = OwnershipRegistry::new().with_budgets(4, 1, 0);
        registry.register_partition("region", "north", 2).unwrap();
        registry.register_partition("region", "south", 1).unwrap();
        let ownership = OwnershipMap::from([
            (
                StableEntityId(1),
                SaveOwnership::partition("region", "north"),
            ),
            (
                StableEntityId(2),
                SaveOwnership::partition("region", "north"),
            ),
        ]);
        let stored = decompose(&count_snapshot, &ownership, &registry).unwrap();
        assert_eq!(stored.modules.len(), MAX_MODULES);
        let mut owned = recompose(&stored, &registry).unwrap();
        let before = owned.clone();
        assert_eq!(
            owned.move_entity(
                StableEntityId(1),
                SaveOwnership::partition("region", "south"),
                &registry,
            ),
            Err(OwnershipError::Snapshot(SnapshotError::OverBudget(
                "modules"
            )))
        );
        assert_eq!(owned, before);

        // 负载字节：两个分区接近单模块上限，再新增第三分区会突破模块总负载预算。
        let mut payload_snapshot = snapshot_with_entities(vec![
            large_raw_entity(1),
            large_raw_entity(2),
            large_raw_entity(3),
        ]);
        payload_snapshot.modules = Vec::new();
        let mut payload_registry = OwnershipRegistry::new().with_budgets(4, 1, 0);
        payload_registry.register_partition("blob", "a", 1).unwrap();
        payload_registry.register_partition("blob", "b", 1).unwrap();
        payload_registry.register_partition("blob", "c", 1).unwrap();
        let payload_ownership = OwnershipMap::from([
            (StableEntityId(1), SaveOwnership::Global),
            (StableEntityId(2), SaveOwnership::partition("blob", "a")),
            (StableEntityId(3), SaveOwnership::partition("blob", "b")),
        ]);
        let stored = decompose(&payload_snapshot, &payload_ownership, &payload_registry).unwrap();
        assert!(stored
            .modules
            .iter()
            .all(|module| module.payload.len() <= MAX_MODULE_PAYLOAD_BYTES));
        let mut owned = recompose(&stored, &payload_registry).unwrap();
        let before = owned.clone();
        assert_eq!(
            owned.move_entity(
                StableEntityId(1),
                SaveOwnership::partition("blob", "c"),
                &payload_registry,
            ),
            Err(OwnershipError::Snapshot(SnapshotError::OverBudget(
                "module payload total"
            )))
        );
        assert_eq!(owned, before);
    }

    const ENGINE_MANIFEST: &str = include_str!("../../tests/fixtures/incubator/engine/mod.json");
    const ENGINE_IDENTITY: &str =
        include_str!("../../tests/fixtures/incubator/engine/data/identity.jsonc");
    const LAB_MANIFEST: &str = include_str!("../../tests/fixtures/incubator/lab/mod.json");
    const LAB_COMPONENTS: &str =
        include_str!("../../tests/fixtures/incubator/lab/data/components.jsonc");
    const LAB_PROTOTYPES: &str =
        include_str!("../../tests/fixtures/incubator/lab/data/prototypes.jsonc");
    const LAB_RULES: &str = include_str!("../../tests/fixtures/incubator/lab/rules/heat.jsonc");
    const LAB_VIEWS: &str = include_str!("../../tests/fixtures/incubator/lab/views/thermal.jsonc");

    fn incubator_simulation() -> crate::definition::CompiledSimulation {
        preflight_api4(&[
            ManifestInput::trusted_engine("engine/mod.json", ENGINE_MANIFEST),
            ManifestInput::new("lab/mod.json", LAB_MANIFEST),
        ])
        .unwrap()
        .compile_simulation(
            &[
                DeclarationFile::new("engine", "data/identity.jsonc", ENGINE_IDENTITY),
                DeclarationFile::new("lab", "data/components.jsonc", LAB_COMPONENTS),
                DeclarationFile::new("lab", "data/prototypes.jsonc", LAB_PROTOTYPES),
            ],
            &[DeclarationFile::new("lab", "rules/heat.jsonc", LAB_RULES)],
            &[DeclarationFile::new(
                "lab",
                "views/thermal.jsonc",
                LAB_VIEWS,
            )],
            &HostAuthorization::with_stable_entity_id(),
            &RuleCapabilities::with_core_ops(),
        )
        .unwrap()
    }

    fn thermal_host(
        simulation: &crate::definition::CompiledSimulation,
    ) -> (App, DynamicWorld, StableEntityId) {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        let dynamic = install(&mut app, simulation.clone(), Budget::default()).unwrap();
        app.finish();
        app.cleanup();
        let (_, stable) = dynamic
            .spawn_from_prototype(app.world_mut(), "lab:incubator")
            .unwrap();
        (app, dynamic, stable)
    }

    fn thermal_value(
        snapshot: &GlobalSnapshot,
        entity: StableEntityId,
        component: StableTypeId,
        field: FieldId,
    ) -> Option<i32> {
        snapshot
            .entities
            .iter()
            .find(|item| item.id == entity)
            .and_then(|item| {
                item.components
                    .iter()
                    .find(|part| part.type_id == component)
            })
            .and_then(|part| part.fields.iter().find(|item| item.field_id == field))
            .and_then(|item| match item.value {
                FieldValue::I32(value) => Some(value),
                _ => None,
            })
    }

    #[test]
    fn real_thermal_partition_roundtrip_through_disk_and_restore_candidate() {
        const THERMAL: StableTypeId = StableTypeId::new(7001);
        let simulation = incubator_simulation();
        let (mut source, source_dynamic, stable) = thermal_host(&simulation);
        // 第 1 步建立计时，5 步后首次到期。
        for _ in 0..6 {
            source.world_mut().run_schedule(FixedUpdate);
        }
        let mut logical = capture(source.world()).unwrap();
        assert_eq!(logical.tick, 6);
        assert_eq!(
            source_dynamic.read_field(
                source.world(),
                source
                    .world()
                    .iter_entities()
                    .find_map(|entity| {
                        (entity.get::<StableEntityId>() == Some(&stable)).then_some(entity.id())
                    })
                    .unwrap(),
                THERMAL,
                FieldId::new(1),
            ),
            Ok(DynamicValue::I32(20_250))
        );
        assert_eq!(
            thermal_value(&logical, stable, THERMAL, FieldId::new(1)),
            Some(20_250)
        );
        assert!(!logical.rule_timers.is_empty());

        let other_module = ModuleSnapshot {
            id: "lab:weather".into(),
            version: 3,
            payload: vec![0xAA, 0xBB, 0xCC],
        };
        logical.modules.push(other_module.clone());

        let mut registry = OwnershipRegistry::new().with_budgets(8, 4, 0);
        registry.register_partition("world", "north", 4).unwrap();
        let ownership = OwnershipMap::from([(stable, SaveOwnership::partition("world", "north"))]);
        let stored = decompose(&logical, &ownership, &registry).unwrap();
        assert!(stored.entities.is_empty(), "温控实体应只保存在分区段");
        assert!(stored
            .modules
            .iter()
            .any(|module| module.id.starts_with(OWNERSHIP_MODULE_PREFIX)));
        assert!(stored.modules.contains(&other_module));

        let root = temp_root("thermal");
        {
            let store = SnapshotSlotStore::open(&root).unwrap();
            store.write(0, &stored).unwrap();
        }
        let store = SnapshotSlotStore::open(&root).unwrap();
        let loaded = store.read_current().unwrap().unwrap();
        assert_eq!(loaded.generation, 1);
        let mut owned = recompose(&loaded.snapshot, &registry).unwrap();
        assert_eq!(
            owned.ownership.get(&stable),
            Some(&SaveOwnership::partition("world", "north"))
        );
        assert_eq!(
            owned.snapshot.modules,
            vec![other_module.clone()],
            "非归属模块保留在重组快照中，等待宿主消费"
        );
        assert_eq!(
            thermal_value(&owned.snapshot, stable, THERMAL, FieldId::new(1)),
            Some(20_250)
        );
        assert_eq!(
            OwnedSnapshot::read_slot(&store, &registry)
                .unwrap()
                .unwrap()
                .owned,
            owned
        );
        drop(store);

        // 未认领模块必须仍被 restore_candidate 拒绝。
        let mut rejected_candidate = App::new();
        rejected_candidate.add_plugins(MinimalPlugins);
        install(
            &mut rejected_candidate,
            simulation.clone(),
            Budget::default(),
        )
        .unwrap();
        rejected_candidate.finish();
        rejected_candidate.cleanup();
        assert!(restore_candidate(&owned.snapshot, rejected_candidate).is_err());

        // 宿主显式消费并校验非归属模块后才交还 restore_candidate。
        let claimed = std::mem::take(&mut owned.snapshot.modules);
        assert_eq!(claimed, vec![other_module]);
        assert!(owned.snapshot.modules.is_empty());

        let mut candidate = App::new();
        candidate.add_plugins(MinimalPlugins);
        install(&mut candidate, simulation.clone(), Budget::default()).unwrap();
        candidate.finish();
        candidate.cleanup();
        let (mut restored, restored_dynamic) =
            restore_candidate(&owned.snapshot, candidate).unwrap();
        let restored_entity = restored
            .world()
            .iter_entities()
            .find_map(|entity| {
                (entity.get::<StableEntityId>() == Some(&stable)).then_some(entity.id())
            })
            .expect("恢复候选 World 必须按稳定 ID 找回 ECS 实体");
        assert_eq!(
            restored_dynamic.read_field(
                restored.world(),
                restored_entity,
                THERMAL,
                FieldId::new(1),
            ),
            Ok(DynamicValue::I32(20_250))
        );

        for _ in 0..5 {
            source.world_mut().run_schedule(FixedUpdate);
            restored.world_mut().run_schedule(FixedUpdate);
            assert_eq!(
                capture(source.world()).unwrap(),
                capture(restored.world()).unwrap(),
                "恢复后计时与温控推进必须与未中断的源世界一致"
            );
        }
        let final_snapshot = capture(restored.world()).unwrap();
        assert_eq!(final_snapshot.tick, 11);
        assert_eq!(
            thermal_value(&final_snapshot, stable, THERMAL, FieldId::new(1)),
            Some(20_500)
        );
        fs::remove_dir_all(&root).unwrap();
    }
}
