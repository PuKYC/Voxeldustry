//! 离线固定步采样。运行方式见 docs/项目架构/规则性能测试.md。
mod comparison;

use super::*;
use bevy::tasks::{ComputeTaskPool, TaskPoolBuilder};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

// 仅单元测试二进制；普通构建时编译掉计数，避免原子操作干扰计时。
struct CountingSystem;

#[global_allocator]
static ALLOCATOR: CountingSystem = CountingSystem;
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
const COUNT: bool = option_env!("RULE_COUNT_ALLOCS").is_some();

fn count() {
    if COUNT {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
    }
}

// SAFETY: 原样转交 System，计数不分配内存，也不读写分配的区域。
unsafe impl GlobalAlloc for CountingSystem {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count();
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count();
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count();
        unsafe { System.realloc(ptr, layout, size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

fn rss_kib() -> Option<usize> {
    std::fs::read_to_string("/proc/self/status")
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Load {
    Idle,
    Change,
    Churn,
    Due,
}

// Bevy 全局线程池只初始化一次。每个子进程读取同一份第 159 步的存档，
// 对照父进程连续运行至第 222 步的逐步摘要。
#[test]
#[ignore = "需要独占运行并启动四个测试子进程"]
fn replay_thread_counts() {
    use game_engine::save::{
        read_world_meta_with_frozen, write_world_meta_with_frozen, SavePaths, WorldMeta,
    };
    const SLOT: &str = "VOXELDUSTRY_REPLAY_TEST_SLOT";
    if let Some(dir) = std::env::var_os(SLOT) {
        let threads = std::env::var("RULE_THREADS").unwrap().parse().unwrap();
        let pool =
            ComputeTaskPool::get_or_init(|| TaskPoolBuilder::new().num_threads(threads).build());
        assert_eq!(pool.thread_num(), threads);
        let dir = std::path::PathBuf::from(dir);
        let (_, frozen) = read_world_meta_with_frozen(&SavePaths::new(&dir))
            .unwrap()
            .unwrap();
        let frozen = frozen.unwrap();
        let (rules, dt) = RuleCheckpoint::prepare_frozen(&frozen).unwrap();
        let mut replay = app(Some(rules), SimulationRole::OfflineAuthority);
        replay.insert_resource(Time::<Fixed>::from_duration(dt));
        RuleCheckpoint::restore_frozen(&frozen, replay.world_mut()).unwrap();
        let expected = std::fs::read(dir.join("expected")).unwrap();
        assert_eq!(expected.len(), 63 * 32);
        for (i, digest) in expected.as_chunks::<32>().0.iter().enumerate() {
            step(&mut replay, 1);
            assert_eq!(
                source::rules_checksum_v2(replay.world_mut()),
                *digest,
                "threads={threads} tick={}",
                i + 160
            );
        }
        assert_eq!(replay.world().resource::<Deaths>().count, 1);
        std::fs::write(dir.join(format!("passed-{threads}")), []).unwrap();
        return;
    }

    let dir = std::env::temp_dir().join(format!("voxeldustry-replay-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let mut live = app(
        Some(PreparedRules::builtin(true).unwrap()),
        SimulationRole::OfflineAuthority,
    );
    let entity = player(&mut live);
    step(&mut live, 99);
    hungry(&mut live, entity, 0);
    step(&mut live, 60);
    let frozen = RuleCheckpoint::freeze(live.world_mut()).unwrap();
    let meta = WorldMeta {
        world_tick: 159,
        next_stable_entity_id: 43,
        ..default()
    };
    write_world_meta_with_frozen(&SavePaths::new(&dir), &meta, Some(&frozen)).unwrap();
    let mut expected = Vec::new();
    for _ in 160..=222 {
        step(&mut live, 1);
        expected.extend_from_slice(&source::rules_checksum_v2(live.world_mut()));
    }
    std::fs::write(dir.join("expected"), expected).unwrap();
    for threads in ["1", "2", "4", "8"] {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "rules::tests::performance::replay_thread_counts",
            ])
            .env(SLOT, &dir)
            .env("RULE_THREADS", threads)
            .status()
            .unwrap();
        assert!(status.success(), "threads={threads}");
        assert!(dir.join(format!("passed-{threads}")).is_file());
    }
    std::fs::remove_dir_all(dir).unwrap();
}

fn spawn(app: &mut App, id: usize, starving: bool) -> Entity {
    app.world_mut()
        .spawn((
            StableEntityId(id as u64),
            ExactHealth::full(2),
            Hunger::new(i32::from(!starving), 10).unwrap(),
        ))
        .id()
}

fn measure(rules: &PreparedRules, n: usize, load: Load, samples: usize) {
    let reject = load == Load::Due && n > runtime::MAX_COMMANDS;
    let mut times = Vec::with_capacity(samples);
    let mut allocations = 0;
    let mut rss = None;
    let mut checksum = None;
    // 故障世界不可重用；每次到期都从独立世界的第 61 步采样。
    let repeats = if load == Load::Due { samples } else { 1 };
    for _ in 0..repeats {
        let mut sim = app(Some(rules.clone()), SimulationRole::OfflineAuthority);
        let mut entities: Vec<_> = (1..=n)
            .map(|id| spawn(&mut sim, id, load == Load::Due))
            .collect();
        step(&mut sim, if load == Load::Due { 60 } else { 2 });
        for i in 0..samples / repeats {
            match load {
                Load::Change => {
                    // 两步一组，先进入再退出，避免混入到期负载。
                    let start = (i / 2 % 100) * (n / 100);
                    for &entity in &entities[start..start + n / 100] {
                        hungry(&mut sim, entity, (i % 2) as i32);
                    }
                }
                Load::Churn => {
                    let width = n / 10;
                    let start = (i % 10) * width;
                    for (j, e) in entities[start..start + width].iter_mut().enumerate() {
                        sim.world_mut().entity_mut(*e).despawn();
                        *e = spawn(&mut sim, n + i * width + j + 1, true);
                    }
                }
                _ => {}
            }
            let before = ALLOCS.load(Ordering::Relaxed);
            let start = Instant::now();
            if reject {
                sim.world_mut().run_schedule(FixedUpdate);
            } else {
                step(&mut sim, 1);
            }
            times.push(start.elapsed().as_nanos());
            allocations += ALLOCS.load(Ordering::Relaxed) - before;
            rss = rss.max(rss_kib());

            if reject {
                let fault = sim
                    .world()
                    .resource::<RuleFault>()
                    .0
                    .clone()
                    .expect("默认预算应触发故障");
                assert!(
                    fault.starts_with(&format!("rule commands exceed budget: 0 + {n}")),
                    "实际故障：{fault}"
                );
                assert!(sim.world().resource::<Messages<DamageEvent>>().is_empty());
                assert!(RuleCheckpoint::capture(sim.world_mut()).is_err());
            }
            let active = &sim.world().resource::<runtime::State>().active;
            let expected = match load {
                Load::Idle => 0,
                Load::Change => (1 - i % 2) * (n / 100),
                Load::Churn => (i + 1).min(10) * (n / 10),
                Load::Due => n,
            };
            assert_eq!(active.len(), expected);
            // 单独运行 FixedUpdate 不会自动轮转组件移除记录。
            sim.world_mut().clear_trackers();
        }
        let hp = if load == Load::Due && !reject { 1 } else { 2 };
        for e in entities {
            assert_eq!(health(&sim, e), hp);
            let starving = sim.world().get::<Hunger>(e).unwrap().current() == 0;
            assert_eq!(
                sim.world()
                    .resource::<runtime::State>()
                    .active
                    .contains_key(&e),
                starving
            );
        }
        if !reject {
            let digest = source::rules_checksum_v2(sim.world_mut());
            assert_eq!(*checksum.get_or_insert(digest), digest);
        }
    }
    times.sort_unstable();
    let percentile = |p: usize| times[(samples * p).div_ceil(100) - 1];
    println!(
        "{load:?} n={n} threads={} reject={reject} samples={samples} p50_ns={} p95_ns={} p99_ns={} \
         allocs_per_step={:?} max_rss_kib={rss:?} checksum={checksum:02x?}",
        ComputeTaskPool::get().thread_num(),
        percentile(50),
        percentile(95),
        percentile(99),
        COUNT.then_some(allocations as f64 / samples as f64)
    );
}

fn settings() -> (usize, Vec<usize>) {
    let samples = std::env::var("RULE_SAMPLES").map_or(100, |v| v.parse::<usize>().unwrap());
    assert!(samples > 0);
    if let Ok(value) = std::env::var("RULE_THREADS") {
        let threads = value.parse::<usize>().unwrap();
        assert!(threads > 0);
        let pool =
            ComputeTaskPool::get_or_init(|| TaskPoolBuilder::new().num_threads(threads).build());
        assert_eq!(pool.thread_num(), threads);
    }
    let sizes = std::env::var("RULE_SIZE").map_or_else(
        |_| vec![1_000, 10_000, 100_000],
        |v| {
            let n = v.parse::<usize>().unwrap();
            assert!((100..=100_000).contains(&n) && n.is_multiple_of(100));
            vec![n]
        },
    );
    (samples, sizes)
}

#[test]
#[ignore = "离线性能矩阵，需单独运行"]
fn offline_matrix() {
    let (samples, sizes) = settings();
    let rules = PreparedRules::builtin(true).unwrap();
    println!(
        "fingerprint={:02x?} batches={}",
        rules.fingerprint(),
        rules.plan().batches().len()
    );
    for n in sizes {
        for load in [Load::Idle, Load::Change, Load::Churn, Load::Due] {
            measure(&rules, n, load, samples);
        }
    }
}
