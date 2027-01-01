//! 通用键控状态表：内容态与调度进度两条独立的轴。
//!
//! 内容态由调用方的 [`ContentState`] 定义（推进序与取消回退目标），本模块只
//! 负责通用状态机：单向推进、排队 / 取消、取消计数 `epoch` 与迟到结果裁决。
//! 调度进度 [`WorkState`] 只描述“任务跑到哪一步”，与内容态互不影响，所以
//! “生成中取消”不会被写成一次非法反向迁移。
//!
//! 表键 `K` 由调用方定义，容器是 `BTreeMap`：遍历顺序只由键决定，与插入顺序、
//! 哈希种子无关。本模块只用整数，没有浮点，也没有 `HashMap`。
//!
//! ## 内容态迁移
//!
//! 内容态按 [`ContentState::rank`] 单向推进：`to.rank() >= from.rank()` 合法
//! （允许跳级），同态幂等，反向迁移拒绝并保持原状。回到更早状态只能走
//! [`KeyedStateTable::cancel`] + [`KeyedStateTable::reset`]，`reset` 的回退目标由
//! [`ContentState::rollback`] 决定（`None` 表示该内容态不可回退）。
//!
//! ## 调度迁移
//!
//! | 操作 | `Idle` | `Queued` | `Running` | `Cancelled` |
//! | --- | --- | --- | --- | --- |
//! | `enqueue` | -> `Queued` | 无变化 | 拒绝 | -> `Queued`（重试） |
//! | `begin` | 拒绝 | -> `Running` | 无变化 | 拒绝 |
//! | `finish` | 无变化 | 拒绝 | -> `Idle` | 拒绝 |
//! | `cancel` | 无变化 | -> `Cancelled` | -> `Cancelled` | 无变化 |
//! | `reset` | -> `Idle`（内容态回退） | 拒绝 | 拒绝 | -> `Idle`（内容态回退） |
//!
//! 同状态迁移一律是“无变化”而不是错误：重复入队 / 重复 `begin` / 重复 `finish`
//! 不是非法操作。
//!
//! ## 迟到结果
//!
//! `StateSlot` 带一个同键单调递增的票号 `epoch`（见 [`KeyedStateTable::epoch`]）：
//! `Queued` / `Running -> Cancelled` 必取新票；空闲槽被 [`KeyedStateTable::reclaim`]
//! 回收或被 [`KeyedStateTable::retire`] 结束生命周期后，同键重建会取更高的新票。
//! 后台任务在入队 / 开始时记下 epoch，回写结果前用 [`KeyedStateTable::is_stale`]
//! 判定——epoch 不一致、该槽已被取消或键不存在，结果必须丢弃。旧票不会因回收 /
//! 移除后同键复用而重新有效。
//!
//! 本文件只做类型与状态机，不做系统、不注册 Plugin。

use std::collections::BTreeMap;
use std::fmt::Debug;

use bevy::prelude::Resource;

/// 内容态策略：调用方定义具体内容态、推进序与取消回退目标。
///
/// 本 trait 不依赖体素：任何有“内容推进 / 取消回退”语义的状态机都可复用
/// [`KeyedStateTable`]。
pub trait ContentState: Copy + Default + Eq + Debug + Send + Sync + 'static {
    /// 推进序号；只用于判定单向推进，不参与内容判定。
    fn rank(self) -> u8;

    /// 取消后 `reset` 允许回退到的内容态；`None` 表示该内容态不可回退。
    fn rollback(self) -> Option<Self> {
        let _ = self;
        None
    }
}

/// 调度进度：任务跑到哪一步，与内容态是两条独立的轴。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WorkState {
    /// 空闲：没有任务在排队或在跑。
    #[default]
    Idle,
    /// 已入队，等待预算。
    Queued,
    /// 正在执行（分步任务可能跨多个 tick）。
    Running,
    /// 已取消：在跑的任务结果作废，等待调用方决定回到 `Idle` 还是重新入队。
    Cancelled,
}

