//! 通用待卸载登记队列：按键稳定顺序保存待卸载项，提供撤销与代次核验提交。
//!
//! 本模块只保存「哪些键等待卸载及其业务元数据」，不直接释放资源，也不依赖
//! 体素或驻留类型。安全卸载由调用方按固定四步完成：
//!
//! 1. 降档时 [`register`](PendingUnloads::register) 登记；同键已登记时不覆盖、
//!    不二次登记，每次登记分配唯一递增代次；
//! 2. 重新请求 / 复活时 [`cancel`](PendingUnloads::cancel) 撤销登记；
//! 3. 交接前 [`select_ready`](PendingUnloads::select_ready) 按键升序取候选
//!    `(键, 代次)` 快照；交接失败时直接丢弃快照，登记原样保留供下次重试；
//! 4. 交接成功后 [`commit_ready`](PendingUnloads::commit_ready) 按键 + 代次
//!    原子核验并移除条目，再执行释放。已撤销、已确认或撤销后同键重新登记的
//!    旧候选都不会命中，因此不会误释放或双重释放。
//!
//! 容器是 `BTreeMap`，遍历与提交顺序只由键决定，不依赖哈希或墙钟。

use std::collections::btree_map::Entry;
use std::collections::BTreeMap;

use bevy::prelude::Resource;

#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingEntry<V> {
    generation: u64,
    value: V,
}

/// 一次 [`select_ready`](PendingUnloads::select_ready) 选出的卸载候选。
///
/// 候选只携带键与登记代次，不复制业务元数据；只有键和代次都与当前登记
/// 一致时 [`commit_ready`](PendingUnloads::commit_ready) 才会确认释放。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingUnloadCandidate<K> {
    key: K,
    generation: u64,
}

impl<K> PendingUnloadCandidate<K> {
    /// 候选键。
    #[must_use]
    pub fn key(&self) -> &K {
        &self.key
    }

    /// 候选对应登记的代次。
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

/// 待卸载登记表：`K -> V`，键序即稳定提交顺序。
#[derive(Resource, Clone, Debug, PartialEq, Eq)]
pub struct PendingUnloads<K, V> {
    entries: BTreeMap<K, PendingEntry<V>>,
    next_generation: u64,
}

impl<K, V> PendingUnloads<K, V> {
    /// 空登记表。
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            next_generation: 0,
        }
    }

    /// 登记项数。
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 按键升序遍历 `(键, 元数据)`。
    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> + '_ {
        self.entries.iter().map(|(key, entry)| (key, &entry.value))
    }

    /// 按键升序遍历键。
    pub fn keys(&self) -> impl Iterator<Item = &K> + '_ {
        self.entries.keys()
    }
}

impl<K, V> Default for PendingUnloads<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: Ord, V> PendingUnloads<K, V> {
    /// 登记一个待卸载项；同键已登记时保留原元数据并返回 `false`。
    ///
    /// 每次成功登记都会分配全局唯一递增代次，使旧候选在撤销并重新登记后失效。
    pub fn register(&mut self, key: K, value: V) -> bool {
        match self.entries.entry(key) {
            Entry::Occupied(_) => false,
            Entry::Vacant(slot) => {
                self.next_generation = self
                    .next_generation
                    .checked_add(1)
                    .expect("待卸载登记代次溢出");
                slot.insert(PendingEntry {
                    generation: self.next_generation,
                    value,
                });
                true
            }
        }
    }

    /// 重新请求 / 复活：撤销该键的待卸载登记，返回是否确实撤销。
    pub fn cancel(&mut self, key: &K) -> bool {
        self.entries.remove(key).is_some()
    }

    /// 键是否仍在等待卸载。
    #[must_use]
    pub fn contains_key(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }

    /// 读取待卸载元数据。
    #[must_use]
    pub fn get(&self, key: &K) -> Option<&V> {
        self.entries.get(key).map(|entry| &entry.value)
    }
}

impl<K: Ord + Clone, V> PendingUnloads<K, V> {
    /// 按稳定键序选出满足 `ready` 的候选 `(键, 代次)`，不修改登记表。
    ///
    /// `ready` 返回 `false` 的项留在表内等待后续重试；交接失败时调用方只需
    /// 丢弃返回值，登记与活资源都保持不变。
    pub fn select_ready(
        &self,
        mut ready: impl FnMut(&K, &V) -> bool,
    ) -> Vec<PendingUnloadCandidate<K>> {
        let mut selected = Vec::new();
        for (key, entry) in &self.entries {
            if ready(key, &entry.value) {
                selected.push(PendingUnloadCandidate {
                    key: key.clone(),
                    generation: entry.generation,
                });
            }
        }
        selected
    }

