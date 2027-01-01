//! 非体素分区（导航页）用公开流式通用 API 完整走一遍：多持有者聚合、排队、
//! 加载接纳、错误阻断、取消与旧结果失效、卸载重试及重新请求撤销。

use std::collections::BTreeMap;
use std::path::PathBuf;

use game_engine::streaming::{
    ContentState, DemandQueue, KeyedStateTable, LoadResult, PartitionDemand, PendingUnloads,
    StreamProvider, WorkState,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct PageId(u32);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Need {
    #[default]
    None,
    Preview,
    Full,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Holder {
    MiniMap,
    Navigator,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum NavContent {
    #[default]
    Unloaded,
    Loaded,
}

impl ContentState for NavContent {
    fn rollback(self) -> Option<Self> {
        (self == Self::Loaded).then_some(Self::Unloaded)
    }

    fn rank(self) -> u8 {
        match self {
            Self::Unloaded => 0,
            Self::Loaded => 1,
        }
    }
}

struct NavStore {
    pages: BTreeMap<PageId, LoadResult<u32>>,
    committed: Vec<PageId>,
}

impl StreamProvider<PageId> for NavStore {
    type Output = u32;

    fn load(&self, key: PageId) -> LoadResult<u32> {
        self.pages.get(&key).cloned().unwrap_or(LoadResult::Miss)
    }

    fn commit(&mut self, key: PageId) {
        self.committed.push(key);
    }
}

#[test]
fn non_voxel_nav_pages_share_the_generic_streaming_pipeline() {
    const P1: PageId = PageId(1);
    const P2: PageId = PageId(2);
    const P3: PageId = PageId(3);

    let mut demand = PartitionDemand::<PageId, Need, Holder>::new("nav");
    let mut state = KeyedStateTable::<PageId, NavContent>::new();
    let mut queue = DemandQueue::<PageId, Need>::new();
    let mut pending = PendingUnloads::<PageId, u32>::new();
    let mut store = NavStore {
        pages: BTreeMap::from([
            (P1, LoadResult::Hit(11)),
            (
                P2,
                LoadResult::Failed {
                    path: PathBuf::new(),
                    reason: "io timeout".to_string(),
                },
            ),
            (P3, LoadResult::Pending),
        ]),
        committed: Vec::new(),
    };

    // 两个持有者共享 P1，聚合级别取最大值，优先级随请求携带。
    let tick = demand.begin_tick();
    demand.apply_snapshot_with_priority(
        Holder::MiniMap,
        BTreeMap::from([(P1, Need::Preview), (P2, Need::Preview)]),
        1,
        tick,
    );
    demand.apply_snapshot_with_priority(
        Holder::Navigator,
        BTreeMap::from([(P1, Need::Full), (P3, Need::Full)]),
        5,
        tick,
    );
    let slot = demand.slot(&P1).expect("P1 槽位存在");
    assert_eq!(slot.requests().len(), 2);
    assert_eq!(slot.desired(), Need::Full);
    let request = demand
        .request(&P1, &Holder::Navigator)
        .expect("Navigator 请求存在");
    assert_eq!(request.provider.as_str(), "nav");
    assert_eq!(
        (request.key, request.level, request.holder, request.priority),
        (P1, Need::Full, Holder::Navigator, 5)
    );
    assert_eq!(request.generation, demand.generation(&P1));

    // 消费脏集：写目标、入队、进入排队态。
    let dirty: Vec<_> = demand.take_dirty().into_iter().collect();
    assert_eq!(dirty, vec![P1, P2, P3]);
    for key in dirty {
        let level = demand.slot(&key).expect("脏槽位存在").desired();
        assert!(demand.set_target(&key, level, tick));
        queue.insert(key, level);
        assert_eq!(state.enqueue(key), Ok(true));
    }
    assert_eq!(queue.len(), 3);

    // 排队预算逐个加载；P1 命中并只在代次校验通过后接纳。
    assert_eq!(queue.select_ready(1, |_, _| true), vec![(P1, Need::Full)]);
    let gen1 = demand.generation(&P1);
    assert_eq!(state.begin(P1), Ok(true));
    assert_eq!(store.load(P1), LoadResult::Hit(11));
    assert!(demand.accept_result(&P1, gen1, Need::Full));
    assert_eq!(demand.reached(&P1), Need::Full);
    assert_eq!(state.advance(P1, NavContent::Loaded), Ok(true));
    assert_eq!(state.finish(P1), Ok(true));
    store.commit(P1);
    queue.remove(&P1);
    assert_eq!(store.committed, vec![P1]);

    // P2 读取失败：保留诊断、阻断重试，绝不回退生成或提交。
    let mut errors = BTreeMap::new();
    assert_eq!(
        queue.select_ready(1, |key, _| !errors.contains_key(key)),
        vec![(P2, Need::Preview)]
    );
    assert_eq!(state.begin(P2), Ok(true));
    let failure = store.load(P2);
    assert!(failure.is_failed() && failure.record().is_none());
    let LoadResult::Failed { reason, .. } = failure else {
        panic!("P2 必须是显式错误");
    };
    errors.insert(P2, reason);
    assert_eq!(state.finish(P2), Ok(true));
    assert_eq!(state.content_state(P2), NavContent::Unloaded);
    assert_eq!(store.committed, vec![P1]);

    // 被阻断的 P2 留在队列但不占预算，下一条 P3 仍被选中。
    assert_eq!(
        queue.select_ready(1, |key, _| !errors.contains_key(key)),
        vec![(P3, Need::Full)]
    );
    assert_eq!(errors.get(&P2).map(String::as_str), Some("io timeout"));

    // P3 运行中被取消；迟到结果在请求代次与任务 epoch 两侧都失效。
    assert_eq!(state.begin(P3), Ok(true));
    let old_epoch = state.epoch(P3);
    let old_gen = demand.generation(&P3);
    assert!(store.load(P3).is_pending());
    let tick = demand.begin_tick();
    demand.apply_snapshot_with_priority(
        Holder::Navigator,
        BTreeMap::from([(P1, Need::Full)]),
        5,
        tick,
    );
    assert!(demand.take_dirty().contains(&P3));
    assert_ne!(demand.generation(&P3), old_gen);
    assert!(state.cancel(P3));
    assert_eq!(state.work_state(P3), WorkState::Cancelled);
    assert!(state.is_stale(P3, old_epoch));
    assert_eq!(state.reset(P3), Ok(true));
    assert!(!demand.accept_result(&P3, old_gen, Need::Full));
    assert_eq!(demand.reached(&P3), Need::None);

    // 重新请求 P3 得到新代次；旧结果仍失效，新结果按当前代次接纳。
    let tick = demand.begin_tick();
    demand.apply_snapshot_with_priority(
        Holder::Navigator,
        BTreeMap::from([(P1, Need::Full), (P3, Need::Preview)]),
        5,
        tick,
    );
    assert!(demand.take_dirty().contains(&P3));
    let gen3 = demand.generation(&P3);
    assert_ne!(gen3, old_gen);
    assert!(demand.set_target(&P3, Need::Preview, tick));
    queue.insert(P3, Need::Preview);
    assert_eq!(state.enqueue(P3), Ok(true));
    assert!(state.is_stale(P3, old_epoch));
    assert!(!state.is_stale(P3, state.epoch(P3)));
    assert_eq!(state.begin(P3), Ok(true));
    store.pages.insert(P3, LoadResult::Hit(33));
    assert_eq!(store.load(P3), LoadResult::Hit(33));
    assert!(demand.accept_result(&P3, gen3, Need::Preview));
    assert_eq!(demand.reached(&P3), Need::Preview);
    assert_eq!(state.advance(P3, NavContent::Loaded), Ok(true));
    assert_eq!(state.finish(P3), Ok(true));
    store.commit(P3);
    queue.remove(&P3);
    assert_eq!(store.committed, vec![P1, P3]);

    // P1 失去全部持有者：首次卸载交接失败保留登记，重试后按代次确认释放。
    let tick = demand.begin_tick();
    demand.apply_snapshot_with_priority(
        Holder::MiniMap,
        BTreeMap::from([(P2, Need::Preview)]),
        1,
        tick,
    );
    demand.apply_snapshot_with_priority(
        Holder::Navigator,
        BTreeMap::from([(P3, Need::Preview)]),
        5,
        tick,
    );
    assert!(!demand.is_requested(&P1));
    assert!(demand.take_dirty().contains(&P1));
    assert!(demand.set_target(&P1, Need::None, tick));
    assert!(pending.register(P1, 11));
    let failed_handoff = pending.select_ready(|_, _| true);
    assert_eq!(failed_handoff.len(), 1);
    assert_eq!(failed_handoff[0].key(), &P1);
    assert!(pending.contains_key(&P1));
    assert_eq!(pending.get(&P1), Some(&11));
    let retry = pending.select_ready(|_, _| true);
    let mut released = Vec::new();
    assert_eq!(
        pending.commit_ready(retry, |key, bytes| released.push((key, bytes))),
        1
    );
    assert_eq!(released, vec![(P1, 11)]);
    assert_eq!(state.reset(P1), Ok(true));
    assert_eq!(state.content_state(P1), NavContent::Unloaded);
    assert!(pending.is_empty());
    let gen1_release = demand.generation(&P1);
    assert!(demand.accept_result(&P1, gen1_release, Need::None));
    assert!(demand.prune_inactive(&P1));

    // P3 进入待卸载后又被重新请求：撤销登记，旧候选不得误释放。
    let tick = demand.begin_tick();
    demand.apply_snapshot_with_priority(Holder::Navigator, BTreeMap::new(), 5, tick);
    assert!(!demand.is_requested(&P3));
    assert!(demand.set_target(&P3, Need::None, tick));
    assert!(pending.register(P3, 33));
    let stale_unload = pending.select_ready(|_, _| true);
    assert_eq!(stale_unload.len(), 1);
    let tick = demand.begin_tick();
    demand.apply_snapshot_with_priority(
        Holder::Navigator,
        BTreeMap::from([(P3, Need::Preview)]),
        5,
        tick,
    );
    assert!(demand.is_requested(&P3));
    assert!(demand.set_target(&P3, Need::Preview, tick));
    assert!(pending.cancel(&P3));
    assert!(!pending.contains_key(&P3));
    let mut released_after_cancel = Vec::new();
    assert_eq!(
        pending.commit_ready(stale_unload, |key, bytes| {
            released_after_cancel.push((key, bytes))
        }),
        0
    );
    assert!(released_after_cancel.is_empty());
    assert_eq!(state.content_state(P3), NavContent::Loaded);
    assert_eq!(demand.reached(&P3), Need::Preview);
}
