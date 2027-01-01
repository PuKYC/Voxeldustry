//! 正式 API4 固定步离线采样与跨线程确定性回放。
use bevy::prelude::{App, Entity, FixedUpdate, MinimalPlugins, Time, World};
use bevy::tasks::{ComputeTaskPool, TaskPoolBuilder};
use bevy::time::Fixed;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use crate::{
    app::CoreGameBuilder,
    gameplay::{Deaths, Hunger},
    privacy::ExactHealth,
    simulation_rules::{
        checkpoint, compile_survival_simulation, CompiledSurvivalHost, DEATH_RULE_ID,
        STARVATION_RULE_ID,
    },
};
use game_engine::actor::{spawn_actor, ActorRuntime};
use game_engine::identity::{StableEntityId, StableIdAllocator};
use game_engine::simulation::{
    self, state as sim_state, Budget, RuntimeFault, DEFAULT_MAX_COMMANDS,
};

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

fn formal_app(budget: Option<Budget>) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .insert_resource(Time::<Fixed>::from_hz(60.0));
    let host = match budget {
        Some(budget) => CompiledSurvivalHost::new(compile_survival_simulation().unwrap(), budget),
        None => CompiledSurvivalHost::builtin().unwrap(),
    };
    app.insert_resource(host);
    CoreGameBuilder::default()
        .profile(&["death"])
        .prepare()
        .unwrap()
        .install(&mut app);
    app.world_mut().init_resource::<StableIdAllocator>();
    app.world_mut()
        .resource_mut::<StableIdAllocator>()
        .restore(10_000_000);
    app
}

fn state_hash(world: &mut World) -> [u8; 32] {
    let snapshot = checkpoint::capture(world).expect("健康世界必须可捕获检查点");
    *blake3::hash(&snapshot.encode().expect("检查点必须可编码")).as_bytes()
}

fn spawn_player(app: &mut App, health: i32, hunger: i32) -> Entity {
    let archetype = app
        .world()
        .resource::<ActorRuntime>()
        .archetype_id("player")
        .unwrap();
    let entity = spawn_actor(app.world_mut(), archetype).unwrap();
    app.world_mut().entity_mut(entity).insert((
        StableEntityId(42),
        ExactHealth::full(health),
        Hunger::new(hunger, 10).unwrap(),
    ));
    entity
}

