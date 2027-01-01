//! 复用 Bevy 全局 [`ComputeTaskPool`](bevy::tasks::ComputeTaskPool) 的有界并行批处理。
//!
//! 本模块只提供“一批纯输入 → 稳定顺序输出”的机制：
//! - 不创建线程池，只借用已初始化的 Bevy 计算线程池；
//! - 每批同时在途的任务数受 `max_in_flight` 限制，且不超过输入数与线程数；
//! - 结果按输入下标回填，与线程完工先后无关；
//! - 小批、`max_in_flight <= 1` 或线程池尚未初始化时，直接在当前线程按输入顺序执行。
//!
//! 调用方只能把无共享可变状态的纯计算放进闭包；ECS、interner、持久化等
//! 共享可变状态必须留在调用线程顺序处理。

use bevy::tasks::ComputeTaskPool;

/// 少于该数量的批次直接顺序执行，避免 scope 调度开销超过计算本身。
const MIN_PARALLEL_ITEMS: usize = 4;

/// 用全局计算线程池对 `items` 做有界并行映射，按输入顺序返回结果。
///
/// 同时最多 `max_in_flight` 个任务在途（还受 `items.len()` 与线程池线程数限制），
/// 每个任务按固定步长处理多个输入，结果通过下标回填而不是依赖完工顺序。
///
/// `items.len() < 4`、`max_in_flight <= 1`（含 0）或全局计算线程池尚未初始化时，
/// 直接在当前线程按输入顺序执行，不触碰线程池。闭包要求 `Sync`，且结果要求
/// `Send + 'static`（与 Bevy `TaskPool::scope` 的任务结果约束一致）。
pub fn bounded_ordered_map<T, R, F>(items: &[T], max_in_flight: usize, f: F) -> Vec<R>
where
    T: Sync,
    R: Send + 'static,
    F: Fn(&T) -> R + Sync,
{
    if items.len() < MIN_PARALLEL_ITEMS || max_in_flight <= 1 {
        return items.iter().map(f).collect();
    }
    let Some(pool) = ComputeTaskPool::try_get() else {
        return items.iter().map(f).collect();
    };
    let workers = max_in_flight.min(items.len()).min(pool.thread_num().max(1));
    if workers <= 1 {
        return items.iter().map(f).collect();
    }

    let mut slots: Vec<Option<R>> = (0..items.len()).map(|_| None).collect();
    let indexed = pool.scope(|scope| {
        for worker in 0..workers {
            let f = &f;
            scope.spawn(async move {
                let mut local = Vec::new();
                let mut index = worker;
                while index < items.len() {
                    local.push((index, f(&items[index])));
                    index += workers;
                }
                local
            });
        }
    });

    for worker_results in indexed {
        for (index, value) in worker_results {
            slots[index] = Some(value);
        }
    }
    slots
        .into_iter()
        .map(|slot| slot.expect("每个输入下标都必须被某个任务回填"))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::Duration;

    use bevy::tasks::TaskPoolBuilder;

    use super::*;

    /// 测试统一初始化全局计算线程池；已初始化时复用既有实例。
    fn ensure_test_pool() {
        ComputeTaskPool::get_or_init(|| TaskPoolBuilder::new().num_threads(4).build());
    }

    #[test]
    fn results_stay_in_input_order_even_when_first_item_finishes_last() {
        ensure_test_pool();
        let items = [0usize, 1, 2, 3];
        let results = bounded_ordered_map(&items, 2, |&item| {
            if item == 0 {
                std::thread::sleep(Duration::from_millis(30));
            }
            item * 10
        });
        assert_eq!(results, vec![0, 10, 20, 30], "结果必须按输入顺序回填");
    }

    #[test]
    fn in_flight_tasks_never_exceed_limit_and_results_keep_order() {
        ensure_test_pool();
        let items: Vec<usize> = (0..12).collect();
        let active = AtomicUsize::new(0);
        let max_active = AtomicUsize::new(0);
        let results = bounded_ordered_map(&items, 2, |&item| {
            let now = active.fetch_add(1, Ordering::SeqCst) + 1;
            max_active.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(5));
            active.fetch_sub(1, Ordering::SeqCst);
            item * 2
        });
        assert_eq!(
            results,
            items.iter().map(|item| item * 2).collect::<Vec<_>>()
        );
        assert!(
            max_active.load(Ordering::SeqCst) <= 2,
            "同时在途任务数必须受 max_in_flight 限制"
        );
    }

    #[test]
    fn small_batches_and_single_in_flight_run_sequentially() {
        ensure_test_pool();
        let items = [1usize, 2, 3];
        let seen = Mutex::new(Vec::new());
        let results = bounded_ordered_map(&items, 8, |&item| {
            seen.lock().expect("seen 未毒化").push(item);
            item + 1
        });
        assert_eq!(results, vec![2, 3, 4]);
        assert_eq!(seen.into_inner().expect("seen 未毒化"), items.to_vec());

        let items = [5usize, 6, 7, 8];
        let seen = Mutex::new(Vec::new());
        let results = bounded_ordered_map(&items, 1, |&item| {
            seen.lock().expect("seen 未毒化").push(item);
            item * 3
        });
        assert_eq!(results, vec![15, 18, 21, 24]);
        assert_eq!(seen.into_inner().expect("seen 未毒化"), items.to_vec());
    }
}
