//! 通用需求工作队列：按稳定键序保存待处理需求，并按步预算挑选可处理项。
//!
//! 本模块只负责“有哪些键还在等待、目标值是什么、本步按什么顺序挑几个”：
//! - 键与值由调用方定义，容器是 `BTreeMap`，遍历顺序只由键决定；
//! - 调度状态机（`Queued` / `Running` / `Cancelled` 与 epoch）由
//!   [`crate::streaming::KeyedStateTable`] 负责；
//! - 需求聚合、持有者引用与代次由 [`crate::streaming::PartitionDemand`] 负责。
//!
//! 本队列不保存阻塞 / 暂存标志：阻塞与暂存是调用方的事实，通过
//! [`DemandQueue::select_ready`] 的就绪谓词注入，避免同一状态出现两份权威。
//! 被谓词跳过的条目留在队列里且**不消耗**本步预算；只有外部显式解除阻塞
//! （重试）后，下一次挑选才会再次命中它们。
//!
//! 只用整数与标准库容器，没有浮点、哈希或墙钟。

use std::collections::BTreeMap;

use bevy::prelude::Resource;

/// 泛型需求工作队列：`K -> V`，键序即稳定处理顺序。
///
/// 字段私有：外部只能通过队列方法读写，队列自身只是工作项的单一存储，
/// 不实现内容态 / 调度态迁移。
#[derive(Resource, Clone, Debug, PartialEq, Eq)]
pub struct DemandQueue<K, V> {
    entries: BTreeMap<K, V>,
}

impl<K, V> DemandQueue<K, V> {
    /// 空队列。
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
        }
    }

    /// 队列长度。
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 队列是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 按键升序遍历：`(键, 值)`。顺序只由键决定。
    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> + '_ {
        self.entries.iter()
    }

    /// 按键升序遍历键。
    pub fn keys(&self) -> impl Iterator<Item = &K> + '_ {
        self.entries.keys()
    }
}

impl<K, V> Default for DemandQueue<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K, V> DemandQueue<K, V>
where
    K: Ord,
{
    /// 写入或更新键的目标值；返回旧值。
    ///
    /// 重复插入只更新值，不会产生第二份排队项。
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        self.entries.insert(key, value)
    }

    /// 移除键并返回原值。
    pub fn remove(&mut self, key: &K) -> Option<V> {
        self.entries.remove(key)
    }

    /// 键是否存在。
    #[must_use]
    pub fn contains_key(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }

    /// 读取键的目标值。
    #[must_use]
    pub fn get(&self, key: &K) -> Option<&V> {
        self.entries.get(key)
    }

    /// 可变读取键的目标值（例如只更新目标档位而不重新入队）。
    #[must_use]
    pub fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        self.entries.get_mut(key)
    }
}

impl<K, V> DemandQueue<K, V>
where
    K: Copy + Ord,
    V: Copy,
{
    /// 按键序挑选本步最多 `budget` 个就绪需求，返回 `(键, 值)`，不从队列移除。
    ///
    /// `ready` 返回 `false` 的条目（例如已阻塞或已暂存）留在队列里继续等待，
    /// 且不占用预算；`ready` 返回 `true` 的条目按升序填满预算即停止。
    /// 解除阻塞 / 重试必须由调用方显式改变谓词的事实来源；本方法不会自动重试。
    pub fn select_ready(
        &self,
        budget: usize,
        mut ready: impl FnMut(&K, &V) -> bool,
    ) -> Vec<(K, V)> {
        if budget == 0 {
            return Vec::new();
        }
        let mut selected = Vec::new();
        for (key, value) in &self.entries {
            if selected.len() >= budget {
                break;
            }
            if !ready(key, value) {
                continue;
            }
            selected.push((*key, *value));
        }
        selected
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn insert_update_and_remove_keep_one_entry_per_key() {
        let mut queue: DemandQueue<u32, u8> = DemandQueue::new();
        assert!(queue.is_empty());
        assert_eq!(queue.insert(2, 10), None);
        assert_eq!(queue.insert(1, 20), None);
        assert_eq!(queue.insert(2, 30), Some(10), "重复入队只更新目标值");
        assert_eq!(queue.len(), 2);
        assert_eq!(queue.get(&2), Some(&30));
        assert!(queue.contains_key(&1));
        assert_eq!(
            queue.keys().copied().collect::<Vec<_>>(),
            vec![1, 2],
            "遍历顺序只由键决定"
        );
        *queue.get_mut(&1).expect("键存在") = 21;
        assert_eq!(queue.get(&1), Some(&21));
        assert_eq!(queue.remove(&2), Some(30));
        assert_eq!(queue.remove(&2), None);
        assert_eq!(queue.len(), 1);
    }

    #[test]
    fn select_ready_is_stable_key_order_and_respects_budget() {
        let mut queue: DemandQueue<u32, u8> = DemandQueue::new();
        for (key, value) in [(9, 90), (3, 30), (7, 70), (1, 10)] {
            queue.insert(key, value);
        }
        assert_eq!(queue.select_ready(0, |_, _| true), Vec::new());
        assert_eq!(
            queue.select_ready(2, |_, _| true),
            vec![(1, 10), (3, 30)],
            "按插入无关的键序选满预算"
        );
        assert_eq!(
            queue.select_ready(10, |_, _| true),
            vec![(1, 10), (3, 30), (7, 70), (9, 90)]
        );
        assert_eq!(queue.len(), 4, "挑选不移除队列条目");
    }

    #[test]
    fn blocked_or_staged_entries_do_not_consume_budget_until_explicit_retry() {
        let mut queue: DemandQueue<u32, u8> = DemandQueue::new();
        for key in [1, 2, 3, 4, 5] {
            queue.insert(key, key as u8);
        }
        let mut blocked = BTreeSet::from([1, 3]);
        let staged = BTreeSet::from([5]);

        let selected =
            queue.select_ready(2, |key, _| !blocked.contains(key) && !staged.contains(key));
        assert_eq!(
            selected,
            vec![(2, 2), (4, 4)],
            "被阻塞 / 已暂存的键留在队列，且不占用本步预算"
        );
        assert_eq!(queue.len(), 5);

        // 未显式重试时下一次挑选仍然跳过阻塞项，但预算足够时可以越过它们。
        let selected =
            queue.select_ready(3, |key, _| !blocked.contains(key) && !staged.contains(key));
        assert_eq!(selected, vec![(2, 2), (4, 4)], "只剩两个就绪项");

        // 显式重试解除阻塞后才重新进入可处理集合，仍按稳定键序。
        assert!(blocked.remove(&1));
        let selected =
            queue.select_ready(2, |key, _| !blocked.contains(key) && !staged.contains(key));
        assert_eq!(selected, vec![(1, 1), (2, 2)]);
    }
}
