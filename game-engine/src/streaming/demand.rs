//! 与坐标 / 体素无关的分区需求聚合与代次机制。
//!
//! 提供者用 [`ProviderId`] 声明自己的分区空间，分区键 `K` 由提供者定义
//! （体素适配器使用 `BodyKey + ChunkKey`，无空间模拟可以使用批次号或工厂 ID）。
//! 通用请求 [`DemandRequest`] 携带提供者、分区键、需求级别、持有者、优先级和
//! 请求代次。
//!
//! 所有遍历使用 `BTreeMap` / `BTreeSet`，结果与调用 / 插入顺序无关：
//! - 每个槽位按持有者保存请求级别，目标级别由所有有效请求的最大值聚合；
//! - `by_holder` 让来源消失时按持有者整体清理，避免“先清空再逐条加”的假卸载；
//! - `dirty` 只记录本轮请求集合变化的槽位；
//! - 最高需求级别发生变化时递增槽位代次，迟到结果可用 [`PartitionDemand::accept_result`]
//!   校验并拒绝。

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// 提供者 ID（分区空间所有者）。字符串有序，便于诊断与跨模块比较。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProviderId(String);

impl ProviderId {
    /// 构造提供者 ID。
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// 读取提供者 ID 字符串。
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for ProviderId {
    fn from(id: &str) -> Self {
        Self::new(id)
    }
}

impl From<String> for ProviderId {
    fn from(id: String) -> Self {
        Self(id)
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// 请求 / 分区代次。`0` 表示尚未发号（[`RequestGeneration::NONE`]）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RequestGeneration(u64);

impl RequestGeneration {
    /// 尚未发号的代次。
    pub const NONE: Self = Self(0);

    /// 底层数值。
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }

    /// 是否为未发号代次。
    #[must_use]
    pub const fn is_none(self) -> bool {
        self.0 == 0
    }
}

/// 通用分区请求视图：携带提供者、分区键、需求级别、持有者、优先级和请求代次。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DemandRequest<K, L, H> {
    /// 提供者 ID。
    pub provider: ProviderId,
    /// 提供者定义的分区键。
    pub key: K,
    /// 需求级别。
    pub level: L,
    /// 持有者（请求来源）。
    pub holder: H,
    /// 优先级；聚合目标级别只看需求级别，优先级留给任务调度排序。
    pub priority: i32,
    /// 该持有者请求的代次。
    pub generation: RequestGeneration,
}

/// 一个分区的聚合槽。
///
/// 字段私有：外部只能经 [`PartitionDemand`] 或只读访问器查看；写入由表统一维护，
/// 保证请求、持有者反查、脏集与代次不会出现多份权威。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DemandSlot<L, H> {
    /// 持有者 → 需求级别（键序确定）。
    requests: BTreeMap<H, L>,
    /// 持有者 → 优先级。与 `requests` 同步增删。
    priorities: BTreeMap<H, i32>,
    /// 聚合后的目标级别；`L::default()` 表示无需求。
    target: L,
    /// 提供者汇报的实际到达级别；`L::default()` 表示未到达。
    reached: L,
    /// 防抖计时锚点。
    last_requested_tick: u64,
    /// 分区级代次；聚合需求级别变化时递增，所有持有者共享。
    generation: RequestGeneration,
}

impl<L: Default, H> Default for DemandSlot<L, H> {
    fn default() -> Self {
        Self {
            requests: BTreeMap::new(),
            priorities: BTreeMap::new(),
            target: L::default(),
            reached: L::default(),
            last_requested_tick: 0,
            generation: RequestGeneration::NONE,
        }
    }
}