// Bevy 全局线程池只初始化一次。每个子进程读取同一份第 159 步的检查点，
// 对照父进程连续运行至第 222 步的逐步摘要。
#[test]
#[ignore = "需要独占运行并启动四个测试子进程"]
fn replay_thread_counts() {
    const SLOT: &str = "VOXELDUSTRY_REPLAY_TEST_SLOT";
    if let Some(dir) = std::env::var_os(SLOT) {
        let threads = std::env::var("RULE_THREADS").unwrap().parse().unwrap();
        let pool =
            ComputeTaskPool::get_or_init(|| TaskPoolBuilder::new().num_threads(threads).build());
        assert_eq!(pool.thread_num(), threads);
        let dir = std::path::PathBuf::from(dir);
        let bytes = std::fs::read(dir.join("snapshot.bin")).unwrap();
        let snapshot = game_engine::snapshot::GlobalSnapshot::decode(&bytes).unwrap();
        let candidate = formal_app(None);
        let (mut replay, _dynamic) =
            checkpoint::restore(&snapshot, candidate).expect("同定义候选应恢复检查点");
        let expected = std::fs::read(dir.join("expected")).unwrap();
        assert_eq!(expected.len(), 63 * 32);
        for (i, digest) in expected.as_chunks::<32>().0.iter().enumerate() {
            replay.world_mut().run_schedule(FixedUpdate);
            assert_eq!(
                state_hash(replay.world_mut()),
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
    let mut live = formal_app(None);
    let entity = spawn_player(&mut live, 2, 1);
    for _ in 0..99 {
        live.world_mut().run_schedule(FixedUpdate);
    }
    live.world_mut()
        .get_mut::<Hunger>(entity)
        .unwrap()
        .set_current(0);
    for _ in 0..60 {
        live.world_mut().run_schedule(FixedUpdate);
    }
    assert_eq!(sim_state(live.world()).unwrap().tick(), 159);
    let frozen = checkpoint::capture(live.world_mut()).unwrap();
    std::fs::write(dir.join("snapshot.bin"), frozen.encode().unwrap()).unwrap();
    let mut expected = Vec::new();
    for tick in 160..=222u64 {
        live.world_mut().run_schedule(FixedUpdate);
        assert_eq!(sim_state(live.world()).unwrap().tick(), tick);
        expected.extend_from_slice(&state_hash(live.world_mut()));
    }
    std::fs::write(dir.join("expected"), expected).unwrap();
    for threads in ["1", "2", "4", "8"] {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "simulation_rules::tests::performance::replay_thread_counts",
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

fn hungry(app: &mut App, entity: Entity, value: i32) {
    app.world_mut()
        .get_mut::<Hunger>(entity)
        .unwrap()
        .set_current(value);
}

fn health(app: &App, entity: Entity) -> i32 {
    app.world().get::<ExactHealth>(entity).unwrap().current
}

fn measure(n: usize, load: Load, samples: usize) {
    let budget = DEFAULT_MAX_COMMANDS;
    let reject = load == Load::Due && n > budget;
    let mut times = Vec::with_capacity(samples);
    let mut allocations = 0;
    let mut rss = None;
    let mut checksum = None;
    let repeats = if load == Load::Due { samples } else { 1 };
    for _ in 0..repeats {
        let mut sim = formal_app(None);
        let mut entities: Vec<_> = (1..=n)
            .map(|id| spawn(&mut sim, id, load == Load::Due))
            .collect();
        for _ in 0..if load == Load::Due { 60 } else { 2 } {
            sim.world_mut().run_schedule(FixedUpdate);
        }
        for i in 0..samples / repeats {
            match load {
                Load::Change => {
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
            sim.world_mut().run_schedule(FixedUpdate);
            times.push(start.elapsed().as_nanos());
            allocations += ALLOCS.load(Ordering::Relaxed) - before;
            rss = rss.max(rss_kib());
            let state = sim_state(sim.world()).expect("新版模拟状态");
            if reject {
                assert!(matches!(
                    state.fault(),
                    Some(RuntimeFault::BudgetExceeded {
                        resource: "commands",
                        ..
                    })
                ));
                assert!(simulation::requests(sim.world())
                    .unwrap()
                    .simulate()
                    .is_empty());
                assert!(checkpoint::capture(sim.world_mut()).is_err());
            } else {
                assert!(
                    state.fault().is_none(),
                    "{load:?} n={n}: {:?}",
                    state.fault()
                );
            }
            let expected = match load {
                Load::Idle => 0,
                Load::Change => (1 - i % 2) * (n / 100),
                Load::Churn => (i + 1).min(10) * (n / 10),
                Load::Due => n,
            };
            assert_eq!(sim_state(sim.world()).unwrap().dues().count(), expected);
            sim.world_mut().clear_trackers();
        }
        let hp = if load == Load::Due && !reject { 1 } else { 2 };
        for e in entities {
            assert_eq!(health(&sim, e), hp);
            let starving = sim.world().get::<Hunger>(e).unwrap().current() == 0;
            let stable = sim.world().get::<StableEntityId>(e).unwrap();
            let active = sim_state(sim.world())
                .unwrap()
                .due(stable.0, STARVATION_RULE_ID)
                .is_some();
            assert_eq!(active, starving);
        }
        if !reject {
            let digest = state_hash(sim.world_mut());
            assert_eq!(*checksum.get_or_insert(digest), digest);
        }
    }
    times.sort_unstable();
    let percentile = |p: usize| times[(samples * p).div_ceil(100) - 1];
    let committed = if load == Load::Due && !reject { n } else { 0 };
    let rate = committed as f64 * 1e9 / times.iter().sum::<u128>().max(1) as f64;
    println!(
        "{load:?} n={n} threads={} reject={reject} budget={budget} samples={samples} p50_ns={} p95_ns={} p99_ns={} \
         total_ns={} eval_ns={} merge_ns={} commands_per_s={rate:.1} allocs_per_step={:?} max_rss_kib={rss:?} checksum={checksum:02x?}",
        ComputeTaskPool::get().thread_num(),
        percentile(50),
        percentile(95),
        percentile(99),
        percentile(50),
        percentile(50),
        percentile(50),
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
    let compiled = compile_survival_simulation().unwrap();
    let fingerprint = *blake3::hash(&compiled.simulation_identity_bytes()).as_bytes();
    assert!(compiled.rules().rule(STARVATION_RULE_ID).is_some());
    assert!(compiled.rules().rule(DEATH_RULE_ID).is_some());
    println!("program=0 fingerprint={fingerprint:02x?} batches=0");
    for n in sizes {
        for load in [Load::Idle, Load::Change, Load::Churn, Load::Due] {
            measure(n, load, samples);
        }
    }
}