/// 状态机拒绝一次迁移的原因；拒绝时状态保持原样。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateError<C> {
    /// 内容态只允许单向推进；反向迁移必须走 `cancel` + `reset`。
    BackwardTransition {
        /// 迁移前的内容态。
        from: C,
        /// 请求迁移到的内容态（比 `from` 靠前）。
        to: C,
    },
    /// 调度进度不允许这次迁移（例如 `Running -> Queued`）。
    IllegalWorkTransition {
        /// 迁移前的状态。
        from: WorkState,
        /// 请求迁移到的状态。
        to: WorkState,
    },
    /// 还有排队 / 在跑的任务，必须先 `cancel` 才能 `reset`。
    PendingWork {
        /// 迁移前的调度状态（`Queued` 或 `Running`）。
        work: WorkState,
    },
}

/// 一个键的状态槽。
///
/// 字段私有：所有迁移都必须经过 [`KeyedStateTable`] 的方法，避免绕过状态机直接改字段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StateSlot<C> {
    content: C,
    work: WorkState,
    epoch: u64,
}

impl<C: ContentState> Default for StateSlot<C> {
    fn default() -> Self {
        Self {
            content: C::default(),
            work: WorkState::default(),
            epoch: 0,
        }
    }
}

impl<C: Copy> StateSlot<C> {
    /// 内容态。
    #[must_use]
    pub const fn content(self) -> C {
        self.content
    }

    /// 调度进度。
    #[must_use]
    pub const fn work(self) -> WorkState {
        self.work
    }

    /// 取消计数（迟到结果判据的来源）。
    #[must_use]
    pub const fn epoch(self) -> u64 {
        self.epoch
    }
}

/// 通用键控状态表：`K -> StateSlot<C>`。
///
/// 用 `BTreeMap`：遍历顺序由键序决定，与插入顺序无关。
/// 未插入的键按 `StateSlot::default()`（`C::default()` / `Idle` / epoch 0）读取。
#[derive(Resource, Clone, Debug, PartialEq, Eq)]
pub struct KeyedStateTable<K, C> {
    slots: BTreeMap<K, StateSlot<C>>,
    /// 新槽的票号下限；只被回收推高，保证同键重建不会拿到旧票。
    recycle_floor: u64,
}

impl<K, C> KeyedStateTable<K, C> {
    /// 空表。
    #[must_use]
    pub const fn new() -> Self {
        Self {
            slots: BTreeMap::new(),
            recycle_floor: 0,
        }
    }
}