impl<L, H> DemandSlot<L, H>
where
    L: Copy + Ord + Default,
    H: Ord,
{
    /// 当前全部持有者的请求级别（键序确定）。
    #[must_use]
    pub fn requests(&self) -> &BTreeMap<H, L> {
        &self.requests
    }

    /// 汇总原始请求后的最高需求级别；没有请求时为 `L::default()`。
    #[must_use]
    pub fn desired(&self) -> L {
        self.requests.values().copied().max().unwrap_or_default()
    }

    /// 某个持有者的优先级；未持有请求时为 0。
    #[must_use]
    pub fn priority_of(&self, holder: &H) -> i32 {
        self.priorities.get(holder).copied().unwrap_or(0)
    }

    /// 某个持有者当前请求的代次。
    #[must_use]
    pub fn holder_generation(&self, holder: &H) -> Option<RequestGeneration> {
        self.requests
            .contains_key(holder)
            .then_some(self.generation)
    }

    /// 当前聚合目标级别；无目标时为 `L::default()`。
    #[must_use]
    pub fn target(&self) -> L {
        self.target
    }

    /// 提供者汇报的实际到达级别；未到达时为 `L::default()`。
    #[must_use]
    pub fn reached(&self) -> L {
        self.reached
    }

    /// 防抖计时锚点。
    #[must_use]
    pub fn last_requested_tick(&self) -> u64 {
        self.last_requested_tick
    }

    /// 分区级代次。
    #[must_use]
    pub fn generation(&self) -> RequestGeneration {
        self.generation
    }

    /// 写入目标级别，并把防抖计时锚点重置为给定 tick。
    pub fn set_target(&mut self, target: L, tick: u64) {
        self.target = target;
        self.last_requested_tick = tick;
    }

    /// 刷新防抖计时锚点。
    pub fn set_last_requested_tick(&mut self, tick: u64) {
        self.last_requested_tick = tick;
    }
}

/// 泛型分区需求表：请求聚合、持有引用、脏集与代次的唯一权威。
///
/// 一个表实例对应一个 [`ProviderId`]；提供者按自己的语义定义分区键 `K`。
#[derive(Debug, Clone)]
pub struct PartitionDemand<K, L, H> {
    provider: ProviderId,
    slots: BTreeMap<K, DemandSlot<L, H>>,
    /// 持有者 → 它请求的分区键（升序）。来源消失时整体清理。
    by_holder: BTreeMap<H, Vec<K>>,
    /// 自上次 `take_dirty` 以来请求集合被改动的槽位（键序即发射顺序）。
    dirty: BTreeSet<K>,
    /// 本表 tick 计数。
    tick: u64,
    /// 全表单调代次发号器。
    next_generation: u64,
}