    /// 提交确认一批已成功移交的候选，按候选顺序逐个释放。
    ///
    /// 仅当候选的键与代次都与当前登记一致时才原子移除并调用 `release`；
    /// 已撤销、已确认或撤销后同键重新登记（代次变化）的旧候选都会被跳过，
    /// 因此不会误释放同一键或重复释放。返回实际确认并释放的数量。
    pub fn commit_ready(
        &mut self,
        candidates: impl IntoIterator<Item = PendingUnloadCandidate<K>>,
        mut release: impl FnMut(K, V),
    ) -> usize {
        let mut committed = 0;
        for candidate in candidates {
            let matches = self
                .entries
                .get(&candidate.key)
                .is_some_and(|entry| entry.generation == candidate.generation);
            if !matches {
                continue;
            }
            if let Some(entry) = self.entries.remove(&candidate.key) {
                release(candidate.key, entry.value);
                committed += 1;
            }
        }
        committed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Meta {
        from: u8,
    }

    fn meta(from: u8) -> Meta {
        Meta { from }
    }

    #[test]
    fn register_dedups_and_select_is_stable_key_order() {
        let mut pending: PendingUnloads<u32, Meta> = PendingUnloads::new();
        assert!(!pending.cancel(&1), "未登记键撤销无效果");
        assert!(pending.register(9, meta(9)));
        assert!(pending.register(3, meta(3)));
        assert!(pending.register(7, meta(7)));
        assert!(
            !pending.register(3, meta(33)),
            "同键重复登记不得覆盖原元数据"
        );
        assert_eq!(pending.get(&3), Some(&meta(3)));
        assert_eq!(pending.len(), 3);
        assert_eq!(
            pending.keys().copied().collect::<Vec<_>>(),
            vec![3, 7, 9],
            "键顺序只由键决定"
        );
        let selected = pending.select_ready(|key, _| *key != 7);
        assert_eq!(
            selected
                .iter()
                .map(|candidate| *candidate.key())
                .collect::<Vec<_>>(),
            vec![3, 9],
            "候选按稳定键序返回且跳过未就绪项"
        );
        assert_ne!(
            selected[0].generation(),
            selected[1].generation(),
            "每次登记代次唯一"
        );
        assert_eq!(pending.len(), 3, "挑选候选不修改登记表");
    }

    #[test]
    fn failed_handoff_keeps_pending_for_retry_and_retry_releases_once() {
        let mut pending: PendingUnloads<u32, Meta> = PendingUnloads::new();
        pending.register(5, meta(5));
        pending.register(2, meta(2));
        pending.register(8, meta(8));

        // 第一次交接失败：候选快照被丢弃，登记与资源都不动。
        let first = pending.select_ready(|_, _| true);
        assert_eq!(
            first
                .iter()
                .map(|candidate| *candidate.key())
                .collect::<Vec<_>>(),
            vec![2, 5, 8]
        );
        let mut released = Vec::new();
        // 失败路径不调用 commit_ready。
        assert_eq!(pending.len(), 3, "交接失败必须保留待卸载与重试机会");
        assert!(released.is_empty());

        // 重试：全部按键序确认，每个键只释放一次。
        let retry = pending.select_ready(|_, _| true);
        let committed = pending.commit_ready(retry, |key, entry| {
            released.push((key, entry.from));
        });
        assert_eq!(committed, 3);
        assert_eq!(released, vec![(2, 2), (5, 5), (8, 8)]);
        assert!(pending.is_empty(), "确认提交后登记清空");

        // 对旧候选再次提交不会重复释放。
        let duplicate = pending.commit_ready(first, |key, _| released.push((key, 0)));
        assert_eq!(duplicate, 0, "已确认 / 已撤销的键不得再次释放");
        assert_eq!(released.len(), 3);
    }

    #[test]
    fn cancel_and_reregister_invalidates_old_candidate_even_with_same_metadata() {
        let mut pending: PendingUnloads<u32, Meta> = PendingUnloads::new();
        pending.register(1, meta(1));
        pending.register(4, meta(4));

        let candidates = pending.select_ready(|_, _| true);
        let stale = candidates
            .iter()
            .find(|candidate| *candidate.key() == 4)
            .expect("4 必须先被选为候选")
            .clone();
        // 候选选出后、提交前重新请求：撤销卸载登记。
        assert!(pending.cancel(&4), "重新请求必须撤销待卸载");
        assert!(!pending.contains_key(&4));
        assert_eq!(pending.get(&4), None);

        // 同键重新登记且元数据相同，但代次必须递增，旧候选失效。
        assert!(pending.register(4, meta(4)));
        let fresh = pending
            .select_ready(|key, _| *key == 4)
            .into_iter()
            .next()
            .expect("重新登记后应重新被选中");
        assert!(fresh.generation() > stale.generation());

        let mut released = Vec::new();
        let stale_count = pending.commit_ready([stale], |key, entry| {
            released.push((key, entry.from));
        });
        assert_eq!(stale_count, 0, "撤销后同键重新登记的旧候选不得释放");
        assert!(released.is_empty());

        let committed = pending.commit_ready(candidates, |key, entry| {
            released.push((key, entry.from));
        });
        assert_eq!(committed, 1, "只确认仍匹配且未被旧候选消费的条目");
        assert_eq!(released, vec![(1, 1)], "旧候选 4 失效，1 正常释放");
        assert!(pending.contains_key(&4), "代次不匹配不得移除新登记");

        let fresh_committed = pending.commit_ready([fresh.clone()], |key, entry| {
            released.push((key, entry.from));
        });
        assert_eq!(fresh_committed, 1);
        assert_eq!(released, vec![(1, 1), (4, 4)]);
        assert!(pending.is_empty());

        // 重复提交已消费候选不得再次释放。
        let again_count = pending.commit_ready([fresh], |key, entry| {
            released.push((key, entry.from));
        });
        assert_eq!(again_count, 0, "重复确认不得再次释放");
        assert_eq!(released.len(), 2);
    }
}