impl<K, C> Default for KeyedStateTable<K, C> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K, C> KeyedStateTable<K, C>
where
    K: Copy + Ord,
    C: ContentState,
{
    /// 推进内容态。
    ///
    /// 合法条件：`to.rank() >= 当前.rank()`（单向推进，允许跳级）。
    ///
    /// 返回 `Ok(true)` 表示状态变化，`Ok(false)` 表示已经是目标状态（幂等）；
    /// 反向迁移返回 `StateError::BackwardTransition` 且**不改变**状态。
    pub fn advance(&mut self, key: K, to: C) -> Result<bool, StateError<C>> {
        let from = self
            .slots
            .get(&key)
            .map_or_else(C::default, |slot| slot.content);
        if to.rank() < from.rank() {
            return Err(StateError::BackwardTransition { from, to });
        }
        if to == from {
            return Ok(false);
        }
        let slot = self.slot_or_insert(key);
        slot.content = to;
        Ok(true)
    }

    /// 入队：`Idle` / `Cancelled` -> `Queued`。
    ///
    /// `Cancelled` 之后重新入队是一次合法重试（epoch 已在 `Self::cancel` 时加一，
    /// 旧任务的迟到结果仍然会被 `Self::is_stale` 判为过期）。
    /// `Queued` 重复入队返回 `Ok(false)`；`Running` 入队返回
    /// `StateError::IllegalWorkTransition`。
    pub fn enqueue(&mut self, key: K) -> Result<bool, StateError<C>> {
        self.transition_work(
            key,
            &[WorkState::Idle, WorkState::Cancelled],
            WorkState::Queued,
        )
    }

    /// 开始执行：`Queued` -> `Running`。
    ///
    /// 其余来源一律 `StateError::IllegalWorkTransition`，`Running` 重复开始返回 `Ok(false)`。
    pub fn begin(&mut self, key: K) -> Result<bool, StateError<C>> {
        self.transition_work(key, &[WorkState::Queued], WorkState::Running)
    }

    /// 执行完成：`Running` -> `Idle`。
    ///
    /// `Queued` / `Cancelled` 一律 `StateError::IllegalWorkTransition`；
    /// 已经是 `Idle` 时返回 `Ok(false)`（同态迁移是幂等，不是错误）。
    pub fn finish(&mut self, key: K) -> Result<bool, StateError<C>> {
        self.transition_work(key, &[WorkState::Running], WorkState::Idle)
    }

    /// 取消：把 `Queued` / `Running` 转成 `Cancelled`，并把 epoch 加一。
    ///
    /// 返回是否发生变化：`Idle`（没有可取消的任务）与已 `Cancelled` 都返回 `false`，
    /// 且不递增 epoch（没有在途任务需要作废）。
    ///
    /// 本方法**不**改内容态：回到 `Idle` / 初始内容态由调用方决定，见 `Self::reset`。
    pub fn cancel(&mut self, key: K) -> bool {
        let Some(slot) = self.slots.get_mut(&key) else {
            return false;
        };
        if !matches!(slot.work, WorkState::Queued | WorkState::Running) {
            return false;
        }
        slot.epoch = slot.epoch.checked_add(1).expect("状态票号溢出");
        slot.work = WorkState::Cancelled;
        true
    }

    /// 取消后收敛：`Cancelled` / `Idle` -> `Idle`，并按 [`ContentState::rollback`]
    /// 回退内容态。
    ///
    /// - 回退目标为 `None` 的内容态保持不动（已定稿内容不能被当成半成品丢掉）；
    /// - `Queued` / `Running` 返回 `StateError::PendingWork`：必须先 `Self::cancel`；
    /// - `Idle` 且内容态没有可回退的步骤时返回 `Ok(false)`。
    pub fn reset(&mut self, key: K) -> Result<bool, StateError<C>> {
        let Some(slot) = self.slots.get_mut(&key) else {
            return Ok(false);
        };
        match slot.work {
            WorkState::Queued | WorkState::Running => {
                return Err(StateError::PendingWork { work: slot.work });
            }
            WorkState::Idle | WorkState::Cancelled => {}
        }
        let mut changed = false;
        if slot.work == WorkState::Cancelled {
            slot.work = WorkState::Idle;
            changed = true;
        }
        if let Some(previous) = C::rollback(slot.content) {
            slot.content = previous;
            changed = true;
        }
        Ok(changed)
    }

    /// 调度轴迁移的共用实现：同状态是 `Ok(false)`，不在 `allowed_from` 里则拒绝。
    ///
    /// 缺失键按默认 `Idle` 判断；被拒绝或同态的迁移不会创建空槽。
    fn transition_work(
        &mut self,
        key: K,
        allowed_from: &[WorkState],
        to: WorkState,
    ) -> Result<bool, StateError<C>> {
        let from = self
            .slots
            .get(&key)
            .map_or(WorkState::Idle, |slot| slot.work);
        if from == to {
            return Ok(false);
        }
        if !allowed_from.contains(&from) {
            return Err(StateError::IllegalWorkTransition { from, to });
        }
        let slot = self.slot_or_insert(key);
        slot.work = to;
        Ok(true)
    }

    /// 安全回收一个槽：仅当调度为 `Idle` 且内容态已回到 [`ContentState`] 的默认值时移除。
    ///
    /// 排队 / 在跑 / 已取消的槽不会被回收；非默认内容态（例如已定稿、不可回退的
    /// 内容）视为仍需保留，也不会被回收；已完成槽的显式生命周期结束走
    /// [`Self::retire`]。回收会推高表内票号下限，之后同键重建使用更高的新 epoch，
    /// 所有旧 epoch 继续失效。
    pub fn reclaim(&mut self, key: K) -> bool {
        let Some(slot) = self.slots.get(&key) else {
            return false;
        };
        if slot.work != WorkState::Idle || slot.content != C::default() {
            return false;
        }
        self.remove_with_next_ticket(key, slot.epoch)
    }

    /// 显式结束一个已完成分区的驻留生命周期：仅当调度为 `Idle` 时移除槽。
    ///
    /// 与 [`Self::reclaim`] 不同，允许删除非默认内容态（例如已定稿、不可回退的
    /// 内容）。调用方必须确认该键的权威数据已安全提交 / 移交且真正离开内存后才
    /// 调用；排队、在跑、已取消（尚未 `reset`）的槽一律拒绝并保持原样。
    /// 移除会推高表内票号下限，之后同键重建使用更高的新 epoch，所有旧票继续失效。
    pub fn retire(&mut self, key: K) -> bool {
        let Some(slot) = self.slots.get(&key) else {
            return false;
        };
        if slot.work != WorkState::Idle {
            return false;
        }
        self.remove_with_next_ticket(key, slot.epoch)
    }

    /// 删除槽并把票号下限推到至少 `epoch + 1`。
    fn remove_with_next_ticket(&mut self, key: K, epoch: u64) -> bool {
        let next = epoch.checked_add(1).expect("状态票号溢出，无法安全移除");
        self.recycle_floor = self.recycle_floor.max(next);
        self.slots.remove(&key);
        true
    }

    /// 取一个槽；缺失时按当前回收票号下限创建，保持插入顺序无关的确定性。
    fn slot_or_insert(&mut self, key: K) -> &mut StateSlot<C> {
        let epoch = self.recycle_floor;
        self.slots.entry(key).or_insert_with(|| StateSlot {
            epoch,
            ..StateSlot::default()
        })
    }

    /// 读一个槽；未插入的键返回 `None`。
    #[must_use]
    pub fn slot(&self, key: K) -> Option<StateSlot<C>> {
        self.slots.get(&key).copied()
    }

    /// 内容态；未插入的键按 `C::default()` 读。
    #[must_use]
    pub fn content_state(&self, key: K) -> C {
        self.slots
            .get(&key)
            .map_or_else(C::default, |slot| slot.content)
    }

    /// 调度进度；未插入的键按 `Idle` 读。
    #[must_use]
    pub fn work_state(&self, key: K) -> WorkState {
        self.slots
            .get(&key)
            .map_or(WorkState::Idle, |slot| slot.work)
    }

    /// 当前取消计数；未插入的键返回 0。
    ///
    /// 后台任务在入队 / 开始时记下这个值；回写前用它做 `Self::is_stale` 判定。
    #[must_use]
    pub fn epoch(&self, key: K) -> u64 {
        self.slots.get(&key).map_or(0, |slot| slot.epoch)
    }

    /// 迟到结果判据：`epoch` 与表中不一致、该槽已被取消、或键不存在，都返回 `true`。
    ///
    /// 返回 `true` 时调用方必须丢弃结果。
    #[must_use]
    pub fn is_stale(&self, key: K, epoch: u64) -> bool {
        match self.slots.get(&key) {
            Some(slot) => slot.epoch != epoch || slot.work == WorkState::Cancelled,
            None => true,
        }
    }

    /// 表里的槽数。
    #[must_use]
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    /// 表是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// 按键升序遍历：`(键, 槽)`。顺序只由键决定。
    pub fn iter(&self) -> impl Iterator<Item = (&K, StateSlot<C>)> + '_ {
        self.slots.iter().map(|(key, slot)| (key, *slot))
    }

    /// 按键升序遍历键。
    pub fn keys(&self) -> impl Iterator<Item = K> + '_ {
        self.slots.keys().copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 非体素测试内容态：三档推进 + 中间态可回退。
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
    enum TestContent {
        #[default]
        Unloaded,
        Undetermined,
        Determined,
    }

    impl ContentState for TestContent {
        fn rank(self) -> u8 {
            match self {
                Self::Unloaded => 0,
                Self::Undetermined => 1,
                Self::Determined => 2,
            }
        }

        fn rollback(self) -> Option<Self> {
            (self == Self::Undetermined).then_some(Self::Unloaded)
        }
    }

    type TestTable = KeyedStateTable<u32, TestContent>;

    const CONTENT_STATES: [TestContent; 3] = [
        TestContent::Unloaded,
        TestContent::Undetermined,
        TestContent::Determined,
    ];

    const WORK_STATES: [WorkState; 4] = [
        WorkState::Idle,
        WorkState::Queued,
        WorkState::Running,
        WorkState::Cancelled,
    ];

    /// 把一个新表驱动到指定的调度状态（只走合法路径）。
    fn table_in(key: u32, work: WorkState) -> TestTable {
        let mut table = TestTable::new();
        match work {
            WorkState::Idle => {}
            WorkState::Queued => assert_eq!(table.enqueue(key), Ok(true)),
            WorkState::Running => {
                assert_eq!(table.enqueue(key), Ok(true));
                assert_eq!(table.begin(key), Ok(true));
            }
            WorkState::Cancelled => {
                assert_eq!(table.enqueue(key), Ok(true));
                assert_eq!(table.begin(key), Ok(true));
                assert!(table.cancel(key));
            }
        }
        assert_eq!(table.work_state(key), work);
        table
    }

    /// 内容态全迁移矩阵：向前合法、同态幂等、反向拒绝且保持原状。
    #[test]
    fn content_transition_matrix_is_one_way() {
        let key = 1;
        for from in CONTENT_STATES {
            for to in CONTENT_STATES {
                let mut table = TestTable::new();
                if from != TestContent::Unloaded {
                    assert_eq!(table.advance(key, from), Ok(true));
                }
                assert_eq!(table.content_state(key), from);

                let result = table.advance(key, to);
                if to.rank() > from.rank() {
                    assert_eq!(result, Ok(true), "{from:?} -> {to:?} 应合法");
                    assert_eq!(table.content_state(key), to);
                } else if to.rank() == from.rank() {
                    assert_eq!(result, Ok(false), "{from:?} -> {to:?} 应幂等");
                    assert_eq!(table.content_state(key), from);
                } else {
                    assert_eq!(
                        result,
                        Err(StateError::BackwardTransition { from, to }),
                        "{from:?} -> {to:?} 必须拒绝"
                    );
                    assert_eq!(table.content_state(key), from, "拒绝后必须保持原状");
                }
            }
        }
    }

    /// 反向迁移不能通过 `advance` 绕过；只能 `cancel` + `reset`。
    #[test]
    fn backward_advance_does_not_touch_state() {
        let key = 2;
        let mut table = TestTable::new();
        assert_eq!(table.advance(key, TestContent::Determined), Ok(true));
        assert_eq!(
            table.advance(key, TestContent::Undetermined),
            Err(StateError::BackwardTransition {
                from: TestContent::Determined,
                to: TestContent::Undetermined,
            })
        );
        assert_eq!(
            table.advance(key, TestContent::Unloaded),
            Err(StateError::BackwardTransition {
                from: TestContent::Determined,
                to: TestContent::Unloaded,
            })
        );
        assert_eq!(table.content_state(key), TestContent::Determined);
    }

    /// 调度轴全迁移矩阵：每个来源状态 × 五个操作。
    #[test]
    fn work_transition_matrix_matches_documented_edges() {
        let key = 3;
        for from in WORK_STATES {
            // enqueue：Idle / Cancelled -> Queued；Queued 幂等；Running 拒绝。
            let mut table = table_in(key, from);
            let result = table.enqueue(key);
            match from {
                WorkState::Idle | WorkState::Cancelled => assert_eq!(result, Ok(true)),
                WorkState::Queued => assert_eq!(result, Ok(false)),
                WorkState::Running => assert_eq!(
                    result,
                    Err(StateError::IllegalWorkTransition {
                        from,
                        to: WorkState::Queued,
                    })
                ),
            }
            let expected = if from == WorkState::Running {
                WorkState::Running
            } else {
                WorkState::Queued
            };
            assert_eq!(table.work_state(key), expected);

            // begin：Queued -> Running；其余（Running 幂等）都拒绝。
            let mut table = table_in(key, from);
            let result = table.begin(key);
            match from {
                WorkState::Queued => assert_eq!(result, Ok(true)),
                WorkState::Running => assert_eq!(result, Ok(false)),
                WorkState::Idle | WorkState::Cancelled => assert_eq!(
                    result,
                    Err(StateError::IllegalWorkTransition {
                        from,
                        to: WorkState::Running,
                    })
                ),
            }
            let expected = if from == WorkState::Queued {
                WorkState::Running
            } else {
                from
            };
            assert_eq!(table.work_state(key), expected);

            // finish：Running -> Idle；Idle 幂等；Queued / Cancelled 拒绝。
            let mut table = table_in(key, from);
            let result = table.finish(key);
            match from {
                WorkState::Running => {
                    assert_eq!(result, Ok(true));
                    assert_eq!(table.work_state(key), WorkState::Idle);
                }
                WorkState::Idle => {
                    assert_eq!(result, Ok(false));
                    assert_eq!(table.work_state(key), WorkState::Idle);
                }
                WorkState::Queued | WorkState::Cancelled => {
                    assert_eq!(
                        result,
                        Err(StateError::IllegalWorkTransition {
                            from,
                            to: WorkState::Idle,
                        })
                    );
                    assert_eq!(table.work_state(key), from);
                }
            }

            // cancel：Queued / Running -> Cancelled 并递增 epoch；其余无变化。
            let mut table = table_in(key, from);
            let epoch_before = table.epoch(key);
            let changed = table.cancel(key);
            match from {
                WorkState::Queued | WorkState::Running => {
                    assert!(changed);
                    assert_eq!(table.work_state(key), WorkState::Cancelled);
                    assert_eq!(table.epoch(key), epoch_before.wrapping_add(1));
                }
                WorkState::Idle | WorkState::Cancelled => {
                    assert!(!changed);
                    assert_eq!(table.work_state(key), from);
                    assert_eq!(table.epoch(key), epoch_before);
                }
            }

            // reset：Idle / Cancelled -> Idle；Queued / Running 拒绝。
            let mut table = table_in(key, from);
            let result = table.reset(key);
            match from {
                WorkState::Queued | WorkState::Running => {
                    assert_eq!(result, Err(StateError::PendingWork { work: from }));
                    assert_eq!(table.work_state(key), from);
                }
                WorkState::Idle | WorkState::Cancelled => {
                    assert_eq!(result, Ok(from == WorkState::Cancelled));
                    assert_eq!(table.work_state(key), WorkState::Idle);
                }
            }
        }
    }

    /// 取消后重新请求，旧票与旧任务结果必须被拒绝。
    #[test]
    fn cancelled_work_rejects_late_result_after_retry() {
        let key = 4;
        let mut table = TestTable::new();
        assert_eq!(table.advance(key, TestContent::Undetermined), Ok(true));
        assert_eq!(table.enqueue(key), Ok(true));
        let ticket = table.epoch(key);
        assert!(!table.is_stale(key, ticket), "入队后的票应该有效");

        assert_eq!(table.begin(key), Ok(true));
        assert!(table.cancel(key), "Running -> Cancelled");
        assert_ne!(table.epoch(key), ticket);
        assert!(table.is_stale(key, ticket), "取消后的迟到结果必须丢弃");

        // 取消后重试：新任务拿新 epoch，旧票仍然过期。
        assert_eq!(table.enqueue(key), Ok(true), "Cancelled 可以重新入队");
        let retry = table.epoch(key);
        assert_ne!(retry, ticket);
        assert!(!table.is_stale(key, retry));
        assert!(
            table.is_stale(key, ticket),
            "重请求后旧任务结果仍然必须拒绝"
        );

        // 结果回来时槽已经被再次取消。
        assert!(table.cancel(key));
        assert!(table.is_stale(key, retry));

        // 键不存在时任何票都过期。
        assert!(table.is_stale(255, 0));

        // 收敛：Cancelled -> Idle，内容态 Undetermined -> Unloaded。
        assert_eq!(table.reset(key), Ok(true));
        assert_eq!(table.work_state(key), WorkState::Idle);
        assert_eq!(table.content_state(key), TestContent::Unloaded);
        assert!(table.is_stale(key, retry), "旧票在 reset 后依旧过期");
    }

    /// 内容态回退只发生在可回退态，且必须 `reset`。
    #[test]
    fn reset_rolls_back_only_rollbackable_content() {
        let key = 5;
        let mut table = TestTable::new();

        // 只有提案：取消后回退到未加载。
        assert_eq!(table.advance(key, TestContent::Undetermined), Ok(true));
        assert_eq!(table.enqueue(key), Ok(true));
        assert_eq!(table.begin(key), Ok(true));
        assert_eq!(
            table.reset(key),
            Err(StateError::PendingWork {
                work: WorkState::Running,
            }),
            "有在跑的任务时不能直接回退"
        );
        assert_eq!(table.content_state(key), TestContent::Undetermined);
        assert!(table.cancel(key));
        assert_eq!(table.reset(key), Ok(true));
        assert_eq!(table.content_state(key), TestContent::Unloaded);
        assert_eq!(table.work_state(key), WorkState::Idle);

        // 已定稿：不因 reset 回退。
        assert_eq!(table.advance(key, TestContent::Determined), Ok(true));
        assert_eq!(table.reset(key), Ok(false));
        assert_eq!(table.content_state(key), TestContent::Determined);

        assert_eq!(table.enqueue(key), Ok(true));
        assert!(table.cancel(key));
        assert_eq!(table.reset(key), Ok(true));
        assert_eq!(
            table.content_state(key),
            TestContent::Determined,
            "不可回退的内容不能被当成半成品丢掉"
        );
    }

    /// 未插入的键按默认槽读取，不改变表。
    #[test]
    fn missing_key_reads_default_slot() {
        let key = 6;
        let table = TestTable::new();
        assert!(table.is_empty());
        assert_eq!(table.len(), 0);
        assert_eq!(table.content_state(key), TestContent::Unloaded);
        assert_eq!(table.work_state(key), WorkState::Idle);
        assert_eq!(table.epoch(key), 0);
        assert_eq!(table.slot(key), None);
    }

    /// 遍历顺序只由键序决定：乱序插入得到相同序列。
    #[test]
    fn iteration_order_is_key_order_regardless_of_insertion() {
        let keys = [1, 2, 3, 4, 5, 10, 20, 21];

        let mut shuffled = TestTable::new();
        for index in [5, 0, 7, 2, 6, 1, 4, 3] {
            assert_eq!(shuffled.enqueue(keys[index]), Ok(true));
        }
        let mut ordered = TestTable::new();
        for key in keys {
            assert_eq!(ordered.enqueue(key), Ok(true));
        }

        let iterated: Vec<_> = shuffled.keys().collect();
        let mut sorted = iterated.clone();
        sorted.sort();
        assert_eq!(iterated, sorted, "BTreeMap 升序遍历");
        assert_eq!(iterated, ordered.keys().collect::<Vec<_>>());
        assert_eq!(shuffled, ordered, "表内容与插入顺序无关");
        assert_eq!(
            shuffled.iter().map(|(key, _)| *key).collect::<Vec<_>>(),
            iterated
        );
        assert_eq!(shuffled.len(), keys.len());
        assert!(!shuffled.is_empty());
    }

    /// 大量非体素键循环：每次取消 / 复位后回收，表长不累积且旧票永远过期。
    #[test]
    fn reclaim_cycles_many_non_voxel_keys_without_history() {
        let mut table = TestTable::new();
        let mut retired = Vec::new();
        for key in 0..2048u32 {
            assert_eq!(table.enqueue(key), Ok(true));
            let queued = table.epoch(key);
            assert_eq!(table.begin(key), Ok(true));
            assert_eq!(table.advance(key, TestContent::Undetermined), Ok(true));
            assert!(table.cancel(key));
            let cancelled = table.epoch(key);
            assert_ne!(cancelled, queued);
            assert_eq!(table.reset(key), Ok(true));
            assert!(table.reclaim(key), "空闲且已回到默认内容后应可回收");
            assert!(table.is_stale(key, queued));
            assert!(table.is_stale(key, cancelled));
            assert_eq!(table.len(), 0, "循环回收不得保留历史槽");
            retired.push((key, queued, cancelled));
        }

        for (key, queued, cancelled) in retired {
            assert_eq!(table.enqueue(key), Ok(true));
            let reused = table.epoch(key);
            assert_ne!(reused, queued, "回收后同键复用不得复用旧票");
            assert_ne!(reused, cancelled, "回收后同键复用不得复用取消票");
            assert!(!table.is_stale(key, reused));
            assert!(table.is_stale(key, queued));
            assert!(table.is_stale(key, cancelled));
            assert!(table.cancel(key));
            assert_eq!(table.reset(key), Ok(true));
            assert!(table.reclaim(key));
            assert_eq!(table.len(), 0);
        }
    }

    /// 回收只接受完全空闲且无保留内容的槽；其他键的状态不受影响。
    #[test]
    fn reclaim_requires_idle_default_and_keeps_independent_keys() {
        let mut table = TestTable::new();
        assert_eq!(table.enqueue(1), Ok(true));
        let other_epoch = table.epoch(2);
        assert_eq!(table.enqueue(2), Ok(true));
        assert!(!table.reclaim(1), "排队中的槽不能回收");
        assert_eq!(table.work_state(2), WorkState::Queued);
        assert_eq!(table.epoch(2), other_epoch);

        assert_eq!(table.begin(1), Ok(true));
        assert!(!table.reclaim(1), "运行中的槽不能回收");
        assert!(table.cancel(1));
        assert!(!table.reclaim(1), "已取消但未复位的槽不能回收");
        assert_eq!(table.reset(1), Ok(true));
        assert!(table.reclaim(1));
        assert!(table.slot(1).is_none());

        assert_eq!(table.work_state(2), WorkState::Queued);
        assert_eq!(table.epoch(2), other_epoch, "回收键 1 不得改动键 2");

        assert_eq!(table.advance(3, TestContent::Undetermined), Ok(true));
        assert!(!table.reclaim(3), "非默认内容必须保留");
        assert_eq!(table.reset(3), Ok(true));
        assert!(table.reclaim(3));

        assert_eq!(table.advance(4, TestContent::Determined), Ok(true));
        assert!(!table.reclaim(4), "已定稿内容不可回收");
        assert_eq!(table.content_state(4), TestContent::Determined);
    }

    /// 显式结束驻留生命周期：只接受 Idle 的已完成槽，移除后同键重建拒绝旧票。
    #[test]
    fn retire_releases_idle_completed_slot_and_rejects_unfinished_work() {
        let key = 7;
        let mut table = TestTable::new();
        assert_eq!(table.advance(key, TestContent::Determined), Ok(true));
        let old_epoch = table.epoch(key);
        assert!(!table.is_stale(key, old_epoch));

        assert!(table.retire(key), "已完成且空闲的槽可以结束生命周期");
        assert_eq!(table.len(), 0, "安全结束后槽必须删除");
        assert_eq!(table.content_state(key), TestContent::Unloaded);
        assert!(table.is_stale(key, old_epoch), "槽不存在时旧票必须过期");

        // 同键重建拿到更高票号；旧票继续被拒绝。
        assert_eq!(table.enqueue(key), Ok(true));
        let rebuilt = table.epoch(key);
        assert!(rebuilt > old_epoch, "重建必须取比旧槽更高的票号");
        assert!(!table.is_stale(key, rebuilt));
        assert!(table.is_stale(key, old_epoch));

        // 排队 / 运行 / 已取消（复位的窗口）都不得被误回收。
        assert!(!table.retire(key), "排队中的槽不能结束生命周期");
        assert_eq!(table.begin(key), Ok(true));
        assert!(!table.retire(key), "运行中的槽不能结束生命周期");
        assert!(table.cancel(key));
        assert!(!table.retire(key), "已取消但未收敛的槽不能结束生命周期");
        assert!(table.slot(key).is_some());
        let cancelled = table.epoch(key);
        assert_eq!(table.reset(key), Ok(true));
        assert_eq!(table.work_state(key), WorkState::Idle);
        assert!(table.retire(key), "复位收敛后的已完成槽可以结束生命周期");
        assert_eq!(table.len(), 0);
        assert!(table.is_stale(key, cancelled));
        assert!(table.is_stale(key, rebuilt));
    }
}