impl<K, L, H> PartitionDemand<K, L, H>
where
    K: Ord + Clone,
    L: Copy + Ord + Default,
    H: Ord + Clone,
{
    /// 为某个提供者创建空表。
    pub fn new(provider: impl Into<ProviderId>) -> Self {
        Self {
            provider: provider.into(),
            slots: BTreeMap::new(),
            by_holder: BTreeMap::new(),
            dirty: BTreeSet::new(),
            tick: 0,
            next_generation: 0,
        }
    }

    /// 提供者 ID。
    #[must_use]
    pub fn provider(&self) -> &ProviderId {
        &self.provider
    }

    /// 本表 tick 计数。
    #[must_use]
    pub fn tick(&self) -> u64 {
        self.tick
    }

    /// 推进 tick，返回新 tick。固定步调用方每步调用一次；不依赖墙钟。
    pub fn begin_tick(&mut self) -> u64 {
        self.tick = self.tick.saturating_add(1);
        self.tick
    }

    /// 某个分区的槽位（只读）。
    #[must_use]
    pub fn slot(&self, key: &K) -> Option<&DemandSlot<L, H>> {
        self.slots.get(key)
    }

    /// 全部槽位，按键升序。
    pub fn iter(&self) -> impl Iterator<Item = (&K, &DemandSlot<L, H>)> + '_ {
        self.slots.iter()
    }

    /// 槽位数量。
    #[must_use]
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    /// 是否没有任何槽位。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// 某个持有者当前请求的全部分区（升序，空则空切片）。
    #[must_use]
    pub fn requests_of(&self, holder: &H) -> &[K] {
        self.by_holder.get(holder).map(Vec::as_slice).unwrap_or(&[])
    }

    /// 某分区的目标级别；无槽位时为 `L::default()`。
    #[must_use]
    pub fn target(&self, key: &K) -> L {
        self.slot(key).map_or_else(L::default, DemandSlot::target)
    }

    /// 某分区的到达级别；无槽位时为 `L::default()`。
    #[must_use]
    pub fn reached(&self, key: &K) -> L {
        self.slot(key).map_or_else(L::default, DemandSlot::reached)
    }

    /// 某分区是否仍被任何持有者请求。
    #[must_use]
    pub fn is_requested(&self, key: &K) -> bool {
        self.slot(key).is_some_and(|slot| !slot.requests.is_empty())
    }

    /// 某分区当前请求代次；无槽位时为 [`RequestGeneration::NONE`]。
    #[must_use]
    pub fn generation(&self, key: &K) -> RequestGeneration {
        self.slot(key)
            .map_or(RequestGeneration::NONE, DemandSlot::generation)
    }

    /// 某持有者对该分区当前请求的代次。
    #[must_use]
    pub fn request_generation(&self, key: &K, holder: &H) -> Option<RequestGeneration> {
        self.slot(key)
            .and_then(|slot| slot.holder_generation(holder))
    }

    /// 当前代次是否仍然有效（槽位存在、已发号且代次等于给定值）。
    ///
    /// [`RequestGeneration::NONE`] 永远无效，不能匹配由旧报告创建的空槽。
    #[must_use]
    pub fn is_current(&self, key: &K, generation: RequestGeneration) -> bool {
        !generation.is_none()
            && self
                .slot(key)
                .is_some_and(|slot| slot.generation() == generation)
    }

    /// 读取某个持有者持有的完整请求（携带提供者、优先级与当前代次）。
    #[must_use]
    pub fn request(&self, key: &K, holder: &H) -> Option<DemandRequest<K, L, H>> {
        let slot = self.slots.get(key)?;
        let level = *slot.requests.get(holder)?;
        Some(DemandRequest {
            provider: self.provider.clone(),
            key: key.clone(),
            level,
            holder: holder.clone(),
            priority: slot.priority_of(holder),
            generation: slot.generation,
        })
    }

    /// 整体替换一个持有者的请求集合（空集合 = 清空该持有者），优先级默认 0。
    ///
    /// 语义与驻留文档一致：消失的来源整体消失，不产生“先清空再逐条加”的
    /// 虚假卸载倒计时；同一持有者对同一分区的请求级别未变化时保留原代次。
    pub fn apply_snapshot(&mut self, holder: H, snapshot: BTreeMap<K, L>, tick: u64) {
        self.apply_snapshot_with_priority(holder, snapshot, 0, tick);
    }

    /// 带优先级的整体替换；优先级随该持有者的全部请求携带。
    pub fn apply_snapshot_with_priority(
        &mut self,
        holder: H,
        snapshot: BTreeMap<K, L>,
        priority: i32,
        tick: u64,
    ) {
        let old_keys = self.by_holder.remove(&holder).unwrap_or_default();
        let mut affected = BTreeSet::new();
        affected.extend(old_keys);
        for (key, &level) in &snapshot {
            if level != L::default() {
                affected.insert(key.clone());
            }
        }
        let mut kept = Vec::with_capacity(affected.len());

        for key in affected {
            let requested = snapshot
                .get(&key)
                .copied()
                .filter(|&level| level != L::default());
            let slot = self.slots.entry(key.clone()).or_default();
            let old_desired = slot.desired();
            if let Some(level) = requested {
                slot.requests.insert(holder.clone(), level);
                slot.priorities.insert(holder.clone(), priority);
                kept.push(key.clone());
            } else {
                slot.requests.remove(&holder);
                slot.priorities.remove(&holder);
            }
            let new_desired = slot.desired();
            if new_desired != old_desired {
                // 只有聚合目标变化才是有效变化。同目标的其它持有者增删/改级
                // 保留原代次，避免让已在途结果因无关持有者抖动而失效。
                slot.generation = allocate_generation(&mut self.next_generation);
            }
            if requested.is_some() || slot.requests.is_empty() {
                slot.last_requested_tick = tick;
            }
            self.dirty.insert(key);
        }

        if !kept.is_empty() {
            self.by_holder.insert(holder, kept);
        }
    }

    /// 清空一个持有者的全部请求。
    pub fn clear_source(&mut self, holder: &H) {
        let tick = self.tick;
        let old = self.by_holder.remove(holder).unwrap_or_default();

        for key in old {
            let Some(slot) = self.slots.get_mut(&key) else {
                continue;
            };
            let old_desired = slot.desired();
            let removed = slot.requests.remove(holder).is_some();
            slot.priorities.remove(holder);
            if removed && slot.desired() != old_desired {
                slot.generation = allocate_generation(&mut self.next_generation);
            }
            if slot.requests.is_empty() {
                slot.last_requested_tick = tick;
            }
            self.dirty.insert(key);
        }
    }

    /// 按代次接纳提供者结果；旧代次或 [`RequestGeneration::NONE`] 返回 `false`
    /// 且不写 `reached`。
    pub fn accept_result(&mut self, key: &K, generation: RequestGeneration, level: L) -> bool {
        if generation.is_none() {
            return false;
        }
        let Some(slot) = self.slots.get_mut(key) else {
            return false;
        };
        if slot.generation != generation {
            return false;
        }
        slot.reached = level;
        true
    }

    /// 安全写入某槽位的目标级别（槽位不存在时返回 `false`）。
    ///
    /// 只改 `target` 与计时锚点，不触碰持有引用与 `by_holder`。
    pub fn set_target(&mut self, key: &K, target: L, tick: u64) -> bool {
        let Some(slot) = self.slots.get_mut(key) else {
            return false;
        };
        slot.set_target(target, tick);
        true
    }

    /// 安全刷新某槽位的防抖计时锚点（槽位不存在时返回 `false`）。
    pub fn set_last_requested_tick(&mut self, key: &K, tick: u64) -> bool {
        let Some(slot) = self.slots.get_mut(key) else {
            return false;
        };
        slot.set_last_requested_tick(tick);
        true
    }

    /// 取出本轮脏槽位（键序）并清空脏集。外部提供者据此消费差量。
    pub fn take_dirty(&mut self) -> BTreeSet<K> {
        std::mem::take(&mut self.dirty)
    }

    /// 重新标脏：等待防抖、内存压力解除或任务重试时写回下一轮。
    pub fn mark_dirty(&mut self, key: &K) {
        self.dirty.insert(key.clone());
    }

    /// 清理一个已无请求、无目标且无到达状态的空槽。
    ///
    /// 仅当槽位没有任何持有请求时才会移除，因此不会破坏 `by_holder` 一致性；
    /// 其它状态（防抖中、已到达）返回 `false` 并保留槽位。
    pub fn prune_inactive(&mut self, key: &K) -> bool {
        let inactive = self.slots.get(key).is_some_and(|slot| {
            slot.requests.is_empty() && slot.target == L::default() && slot.reached == L::default()
        });
        inactive && self.slots.remove(key).is_some()
    }
}

fn allocate_generation(next: &mut u64) -> RequestGeneration {
    *next = next
        .checked_add(1)
        .expect("partition demand generation overflow");
    RequestGeneration(*next)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
    enum Level {
        #[default]
        None,
        Low,
        High,
    }

    fn table() -> PartitionDemand<u32, Level, &'static str> {
        PartitionDemand::new("sim:batches")
    }

    fn snapshot(entries: &[(u32, Level)]) -> BTreeMap<u32, Level> {
        entries.iter().copied().collect()
    }

    #[test]
    fn snapshot_aggregates_holders_and_orders_keys() {
        let mut table = table();
        table.apply_snapshot("b", snapshot(&[(3, Level::High)]), 1);
        table.apply_snapshot("a", snapshot(&[(2, Level::Low), (1, Level::High)]), 1);

        assert_eq!(table.provider().as_str(), "sim:batches");
        assert_eq!(table.requests_of(&"a"), &[1, 2]);
        assert_eq!(table.requests_of(&"b"), &[3]);
        assert_eq!(
            table.iter().map(|(&key, _)| key).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(table.slot(&1).unwrap().desired(), Level::High);
        assert_eq!(table.slot(&2).unwrap().desired(), Level::Low);
        assert_eq!(table.slot(&3).unwrap().desired(), Level::High);
        assert_eq!(table.target(&1), Level::None, "目标由提供者防抖后设置");
        assert_eq!(table.target(&9), Level::None);

        // 两个持有者请求同一分区：聚合最高级别，移除一个不影响另一个。
        table.apply_snapshot("a", snapshot(&[(3, Level::Low)]), 2);
        assert_eq!(table.slot(&3).unwrap().desired(), Level::High);
        assert_eq!(
            table
                .slot(&3)
                .unwrap()
                .requests()
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        table.apply_snapshot("b", snapshot(&[]), 3);
        assert_eq!(table.slot(&3).unwrap().desired(), Level::Low);
        assert_eq!(table.requests_of(&"b"), &[] as &[u32]);
        assert_eq!(table.take_dirty(), BTreeSet::from([1, 2, 3]));
        assert!(table.take_dirty().is_empty());
    }

    #[test]
    fn request_view_carries_provider_priority_and_generation() {
        let mut table = table();
        table.apply_snapshot_with_priority("a", snapshot(&[(7, Level::High)]), 9, 1);

        let request = table.request(&7, &"a").expect("held request");
        assert_eq!(request.provider.as_str(), "sim:batches");
        assert_eq!(request.key, 7);
        assert_eq!(request.level, Level::High);
        assert_eq!(request.holder, "a");
        assert_eq!(request.priority, 9);
        assert!(!request.generation.is_none());
        assert_eq!(table.slot(&7).unwrap().priority_of(&"a"), 9);
        assert_eq!(table.request(&7, &"b"), None);
    }

    #[test]
    fn clear_source_releases_hold_and_tracks_tick() {
        let mut table = table();
        assert_eq!(table.begin_tick(), 1);
        table.apply_snapshot("a", snapshot(&[(1, Level::Low), (2, Level::High)]), 1);
        assert_eq!(table.begin_tick(), 2);
        table.clear_source(&"a");

        assert_eq!(table.requests_of(&"a"), &[] as &[u32]);
        assert!(!table.is_requested(&1));
        assert_eq!(table.target(&1), Level::None);
        assert_eq!(table.slot(&1).unwrap().last_requested_tick(), 2);
        assert!(table.take_dirty().contains(&1));
    }

    #[test]
    fn generation_is_stable_for_identical_snapshot_and_bumps_on_change() {
        let mut table = table();
        table.apply_snapshot("a", snapshot(&[(1, Level::Low)]), 1);
        let generation = table.generation(&1);
        let holder_generation = table.request_generation(&1, &"a").unwrap();
        assert!(!generation.is_none());
        assert_eq!(generation, holder_generation);

        // 同一快照重复提交：请求级别与优先级都没变，代次不抖动。
        table.apply_snapshot("a", snapshot(&[(1, Level::Low)]), 2);
        assert_eq!(table.generation(&1), generation);
        assert_eq!(table.request_generation(&1, &"a"), Some(holder_generation));

        // 有效请求变化：槽位与该持有者请求都换新代次。
        table.apply_snapshot("a", snapshot(&[(1, Level::High)]), 3);
        let next = table.generation(&1);
        assert!(next > generation);
        assert_ne!(table.request_generation(&1, &"a"), Some(holder_generation));
        assert!(!table.is_current(&1, generation));
        assert!(table.is_current(&1, next));
    }

    #[test]
    fn stale_result_is_rejected_and_current_result_is_accepted() {
        let mut table = table();
        table.apply_snapshot("a", snapshot(&[(1, Level::High)]), 1);
        let old = table.generation(&1);

        table.apply_snapshot("a", snapshot(&[(1, Level::Low)]), 2);
        let current = table.generation(&1);
        assert!(current > old);

        assert!(!table.accept_result(&1, old, Level::High));
        assert_eq!(table.reached(&1), Level::None);
        assert!(table.accept_result(&1, current, Level::Low));
        assert_eq!(table.reached(&1), Level::Low);
        assert!(!table.accept_result(&999, current, Level::Low));
    }

    #[test]
    fn default_level_is_treated_as_no_request() {
        let mut table = table();
        table.apply_snapshot("a", snapshot(&[(1, Level::None)]), 1);
        assert!(table.is_empty());
        assert_eq!(table.requests_of(&"a"), &[] as &[u32]);
        assert!(table.take_dirty().is_empty());
    }

    #[test]
    fn external_provider_uses_safe_tick_dirty_retry_target_and_prune() {
        let mut table = table();
        assert_eq!(table.begin_tick(), 1);
        assert_eq!(table.tick(), 1);
        table.apply_snapshot("a", snapshot(&[(1, Level::Low)]), 1);

        // 差量消费：按序取出并清空脏集；重试可重新标脏。
        assert_eq!(table.take_dirty(), BTreeSet::from([1]));
        assert!(table.take_dirty().is_empty());
        table.mark_dirty(&1);
        assert_eq!(table.take_dirty(), BTreeSet::from([1]));

        // 安全写入目标与计时，不触碰持有引用。
        assert!(table.set_target(&1, Level::High, 2));
        assert_eq!(table.target(&1), Level::High);
        assert_eq!(table.requests_of(&"a"), &[1]);
        assert!(!table.set_target(&999, Level::High, 2));
        assert!(table.set_last_requested_tick(&1, 3));
        assert_eq!(table.slot(&1).unwrap().last_requested_tick(), 3);
        assert!(!table.set_last_requested_tick(&999, 3));

        // 仍持有请求或有目标/到达状态时不能被清理。
        assert!(!table.prune_inactive(&1));
        table.apply_snapshot("a", snapshot(&[]), 4);
        assert!(!table.is_requested(&1));
        assert!(!table.prune_inactive(&1));
        assert!(table.set_target(&1, Level::None, 4));
        assert!(table.prune_inactive(&1));
        assert!(!table.prune_inactive(&1));
        assert!(table.is_empty());
    }

    #[test]
    fn none_generation_never_matches_missing_or_allocated_slot() {
        let mut table = table();
        assert!(!table.is_current(&1, RequestGeneration::NONE));
        assert!(!table.accept_result(&1, RequestGeneration::NONE, Level::Low));
        assert_eq!(table.reached(&1), Level::None);

        table.apply_snapshot("a", snapshot(&[(1, Level::Low)]), 1);
        let generation = table.generation(&1);
        assert!(!generation.is_none());
        assert!(!table.is_current(&1, RequestGeneration::NONE));
        assert!(!table.accept_result(&1, RequestGeneration::NONE, Level::High));
        assert_eq!(table.reached(&1), Level::None);
        assert!(table.accept_result(&1, generation, Level::Low));
        assert_eq!(table.reached(&1), Level::Low);
    }

    #[test]
    fn priority_change_keeps_the_inflight_partition_generation() {
        let mut table = PartitionDemand::new("navigation");
        let key = String::from("north");
        let pages = BTreeMap::from([(key.clone(), Level::Low)]);
        table.apply_snapshot_with_priority("agent", pages.clone(), 1, 1);
        let ticket = table.generation(&key);
        table.apply_snapshot_with_priority("agent", pages, 5, 2);
        assert_eq!(table.request(&key, &"agent").unwrap().priority, 5);
        assert!(table.accept_result(&key, ticket, Level::Low));
    }

    #[test]
    fn same_target_holder_changes_keep_generation() {
        let mut table = table();
        table.apply_snapshot("a", snapshot(&[(1, Level::High)]), 1);
        let generation = table.generation(&1);
        assert!(table.accept_result(&1, generation, Level::High));

        // 另一持有者加入同一目标（低级别不改变聚合 High）：代次保持稳定。
        table.apply_snapshot("b", snapshot(&[(1, Level::Low)]), 2);
        assert_eq!(table.generation(&1), generation);
        assert_eq!(table.request_generation(&1, &"b"), Some(generation));
        assert!(table.accept_result(&1, generation, Level::High));

        // 移除低级别持有者，聚合目标仍是 High：仍不失效。
        table.apply_snapshot("b", snapshot(&[]), 3);
        assert_eq!(table.generation(&1), generation);
        assert!(table.is_current(&1, generation));

        // 移除决定性持有者使聚合目标降到 Low：才换新代次并拒绝旧票号。
        table.apply_snapshot("a", snapshot(&[]), 4);
        let next = table.generation(&1);
        assert!(next > generation);
        assert!(!table.is_current(&1, generation));
        assert!(!table.accept_result(&1, generation, Level::High));
        assert!(table.accept_result(&1, next, Level::Low));
    }
}
