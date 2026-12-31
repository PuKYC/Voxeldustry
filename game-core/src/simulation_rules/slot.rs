//! 新版生存模拟的正式落盘存读入口（RFC §7.4 / M4）。
//!
//! 本模块只使用 `SnapshotSlotStore` 的新槽位格式，把 `checkpoint::capture` /
//! `checkpoint::restore` 与磁盘槽位连接起来；不读取世界旧存档，也不做旧格式迁移。
//!
//! 新建或成功打开槽位时会取得一份不可克隆的写入绑定：绑定同时记录在槽位句柄与
//! 目标 `World` 中，且包含当前预期代次。保存只接受这个 `World`，并拒绝只读会话、
//! 副本角色、故障运行时、混入的旧规则运行时、外部推进导致的过时代次以及未加载就
//! 覆盖已有槽位。任何拒绝、捕获失败或写盘失败都不会修改活 `World`、槽位预期代次或
//! 已有磁盘代次；读取/恢复失败时只丢弃候选 `App`。

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use bevy::ecs::world::WorldId;
use bevy::prelude::{App, Resource, World};
use game_engine::dynamic::DynamicWorld;
use game_engine::save::SaveStore;
use game_engine::simulation::state as simulation_state;
use game_engine::snapshot::{
    recompose, OwnedSnapshot, OwnershipError, SlotError, SlotInfo, SnapshotSlotStore,
};

use super::checkpoint::{self, CheckpointError};
use super::host::CompiledSurvivalHost;
use crate::input::ReadOnlySession;
use crate::rules::{
    PreparedRules, RuleFault, RuleMetrics, RuleSaveSession, RuleTick, SimulationRole,
};

mod ownership;
use ownership::{ownership_from_world, registry_from_world, restore_components};
pub use ownership::{SurvivalPartitionConfig, SurvivalSaveOwnership};

static NEXT_SLOT_ID: AtomicU64 = AtomicU64::new(1);

fn next_slot_id() -> u64 {
    NEXT_SLOT_ID.fetch_add(1, Ordering::Relaxed)
}

/// 写入绑定错误。
#[derive(Debug)]
pub enum SurvivalSlotError {
    /// 底层新槽位读写失败（损坏、锁冲突、代次不匹配等）。
    Slot(SlotError),
    /// 新版宿主检查点捕获/恢复失败。
    Checkpoint(CheckpointError),
    /// 通用归属分解、重组或校验失败（配置缺失/未知、分区损坏、预算等）。
    Ownership(OwnershipError),
    /// 槽位已有清单，必须走打开/读取流程而不能直接创建覆盖。
    SlotExists,
    /// 尝试打开的槽位目录不存在。
    SlotMissing,
    /// 目标槽位尚无已加载的快照。
    NoSave,
    /// 只读会话或只读角色禁止保存。
    ReadOnlyWorld,
    /// 副本角色禁止保存。
    ReplicaWorld,
    /// 新版模拟运行时已故障，禁止保存。
    FaultedWorld,
    /// 目标 World 未安装新版生存宿主或模拟状态。
    NotSurvivalHost,
    /// 同一 World 混装了旧规则运行时，禁止保存或恢复。
    OldRuntimeMix,
    /// 目标 World 已绑定其他槽位句柄。
    WorldAlreadyBound,
    /// 当前 World 不是本槽位句柄绑定的 World。
    NotBoundToWorld,
    /// 当前 World 绑定的是另一个槽位句柄。
    ForeignSlot,
    /// World 内的绑定代次与句柄预期代次不一致。
    BindingGenerationMismatch { expected: u64, bound: u64 },
    /// 槽位实际代次已经变化，句柄仍持有过时期望代次。
    StaleGeneration { expected: u64, actual: u64 },
    /// 上次发布后同步失败导致提交结果不确定，必须先重新打开槽位。
    ReopenRequired,
}

impl fmt::Display for SurvivalSlotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Slot(SlotError::PublishedSyncFailed(error)) => write!(
                f,
                "槽位清单已发布但目录同步失败，必须重新打开槽位后再写入：{error}"
            ),
            Self::Slot(error) => write!(f, "槽位读写失败：{error}"),
            Self::Checkpoint(error) => write!(f, "生存检查点失败：{error}"),
            Self::Ownership(error) => write!(f, "保存归属失败：{error}"),
            Self::SlotExists => write!(f, "槽位已有存档，禁止未加载直接覆盖"),
            Self::SlotMissing => write!(f, "槽位目录不存在"),
            Self::NoSave => write!(f, "槽位还没有可加载的存档"),
            Self::ReadOnlyWorld => write!(f, "只读会话或只读角色禁止保存"),
            Self::ReplicaWorld => write!(f, "副本角色禁止保存正式生存存档"),
            Self::FaultedWorld => write!(f, "模拟运行时已故障，禁止保存"),
            Self::NotSurvivalHost => write!(f, "目标 World 未安装新版生存宿主或模拟状态"),
            Self::OldRuntimeMix => write!(f, "禁止与旧规则运行时混用存读入口"),
            Self::WorldAlreadyBound => write!(f, "目标 World 已绑定其他槽位"),
            Self::NotBoundToWorld => write!(f, "当前 World 未绑定本槽位写入权"),
            Self::ForeignSlot => write!(f, "当前 World 绑定的是另一个槽位"),
            Self::BindingGenerationMismatch { expected, bound } => {
                write!(f, "World 绑定代次 {bound} 与槽位预期代次 {expected} 不一致")
            }
            Self::StaleGeneration { expected, actual } => {
                write!(f, "槽位代次已过期：预期 {expected}，实际 {actual}")
            }
            Self::ReopenRequired => write!(f, "槽位上次发布结果不确定，必须重新打开槽位后再写入"),
        }
    }
}

impl std::error::Error for SurvivalSlotError {}

impl From<SlotError> for SurvivalSlotError {
    fn from(error: SlotError) -> Self {
        Self::Slot(error)
    }
}

impl From<CheckpointError> for SurvivalSlotError {
    fn from(error: CheckpointError) -> Self {
        Self::Checkpoint(error)
    }
}

impl From<OwnershipError> for SurvivalSlotError {
    fn from(error: OwnershipError) -> Self {
        Self::Ownership(error)
    }
}

/// 记录在活 `World` 中的不可克隆写入绑定。
///
/// 字段私有且不实现 `Clone`/`Copy`；只能由 [`SurvivalSlot::create`] 或
/// [`SurvivalSlot::open`] 在槽位成功创建/恢复之后插入。
#[derive(Resource)]
pub struct SurvivalSlotBinding {
    world_id: WorldId,
    slot_id: u64,
    expected_generation: u64,
}

/// 绑定到一个活 `World` 与槽位代次的新版生存存档句柄。
///
/// 句柄不可克隆；预期代次只在成功写盘后推进。读取失败、候选恢复失败或写入被拒绝
/// 时，句柄代次、World 绑定代次与磁盘内容保持不变。
pub struct SurvivalSlot {
    store: SnapshotSlotStore,
    world_id: WorldId,
    slot_id: u64,
    expected_generation: u64,
    reopen_required: bool,
}

fn validate_writable_world(world: &World) -> Result<(), SurvivalSlotError> {
    if !world.contains_resource::<CompiledSurvivalHost>() || simulation_state(world).is_none() {
        return Err(SurvivalSlotError::NotSurvivalHost);
    }
    if world.contains_resource::<ReadOnlySession>()
        || matches!(
            world.get_resource::<SimulationRole>(),
            Some(SimulationRole::ReadOnly)
        )
    {
        return Err(SurvivalSlotError::ReadOnlyWorld);
    }
    if matches!(
        world.get_resource::<SimulationRole>(),
        Some(SimulationRole::ClientReplica)
    ) {
        return Err(SurvivalSlotError::ReplicaWorld);
    }
    if world.contains_resource::<RuleTick>()
        || world.contains_resource::<RuleMetrics>()
        || world.contains_resource::<RuleFault>()
        || world.contains_resource::<RuleSaveSession>()
        || world.contains_resource::<PreparedRules>()
        || world.contains_resource::<SaveStore>()
    {
        return Err(SurvivalSlotError::OldRuntimeMix);
    }
    if simulation_state(world).is_some_and(|state| state.fault().is_some()) {
        return Err(SurvivalSlotError::FaultedWorld);
    }
    Ok(())
}

impl SurvivalSlot {
    /// 创建并绑定一个全新的新格式槽位。
    ///
    /// 只接受尚无清单的空槽位；已有清单（含损坏清单）一律拒绝，必须先成功打开并
    /// 加载。只读、副本、故障或混入旧运行时的 World 在接触磁盘前就被拒绝。
    pub fn create(root: impl Into<PathBuf>, world: &mut World) -> Result<Self, SurvivalSlotError> {
        validate_writable_world(world)?;
        if world.contains_resource::<SurvivalSlotBinding>() {
            return Err(SurvivalSlotError::WorldAlreadyBound);
        }
        let store = SnapshotSlotStore::open(root)?;
        if store.info()?.is_some() {
            return Err(SurvivalSlotError::SlotExists);
        }
        let world_id = world.id();
        let slot_id = next_slot_id();
        world.insert_resource(SurvivalSlotBinding {
            world_id,
            slot_id,
            expected_generation: 0,
        });
        Ok(Self {
            store,
            world_id,
            slot_id,
            expected_generation: 0,
            reopen_required: false,
        })
    }

    /// 打开已有新格式槽位，校验并恢复到全新候选 `App` 后绑定写入权。
    ///
    /// 槽位目录必须已存在；读取、模块校验、候选恢复或宿主检查失败时，原磁盘代次与
    /// 调用方活世界都不变，候选 `App` 被整体丢弃。成功时句柄预期代次等于已加载代次。
    pub fn open(
        root: impl Into<PathBuf>,
        candidate: App,
    ) -> Result<(App, DynamicWorld, Self), SurvivalSlotError> {
        validate_writable_world(candidate.world())?;
        if candidate.world().contains_resource::<SurvivalSlotBinding>() {
            return Err(SurvivalSlotError::WorldAlreadyBound);
        }
        let root = root.into();
        let store = match SnapshotSlotStore::open_existing(&root)? {
            Some(store) => store,
            None if root.exists() => return Err(SurvivalSlotError::NoSave),
            None => return Err(SurvivalSlotError::SlotMissing),
        };
        let loaded = store.read_current()?.ok_or(SurvivalSlotError::NoSave)?;
        let registry = registry_from_world(candidate.world());
        let owned = recompose(&loaded.snapshot, &registry)?;
        let (mut app, dynamic) = checkpoint::restore(&owned.snapshot, candidate)?;
        restore_components(app.world_mut(), &owned.ownership)?;
        let world_id = app.world().id();
        let slot_id = next_slot_id();
        app.world_mut().insert_resource(SurvivalSlotBinding {
            world_id,
            slot_id,
            expected_generation: loaded.generation,
        });
        Ok((
            app,
            dynamic,
            Self {
                store,
                world_id,
                slot_id,
                expected_generation: loaded.generation,
                reopen_required: false,
            },
        ))
    }

    /// 槽位目录。
    #[must_use]
    pub fn root(&self) -> &Path {
        self.store.root()
    }

    /// 本句柄下一次写入所期望的槽位代次。
    #[must_use]
    pub fn expected_generation(&self) -> u64 {
        self.expected_generation
    }

    /// 上次清单已发布但目录同步失败，本句柄必须丢弃并重新打开槽位。
    #[must_use]
    pub fn requires_reopen(&self) -> bool {
        self.reopen_required
    }

    fn ensure_bound(&self, world: &World) -> Result<(), SurvivalSlotError> {
        let Some(binding) = world.get_resource::<SurvivalSlotBinding>() else {
            return Err(SurvivalSlotError::NotBoundToWorld);
        };
        if world.id() != self.world_id || binding.world_id != self.world_id {
            return Err(SurvivalSlotError::NotBoundToWorld);
        }
        if binding.slot_id != self.slot_id {
            return Err(SurvivalSlotError::ForeignSlot);
        }
        Ok(())
    }

    /// 从此绑定 `World` 捕获完整生存检查点并写入下一代槽位。
    ///
    /// 写入前依次检查 World 绑定、权威角色、旧运行时混用、故障和磁盘实际代次。
    /// 捕获或写盘失败时不会修改活 World、句柄/World 预期代次或已有清单；只有成功
    /// 后才把两侧预期代次推进到新槽位代次（可能跳过遗留孤儿数据号）。
    pub fn save(&mut self, world: &mut World) -> Result<SlotInfo, SurvivalSlotError> {
        if self.reopen_required {
            return Err(SurvivalSlotError::ReopenRequired);
        }
        self.ensure_bound(world)?;
        validate_writable_world(world)?;
        let (binding_generation, binding_slot) = {
            let binding = world
                .get_resource::<SurvivalSlotBinding>()
                .expect("binding checked above");
            (binding.expected_generation, binding.slot_id)
        };
        if binding_slot != self.slot_id {
            return Err(SurvivalSlotError::ForeignSlot);
        }
        if binding_generation != self.expected_generation {
            return Err(SurvivalSlotError::BindingGenerationMismatch {
                expected: self.expected_generation,
                bound: binding_generation,
            });
        }
        let actual = self.store.info()?.map_or(0, |info| info.generation);
        if actual != self.expected_generation {
            return Err(SurvivalSlotError::StaleGeneration {
                expected: self.expected_generation,
                actual,
            });
        }
        let snapshot = checkpoint::capture(world)?;
        let registry = registry_from_world(world);
        let ownership = ownership_from_world(world, &snapshot)?;
        let owned = OwnedSnapshot {
            snapshot,
            ownership,
        };
        let stored = owned.stored(&registry)?;
        let result = self.store.write(self.expected_generation, &stored);
        let info = self.record_write_result(result)?;
        self.expected_generation = info.generation;
        world
            .get_resource_mut::<SurvivalSlotBinding>()
            .expect("binding checked above")
            .expected_generation = info.generation;
        Ok(info)
    }

    fn record_write_result(
        &mut self,
        result: Result<SlotInfo, SlotError>,
    ) -> Result<SlotInfo, SurvivalSlotError> {
        match result {
            Ok(info) => Ok(info),
            Err(error @ SlotError::PublishedSyncFailed(_)) => {
                self.reopen_required = true;
                Err(SurvivalSlotError::Slot(error))
            }
            Err(error) => Err(SurvivalSlotError::Slot(error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use bevy::prelude::*;
    use game_engine::actor::{ActorInstance, ActorRuntime};
    use game_engine::body_key::BodyKey;
    use game_engine::identity::{StableEntityId, StableIdAllocator};
    use game_engine::input::control::{ControlledBy, InputSourceId, LocalPlayer};
    use game_engine::input::snapshot::PlayerInput;
    use game_engine::math::FixedPoint;
    use game_engine::save::{SaveConfig, SaveStore};
    use game_engine::simulation::runtime::CheckpointError as EngineCheckpointError;
    use game_engine::simulation::{state as sim_state, Budget};
    use game_engine::snapshot::{
        EntitySnapshot, GlobalSnapshot, OwnershipRegistry, SaveOwnership, SnapshotSlotStore,
    };
    use game_engine::voxel::VoxVolume;

    use super::*;
    use crate::actor::{archetype_for_player, attach_actor};
    use crate::gameplay::death::{Deaths, PendingDespawn};
    use crate::gameplay::survival::Hunger;
    use crate::gameplay::{DeathPlugin, Facing, GameplayPlugin, Velocity};
    use crate::presentation::{RenderGroupBody, VoxChunkGroupRaw};
    use crate::privacy::ExactHealth;
    use crate::simulation_rules::{compile_survival_simulation, CompiledSurvivalHost};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempSlot(PathBuf);

    impl Drop for TempSlot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn temp_root(tag: &str) -> TempSlot {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        TempSlot(std::env::temp_dir().join(format!(
            "voxeldustry-survival-slot-{tag}-{}-{nanos}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        )))
    }

    fn expect_err<T, E>(result: Result<T, E>, what: &str) -> E {
        match result {
            Ok(_) => panic!("{what} 应当失败"),
            Err(error) => error,
        }
    }

    fn candidate_host() -> App {
        candidate_host_with_budget(None)
    }

    fn candidate_host_with_budget(budget: Option<Budget>) -> App {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        let host = match budget {
            Some(budget) => {
                CompiledSurvivalHost::new(compile_survival_simulation().unwrap(), budget)
            }
            None => CompiledSurvivalHost::builtin().unwrap(),
        };
        app.insert_resource(host);
        app.add_plugins((GameplayPlugin, DeathPlugin));
        app
    }

    fn live_host(budget: Option<Budget>) -> App {
        let mut app = candidate_host_with_budget(budget);
        app.finish();
        app.cleanup();
        app.world_mut().init_resource::<StableIdAllocator>();
        app.world_mut()
            .resource_mut::<StableIdAllocator>()
            .restore(1000);
        app
    }

    fn step(app: &mut App) {
        app.world_mut().run_schedule(FixedUpdate);
    }

    fn entity_by_id(world: &mut World, id: u64) -> Option<Entity> {
        world
            .query::<(Entity, &StableEntityId)>()
            .iter(world)
            .find_map(|(entity, stable)| (stable.0 == id).then_some(entity))
    }

    fn spawn_actor_player(
        app: &mut App,
        id: u64,
        health: i32,
        max_health: i32,
        hunger: i32,
    ) -> Entity {
        let entity = app
            .world_mut()
            .spawn((
                StableEntityId(id),
                ExactHealth {
                    current: health,
                    max: max_health,
                },
                Hunger::new(hunger, 10).expect("合法饥饿值"),
                Transform::from_xyz(1.5, 2.5, 3.5),
                Velocity {
                    linear: Vec3::new(0.5, -0.25, 1.0),
                },
                Facing {
                    yaw: 0.25,
                    pitch: -0.5,
                },
                LocalPlayer,
                ControlledBy {
                    source: InputSourceId(3),
                },
                PlayerInput::NONE,
            ))
            .id();
        let archetype = archetype_for_player(app.world().resource::<ActorRuntime>());
        attach_actor(app.world_mut(), entity, archetype).expect("挂载真实 Actor");
        entity
    }

    fn partition_config() -> SurvivalPartitionConfig {
        let mut config = SurvivalPartitionConfig::new();
        config.register_partition("region", "north", 4).unwrap();
        config.register_partition("region", "south", 4).unwrap();
        config
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct WorldView {
        tick: u64,
        entity_alive: bool,
        health: Option<(i32, i32)>,
        hunger: Option<(i32, i32)>,
        deaths: u32,
        pending: bool,
        actor_present: bool,
    }

    fn world_view(app: &mut App) -> WorldView {
        let world = app.world_mut();
        let entity = entity_by_id(world, 42);
        let health = entity
            .and_then(|entity| world.get::<ExactHealth>(entity))
            .map(|health| (health.current, health.max));
        let hunger = entity
            .and_then(|entity| world.get::<Hunger>(entity))
            .map(|hunger| (hunger.current(), hunger.max()));
        let pending = entity.is_some_and(|entity| world.get::<PendingDespawn>(entity).is_some());
        let actor_present =
            entity.is_some_and(|entity| world.get::<ActorInstance>(entity).is_some());
        WorldView {
            tick: sim_state(world).expect("新版模拟状态").tick(),
            entity_alive: entity.is_some(),
            health,
            hunger,
            deaths: world.resource::<Deaths>().count,
            pending,
            actor_present,
        }
    }

    fn disk_files(root: &Path) -> BTreeMap<String, Vec<u8>> {
        let mut files = BTreeMap::new();
        for entry in fs::read_dir(root).expect("读取槽位目录") {
            let path = entry.expect("读取槽位项").path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if name == "slot.marker" || name == "manifest.bin" || name.starts_with("data-") {
                files.insert(name.to_owned(), fs::read(&path).expect("读取槽位文件"));
            }
        }
        files
    }

    fn data_file(root: &Path) -> PathBuf {
        let mut names: Vec<PathBuf> = fs::read_dir(root)
            .expect("读取槽位目录")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("data-"))
            })
            .collect();
        names.sort();
        assert_eq!(names.len(), 1, "测试槽位应只有一个数据代次");
        names.remove(0)
    }

    #[test]
    fn death_boundary_saves_reopen_match_uninterrupted_path() {
        let mut baseline = live_host(None);
        spawn_actor_player(&mut baseline, 42, 1, 10, 0);
        let mut baseline_views = BTreeMap::new();
        for tick in 1..=65 {
            step(&mut baseline);
            baseline_views.insert(tick, world_view(&mut baseline));
        }
        assert_eq!(baseline_views[&60].health, Some((1, 10)));
        assert!(!baseline_views[&60].pending);
        assert_eq!(baseline_views[&60].deaths, 0);
        assert_eq!(baseline_views[&61].health, Some((0, 10)));
        assert!(baseline_views[&61].pending);
        assert!(baseline_views[&61].actor_present);
        assert_eq!(baseline_views[&61].deaths, 0);
        assert!(!baseline_views[&62].entity_alive);
        assert_eq!(baseline_views[&62].deaths, 1);

        for save_tick in [60u64, 61, 62] {
            let temp = temp_root(&format!("death-{save_tick}"));
            let root = temp.0.clone();
            let mut live = live_host(None);
            spawn_actor_player(&mut live, 42, 1, 10, 0);
            for _ in 1..=save_tick {
                step(&mut live);
            }
            assert_eq!(world_view(&mut live), baseline_views[&save_tick]);

            let mut slot = SurvivalSlot::create(&root, live.world_mut()).unwrap();
            let info = slot.save(live.world_mut()).unwrap();
            assert_eq!(info.generation, 1);
            assert_eq!(info.previous_generation, None);
            assert!(root.join("slot.marker").exists());
            assert!(root.join("manifest.bin").exists());
            let stored = SnapshotSlotStore::open(&root)
                .unwrap()
                .read_current()
                .unwrap()
                .unwrap();
            assert_eq!(stored.generation, 1);
            assert_eq!(stored.snapshot.tick, save_tick);
            assert_eq!(slot.expected_generation(), 1);

            drop(slot);
            drop(live);

            let (mut reopened, _dynamic, reopened_slot) =
                SurvivalSlot::open(&root, candidate_host()).unwrap();
            assert_eq!(reopened_slot.expected_generation(), 1);
            assert_eq!(world_view(&mut reopened), baseline_views[&save_tick]);
            for tick in (save_tick + 1)..=65 {
                step(&mut reopened);
                assert_eq!(
                    world_view(&mut reopened),
                    baseline_views[&tick],
                    "save_tick={save_tick}, tick={tick}"
                );
            }
        }
    }

    #[test]
    fn save_refuses_unbound_replica_readonly_and_old_runtime_without_changes() {
        let temp = temp_root("refusals");
        let root = temp.0.clone();
        let mut live = live_host(None);
        spawn_actor_player(&mut live, 42, 10, 10, 5);
        step(&mut live);
        let mut slot = SurvivalSlot::create(&root, live.world_mut()).unwrap();
        assert_eq!(slot.save(live.world_mut()).unwrap().generation, 1);
        let disk_before = disk_files(&root);

        let mut other = live_host(None);
        spawn_actor_player(&mut other, 42, 9, 10, 4);
        step(&mut other);
        let other_before = world_view(&mut other);
        let error = slot.save(other.world_mut()).unwrap_err();
        assert!(matches!(error, SurvivalSlotError::NotBoundToWorld));
        assert_eq!(world_view(&mut other), other_before);
        assert_eq!(slot.expected_generation(), 1);
        assert_eq!(disk_files(&root), disk_before);

        live.world_mut().insert_resource(ReadOnlySession);
        let before = world_view(&mut live);
        let error = slot.save(live.world_mut()).unwrap_err();
        assert!(matches!(error, SurvivalSlotError::ReadOnlyWorld));
        assert_eq!(world_view(&mut live), before);
        assert_eq!(slot.expected_generation(), 1);
        assert_eq!(disk_files(&root), disk_before);
        live.world_mut().remove_resource::<ReadOnlySession>();

        live.world_mut().insert_resource(SimulationRole::ReadOnly);
        let error = slot.save(live.world_mut()).unwrap_err();
        assert!(matches!(error, SurvivalSlotError::ReadOnlyWorld));
        assert_eq!(slot.expected_generation(), 1);
        assert_eq!(disk_files(&root), disk_before);
        live.world_mut().remove_resource::<SimulationRole>();

        live.world_mut()
            .insert_resource(SimulationRole::ClientReplica);
        let error = slot.save(live.world_mut()).unwrap_err();
        assert!(matches!(error, SurvivalSlotError::ReplicaWorld));
        assert_eq!(slot.expected_generation(), 1);
        assert_eq!(disk_files(&root), disk_before);
        live.world_mut().remove_resource::<SimulationRole>();

        live.world_mut().insert_resource(RuleTick::default());
        let before = world_view(&mut live);
        let error = slot.save(live.world_mut()).unwrap_err();
        assert!(matches!(error, SurvivalSlotError::OldRuntimeMix));
        assert_eq!(world_view(&mut live), before);
        assert_eq!(slot.expected_generation(), 1);
        assert_eq!(disk_files(&root), disk_before);
        live.world_mut().remove_resource::<RuleTick>();

        let second = slot.save(live.world_mut()).unwrap();
        assert_eq!(second.generation, 2);
        assert_eq!(second.previous_generation, Some(1));
        assert_eq!(slot.expected_generation(), 2);

        // 即使把绑定资源搬到另一个 World，WorldId 仍不匹配，写入权不可复制。
        let binding = live
            .world_mut()
            .remove_resource::<SurvivalSlotBinding>()
            .expect("已绑定槽位应存在绑定资源");
        let mut stolen_world = live_host(None);
        spawn_actor_player(&mut stolen_world, 42, 8, 10, 5);
        step(&mut stolen_world);
        stolen_world.world_mut().insert_resource(binding);
        let stolen_before = world_view(&mut stolen_world);
        let disk_before = disk_files(&root);
        let error = slot.save(stolen_world.world_mut()).unwrap_err();
        assert!(matches!(error, SurvivalSlotError::NotBoundToWorld));
        assert_eq!(world_view(&mut stolen_world), stolen_before);
        assert_eq!(slot.expected_generation(), 2);
        assert_eq!(disk_files(&root), disk_before);
    }

    #[test]
    fn faulted_world_cannot_save_or_advance_generation() {
        let temp = temp_root("fault");
        let root = temp.0.clone();
        let mut app = live_host(Some(Budget::new(usize::MAX, usize::MAX, 0)));
        spawn_actor_player(&mut app, 42, 1, 10, 0);
        let mut slot = SurvivalSlot::create(&root, app.world_mut()).unwrap();
        for _ in 1..=60 {
            step(&mut app);
        }
        assert!(sim_state(app.world()).unwrap().fault().is_none());
        step(&mut app);
        let state = sim_state(app.world()).unwrap();
        assert!(state.fault().is_some());
        assert_eq!(state.tick(), 60);

        let before = world_view(&mut app);
        let disk_before = disk_files(&root);
        let error = slot.save(app.world_mut()).unwrap_err();
        assert!(matches!(error, SurvivalSlotError::FaultedWorld));
        assert_eq!(world_view(&mut app), before);
        assert_eq!(slot.expected_generation(), 0);
        assert_eq!(disk_files(&root), disk_before);
        assert!(!root.join("manifest.bin").exists());
    }

    #[test]
    fn stale_generation_existing_save_and_missing_slot_are_rejected() {
        let temp = temp_root("stale");
        let root = temp.0.clone();
        let mut live = live_host(None);
        spawn_actor_player(&mut live, 42, 10, 10, 5);
        step(&mut live);
        let mut first = SurvivalSlot::create(&root, live.world_mut()).unwrap();
        assert_eq!(first.save(live.world_mut()).unwrap().generation, 1);

        let (mut restored, _dynamic, mut stale) =
            SurvivalSlot::open(&root, candidate_host()).unwrap();
        assert_eq!(stale.expected_generation(), 1);
        step(&mut live);
        let newest = first.save(live.world_mut()).unwrap();
        assert_eq!(newest.generation, 2);
        assert_eq!(newest.previous_generation, Some(1));

        let restored_before = world_view(&mut restored);
        let disk_before = disk_files(&root);
        let error = stale.save(restored.world_mut()).unwrap_err();
        assert!(matches!(
            error,
            SurvivalSlotError::StaleGeneration {
                expected: 1,
                actual: 2
            }
        ));
        assert_eq!(stale.expected_generation(), 1);
        assert_eq!(first.expected_generation(), 2);
        assert_eq!(world_view(&mut restored), restored_before);
        assert_eq!(disk_files(&root), disk_before);

        let mut overwrite = live_host(None);
        spawn_actor_player(&mut overwrite, 42, 7, 10, 5);
        step(&mut overwrite);
        let overwrite_before = world_view(&mut overwrite);
        let error = expect_err(
            SurvivalSlot::create(&root, overwrite.world_mut()),
            "不得未加载覆盖已有槽位",
        );
        assert!(matches!(error, SurvivalSlotError::SlotExists));
        assert_eq!(world_view(&mut overwrite), overwrite_before);
        assert!(!overwrite.world().contains_resource::<SurvivalSlotBinding>());
        assert_eq!(disk_files(&root), disk_before);

        let missing = temp_root("missing");
        let missing_root = missing.0.clone();
        let error = expect_err(
            SurvivalSlot::open(&missing_root, candidate_host()),
            "缺失槽位不得打开",
        );
        assert!(matches!(error, SurvivalSlotError::SlotMissing));
        assert!(!missing_root.exists());
    }

    #[test]
    fn corruption_and_failed_candidate_preserve_disk_world_and_generation() {
        let temp = temp_root("corrupt");
        let root = temp.0.clone();
        let mut live = live_host(None);
        spawn_actor_player(&mut live, 42, 10, 10, 5);
        step(&mut live);
        let mut slot = SurvivalSlot::create(&root, live.world_mut()).unwrap();
        assert_eq!(slot.save(live.world_mut()).unwrap().generation, 1);
        let disk_before = disk_files(&root);
        let live_before = world_view(&mut live);

        let mut dynamic_candidate = App::new();
        dynamic_candidate.add_plugins(MinimalPlugins);
        dynamic_candidate.insert_resource(CompiledSurvivalHost::dynamic_builtin().unwrap());
        dynamic_candidate.add_plugins((GameplayPlugin, DeathPlugin));
        let error = expect_err(
            SurvivalSlot::open(&root, dynamic_candidate),
            "不同定义的候选必须恢复失败",
        );
        assert!(matches!(
            error,
            SurvivalSlotError::Checkpoint(CheckpointError::Engine(
                EngineCheckpointError::DefinitionMismatch
            ))
        ));
        assert_eq!(world_view(&mut live), live_before);
        assert_eq!(slot.expected_generation(), 1);
        assert_eq!(disk_files(&root), disk_before);

        let mut old_candidate = candidate_host();
        old_candidate
            .world_mut()
            .insert_resource(RuleFault(Some("old runtime".into())));
        let error = expect_err(
            SurvivalSlot::open(&root, old_candidate),
            "混入旧运行时的候选必须拒绝",
        );
        assert!(matches!(error, SurvivalSlotError::OldRuntimeMix));
        assert_eq!(world_view(&mut live), live_before);
        assert_eq!(slot.expected_generation(), 1);
        assert_eq!(disk_files(&root), disk_before);

        let data_path = data_file(&root);
        let mut corrupted = fs::read(&data_path).unwrap();
        let middle = corrupted.len() / 2;
        corrupted[middle] ^= 0x5A;
        fs::write(&data_path, &corrupted).unwrap();
        let manifest_after_corruption = fs::read(root.join("manifest.bin")).unwrap();
        let live_before = world_view(&mut live);
        let error = slot.save(live.world_mut()).unwrap_err();
        assert!(
            matches!(error, SurvivalSlotError::Slot(SlotError::Corrupt(_))),
            "{error:?}"
        );
        assert_eq!(world_view(&mut live), live_before);
        assert_eq!(slot.expected_generation(), 1);
        assert_eq!(fs::read(&data_path).unwrap(), corrupted);
        assert_eq!(
            fs::read(root.join("manifest.bin")).unwrap(),
            manifest_after_corruption
        );

        let error = expect_err(
            SurvivalSlot::open(&root, candidate_host()),
            "损坏的当前代数据必须拒绝打开",
        );
        assert!(
            matches!(error, SurvivalSlotError::Slot(SlotError::Corrupt(_))),
            "{error:?}"
        );
        assert_eq!(fs::read(&data_path).unwrap(), corrupted);
        assert_eq!(
            fs::read(root.join("manifest.bin")).unwrap(),
            manifest_after_corruption
        );

        let mut overwrite = live_host(None);
        spawn_actor_player(&mut overwrite, 42, 3, 10, 5);
        step(&mut overwrite);
        let overwrite_before = world_view(&mut overwrite);
        let error = expect_err(
            SurvivalSlot::create(&root, overwrite.world_mut()),
            "损坏的已有槽位不得被创建覆盖",
        );
        assert!(matches!(error, SurvivalSlotError::SlotExists));
        assert_eq!(world_view(&mut overwrite), overwrite_before);
        assert_eq!(fs::read(&data_path).unwrap(), corrupted);
        assert_eq!(
            fs::read(root.join("manifest.bin")).unwrap(),
            manifest_after_corruption
        );

        let bad_manifest_temp = temp_root("bad-manifest");
        let bad_root = bad_manifest_temp.0.clone();
        let mut manifest_live = live_host(None);
        spawn_actor_player(&mut manifest_live, 42, 10, 10, 5);
        step(&mut manifest_live);
        let mut manifest_slot = SurvivalSlot::create(&bad_root, manifest_live.world_mut()).unwrap();
        assert_eq!(
            manifest_slot
                .save(manifest_live.world_mut())
                .unwrap()
                .generation,
            1
        );
        fs::write(bad_root.join("manifest.bin"), b"broken-manifest").unwrap();
        let broken = fs::read(bad_root.join("manifest.bin")).unwrap();
        let manifest_live_before = world_view(&mut manifest_live);
        let error = manifest_slot.save(manifest_live.world_mut()).unwrap_err();
        assert!(
            matches!(error, SurvivalSlotError::Slot(SlotError::Corrupt(_))),
            "{error:?}"
        );
        assert_eq!(world_view(&mut manifest_live), manifest_live_before);
        assert_eq!(manifest_slot.expected_generation(), 1);
        assert_eq!(fs::read(bad_root.join("manifest.bin")).unwrap(), broken);
        assert!(matches!(
            expect_err(
                SurvivalSlot::open(&bad_root, candidate_host()),
                "损坏清单必须拒绝打开",
            ),
            SurvivalSlotError::Slot(SlotError::Corrupt(_))
        ));
        assert_eq!(fs::read(bad_root.join("manifest.bin")).unwrap(), broken);
    }

    #[test]
    fn missing_host_or_simulation_state_is_rejected_before_disk_touch() {
        let temp = temp_root("no-host");
        let root = temp.0.clone();
        let mut bare = World::new();
        let error = expect_err(
            SurvivalSlot::create(&root, &mut bare),
            "未安装新版生存宿主的 World 不得创建槽位",
        );
        assert!(matches!(error, SurvivalSlotError::NotSurvivalHost));
        assert!(!root.exists());
        assert!(!bare.contains_resource::<SurvivalSlotBinding>());

        let mut host_only = App::new();
        host_only.insert_resource(CompiledSurvivalHost::builtin().unwrap());
        let error = expect_err(
            SurvivalSlot::create(&root, host_only.world_mut()),
            "缺少 SimulationState 的 World 不得创建槽位",
        );
        assert!(matches!(error, SurvivalSlotError::NotSurvivalHost));
        assert!(!root.exists());
        assert!(!host_only.world().contains_resource::<SurvivalSlotBinding>());

        let valid_temp = temp_root("no-host-open");
        let valid_root = valid_temp.0.clone();
        let mut live = live_host(None);
        spawn_actor_player(&mut live, 42, 10, 10, 5);
        step(&mut live);
        let mut slot = SurvivalSlot::create(&valid_root, live.world_mut()).unwrap();
        assert_eq!(slot.save(live.world_mut()).unwrap().generation, 1);
        let disk_before = disk_files(&valid_root);
        let mut bare_candidate = App::new();
        bare_candidate.add_plugins(MinimalPlugins);
        let error = expect_err(
            SurvivalSlot::open(&valid_root, bare_candidate),
            "未安装新版生存宿主的候选不得打开槽位",
        );
        assert!(matches!(error, SurvivalSlotError::NotSurvivalHost));
        assert_eq!(slot.expected_generation(), 1);
        assert_eq!(disk_files(&valid_root), disk_before);
    }

    #[test]
    fn published_sync_failure_requires_reopen_before_any_further_write() {
        let temp = temp_root("published-sync");
        let root = temp.0.clone();
        let mut live = live_host(None);
        spawn_actor_player(&mut live, 42, 10, 10, 5);
        step(&mut live);
        let mut slot = SurvivalSlot::create(&root, live.world_mut()).unwrap();
        assert_eq!(slot.save(live.world_mut()).unwrap().generation, 1);
        assert!(!slot.requires_reopen());

        let before = world_view(&mut live);
        let disk_before = disk_files(&root);
        let error = slot
            .record_write_result(Err(SlotError::PublishedSyncFailed(std::io::Error::other(
                "injected directory sync failure",
            ))))
            .unwrap_err();
        assert!(matches!(
            error,
            SurvivalSlotError::Slot(SlotError::PublishedSyncFailed(_))
        ));
        assert!(error.to_string().contains("重新打开"));
        assert!(slot.requires_reopen());
        assert_eq!(slot.expected_generation(), 1);

        let error = slot.save(live.world_mut()).unwrap_err();
        assert!(matches!(error, SurvivalSlotError::ReopenRequired));
        assert!(error.to_string().contains("重新打开"));
        assert_eq!(slot.expected_generation(), 1);
        assert_eq!(world_view(&mut live), before);
        assert_eq!(disk_files(&root), disk_before);

        let (mut reopened, _dynamic, mut reopened_slot) =
            SurvivalSlot::open(&root, candidate_host()).unwrap();
        assert!(!reopened_slot.requires_reopen());
        assert_eq!(reopened_slot.expected_generation(), 1);
        assert_eq!(
            reopened_slot.save(reopened.world_mut()).unwrap().generation,
            2
        );
    }

    #[test]
    fn partitioned_entity_moves_between_partitions_and_resumes_after_reopen() {
        let mut baseline = live_host(None);
        spawn_actor_player(&mut baseline, 42, 1, 10, 0);
        let mut baseline_views = BTreeMap::new();
        for tick in 1..=65 {
            step(&mut baseline);
            baseline_views.insert(tick, world_view(&mut baseline));
        }

        let temp = temp_root("partition-move");
        let root = temp.0.clone();
        let config = partition_config();
        let mut live = live_host(None);
        live.world_mut().insert_resource(config.clone());
        let entity = spawn_actor_player(&mut live, 42, 1, 10, 0);
        live.world_mut()
            .entity_mut(entity)
            .insert(SurvivalSaveOwnership::partition("region", "north"));
        for _ in 1..=30 {
            step(&mut live);
        }
        assert_eq!(world_view(&mut live), baseline_views[&30]);

        let mut slot = SurvivalSlot::create(&root, live.world_mut()).unwrap();
        assert_eq!(slot.save(live.world_mut()).unwrap().generation, 1);
        let stored = SnapshotSlotStore::open(&root)
            .unwrap()
            .read_current()
            .unwrap()
            .unwrap();
        let owned = recompose(&stored.snapshot, config.registry()).unwrap();
        assert_eq!(
            owned.ownership.get(&StableEntityId(42)),
            Some(&SaveOwnership::partition("region", "north"))
        );
        assert!(
            stored.snapshot.entities.is_empty(),
            "分区实体不得写入常驻顶层"
        );
        assert_eq!(
            stored
                .snapshot
                .modules
                .iter()
                .filter(|module| module.id.starts_with("snapshot:ownership_"))
                .count(),
            1
        );

        live.world_mut()
            .entity_mut(entity)
            .insert(SurvivalSaveOwnership::partition("region", "south"));
        step(&mut live);
        assert_eq!(world_view(&mut live), baseline_views[&31]);
        let info = slot.save(live.world_mut()).unwrap();
        assert_eq!(info.generation, 2);
        assert_eq!(info.previous_generation, Some(1));

        let stored = SnapshotSlotStore::open(&root)
            .unwrap()
            .read_current()
            .unwrap()
            .unwrap();
        let owned = recompose(&stored.snapshot, config.registry()).unwrap();
        assert_eq!(
            owned.ownership.get(&StableEntityId(42)),
            Some(&SaveOwnership::partition("region", "south"))
        );
        assert!(stored.snapshot.entities.is_empty());
        assert_eq!(
            stored
                .snapshot
                .modules
                .iter()
                .filter(|module| module.id.starts_with("snapshot:ownership_"))
                .count(),
            1,
            "同代分解必须删除旧北区段"
        );
        let mut only_north = OwnershipRegistry::new();
        only_north.register_partition("region", "north", 4).unwrap();
        assert!(matches!(
            recompose(&stored.snapshot, &only_north),
            Err(OwnershipError::UnknownPartition { provider, key })
                if provider == "region" && key == "south"
        ));

        drop(slot);
        drop(live);

        let mut candidate = candidate_host();
        candidate.insert_resource(config);
        let (mut reopened, _dynamic, reopened_slot) = SurvivalSlot::open(&root, candidate).unwrap();
        assert_eq!(reopened_slot.expected_generation(), 2);
        let restored = entity_by_id(reopened.world_mut(), 42).expect("恢复稳定实体");
        assert_eq!(
            reopened.world().get::<SurvivalSaveOwnership>(restored),
            Some(&SurvivalSaveOwnership::partition("region", "south"))
        );
        assert_eq!(world_view(&mut reopened), baseline_views[&31]);
        for tick in 32..=65 {
            step(&mut reopened);
            assert_eq!(
                world_view(&mut reopened),
                baseline_views[&tick],
                "tick={tick}"
            );
        }
    }

    #[test]
    fn missing_unknown_or_corrupt_partition_config_fails_without_overwrite() {
        assert!(matches!(
            SurvivalPartitionConfig::new().register_partition("", "north", 1),
            Err(OwnershipError::InvalidLabel("provider"))
        ));
        assert!(matches!(
            SurvivalPartitionConfig::new().register_partition("region", "bad\nkey", 1),
            Err(OwnershipError::InvalidLabel("key"))
        ));
        let mut duplicate = SurvivalPartitionConfig::new();
        duplicate.register_partition("region", "north", 1).unwrap();
        assert!(matches!(
            duplicate.register_partition("region", "north", 1),
            Err(OwnershipError::DuplicatePartitionRegistration { .. })
        ));

        let temp = temp_root("partition-config");
        let root = temp.0.clone();
        let config = partition_config();
        let mut live = live_host(None);
        live.world_mut().insert_resource(config.clone());
        let entity = spawn_actor_player(&mut live, 42, 10, 10, 5);
        live.world_mut()
            .entity_mut(entity)
            .insert(SurvivalSaveOwnership::partition("region", "north"));
        step(&mut live);
        let mut slot = SurvivalSlot::create(&root, live.world_mut()).unwrap();
        assert_eq!(slot.save(live.world_mut()).unwrap().generation, 1);
        let disk_before = disk_files(&root);

        let error = expect_err(
            SurvivalSlot::open(&root, candidate_host()),
            "缺少分区配置的候选不得打开",
        );
        assert!(matches!(
            error,
            SurvivalSlotError::Ownership(OwnershipError::UnknownPartition { provider, key })
                if provider == "region" && key == "north"
        ));
        assert_eq!(disk_files(&root), disk_before);

        let mut only_south = SurvivalPartitionConfig::new();
        only_south.register_partition("region", "south", 4).unwrap();
        let mut candidate = candidate_host();
        candidate.insert_resource(only_south);
        let error = expect_err(
            SurvivalSlot::open(&root, candidate),
            "候选配置缺少分区时不得打开",
        );
        assert!(matches!(
            error,
            SurvivalSlotError::Ownership(OwnershipError::UnknownPartition { provider, key })
                if provider == "region" && key == "north"
        ));
        assert_eq!(disk_files(&root), disk_before);

        let removed = live
            .world_mut()
            .remove_resource::<SurvivalPartitionConfig>()
            .unwrap();
        let live_before = world_view(&mut live);
        let error = slot.save(live.world_mut()).unwrap_err();
        assert!(matches!(
            error,
            SurvivalSlotError::Ownership(OwnershipError::UnknownPartition { provider, key })
                if provider == "region" && key == "north"
        ));
        assert_eq!(world_view(&mut live), live_before);
        assert_eq!(slot.expected_generation(), 1);
        assert_eq!(disk_files(&root), disk_before);
        live.world_mut().insert_resource(removed);

        let stored = SnapshotSlotStore::open(&root)
            .unwrap()
            .read_current()
            .unwrap()
            .unwrap();
        let mut broken = stored.snapshot.clone();
        let module = broken
            .modules
            .iter_mut()
            .find(|module| module.id.starts_with("snapshot:ownership_"))
            .expect("已保存分区归属模块");
        module.payload[0] ^= 0xFF;
        broken.validate().unwrap();
        let bad_temp = temp_root("bad-partition");
        let bad_root = bad_temp.0.clone();
        SnapshotSlotStore::open(&bad_root)
            .unwrap()
            .write(0, &broken)
            .unwrap();
        let bad_before = disk_files(&bad_root);
        let mut bad_candidate = candidate_host();
        bad_candidate.insert_resource(config);
        let error = expect_err(
            SurvivalSlot::open(&bad_root, bad_candidate),
            "损坏的分区段不得打开",
        );
        assert!(matches!(
            error,
            SurvivalSlotError::Ownership(OwnershipError::CorruptModule(_))
        ));
        assert_eq!(disk_files(&bad_root), bad_before);

        let mut overwrite = live_host(None);
        spawn_actor_player(&mut overwrite, 42, 3, 10, 5);
        step(&mut overwrite);
        let overwrite_before = world_view(&mut overwrite);
        let error = expect_err(
            SurvivalSlot::create(&bad_root, overwrite.world_mut()),
            "损坏的已有槽位不得覆盖",
        );
        assert!(matches!(error, SurvivalSlotError::SlotExists));
        assert_eq!(world_view(&mut overwrite), overwrite_before);
        assert_eq!(disk_files(&bad_root), bad_before);
    }

    #[test]
    fn host_participant_transient_is_rejected_but_plain_transient_is_dropped() {
        let temp = temp_root("transient");
        let root = temp.0.clone();
        let mut config = SurvivalPartitionConfig::new().with_budgets(16, 16, 4);
        config.register_partition("region", "north", 4).unwrap();
        let mut live = live_host(None);
        live.world_mut().insert_resource(config.clone());
        let entity = spawn_actor_player(&mut live, 42, 10, 10, 5);
        live.world_mut()
            .entity_mut(entity)
            .insert(SurvivalSaveOwnership::transient());
        step(&mut live);
        let mut slot = SurvivalSlot::create(&root, live.world_mut()).unwrap();
        let before = world_view(&mut live);
        let error = slot.save(live.world_mut()).unwrap_err();
        assert!(matches!(
            error,
            SurvivalSlotError::Ownership(OwnershipError::TransientAffectsSimulation(
                StableEntityId(42)
            ))
        ));
        assert_eq!(world_view(&mut live), before);
        assert_eq!(slot.expected_generation(), 0);
        assert!(!root.join("manifest.bin").exists());

        live.world_mut()
            .entity_mut(entity)
            .remove::<SurvivalSaveOwnership>();
        let _plain = live
            .world_mut()
            .spawn((StableEntityId(99), SurvivalSaveOwnership::transient()))
            .id();
        assert_eq!(slot.save(live.world_mut()).unwrap().generation, 1);
        let stored = SnapshotSlotStore::open(&root)
            .unwrap()
            .read_current()
            .unwrap()
            .unwrap();
        let owned = recompose(&stored.snapshot, config.registry()).unwrap();
        assert_eq!(
            owned.ownership.get(&StableEntityId(42)),
            Some(&SaveOwnership::Global)
        );
        assert!(!owned.ownership.contains_key(&StableEntityId(99)));
        assert!(stored
            .snapshot
            .entities
            .iter()
            .all(|item| item.id != StableEntityId(99)));
    }

    #[test]
    fn legacy_rule_session_and_save_store_are_rejected_before_slot_creation_or_open() {
        let valid_temp = temp_root("legacy-valid");
        let valid_root = valid_temp.0.clone();
        let mut live = live_host(None);
        spawn_actor_player(&mut live, 42, 10, 10, 5);
        step(&mut live);
        let mut slot = SurvivalSlot::create(&valid_root, live.world_mut()).unwrap();
        assert_eq!(slot.save(live.world_mut()).unwrap().generation, 1);
        let disk_before = disk_files(&valid_root);

        let store_root = temp_root("legacy-store");

        let mut create_session = live_host(None);
        create_session
            .world_mut()
            .insert_resource(RuleSaveSession(None));
        let session_root_temp = temp_root("legacy-create-session");
        let session_root = session_root_temp.0.clone();
        let error = expect_err(
            SurvivalSlot::create(&session_root, create_session.world_mut()),
            "旧 RuleSaveSession 不得创建新槽位",
        );
        assert!(matches!(error, SurvivalSlotError::OldRuntimeMix));
        assert!(!session_root.exists());
        assert!(!create_session
            .world()
            .contains_resource::<SurvivalSlotBinding>());

        let mut create_store = live_host(None);
        create_store
            .world_mut()
            .insert_resource(SaveStore::new(SaveConfig {
                root: store_root.0.clone(),
                ..SaveConfig::default()
            }));
        let store_slot_temp = temp_root("legacy-create-store");
        let store_slot_root = store_slot_temp.0.clone();
        let error = expect_err(
            SurvivalSlot::create(&store_slot_root, create_store.world_mut()),
            "旧 SaveStore 不得创建新槽位",
        );
        assert!(matches!(error, SurvivalSlotError::OldRuntimeMix));
        assert!(!store_slot_root.exists());
        assert!(!create_store
            .world()
            .contains_resource::<SurvivalSlotBinding>());

        let mut open_session = candidate_host();
        open_session
            .world_mut()
            .insert_resource(RuleSaveSession(None));
        let error = expect_err(
            SurvivalSlot::open(&valid_root, open_session),
            "旧 RuleSaveSession 不得打开新槽位",
        );
        assert!(matches!(error, SurvivalSlotError::OldRuntimeMix));
        assert_eq!(disk_files(&valid_root), disk_before);

        let mut create_prepared = live_host(None);
        create_prepared
            .world_mut()
            .insert_resource(PreparedRules::builtin(false).unwrap());
        let prepared_create_temp = temp_root("legacy-create-prepared");
        let prepared_create_root = prepared_create_temp.0.clone();
        let error = expect_err(
            SurvivalSlot::create(&prepared_create_root, create_prepared.world_mut()),
            "旧 PreparedRules 不得创建新槽位",
        );
        assert!(matches!(error, SurvivalSlotError::OldRuntimeMix));
        assert!(!prepared_create_root.exists());
        assert!(!create_prepared
            .world()
            .contains_resource::<SurvivalSlotBinding>());

        let mut open_prepared = candidate_host();
        open_prepared
            .world_mut()
            .insert_resource(PreparedRules::builtin(false).unwrap());
        let error = expect_err(
            SurvivalSlot::open(&valid_root, open_prepared),
            "旧 PreparedRules 不得打开新槽位",
        );
        assert!(matches!(error, SurvivalSlotError::OldRuntimeMix));
        assert_eq!(disk_files(&valid_root), disk_before);

        live.world_mut()
            .insert_resource(PreparedRules::builtin(false).unwrap());
        let before = world_view(&mut live);
        let error = slot.save(live.world_mut()).unwrap_err();
        assert!(matches!(error, SurvivalSlotError::OldRuntimeMix));
        assert_eq!(world_view(&mut live), before);
        assert_eq!(slot.expected_generation(), 1);
        assert_eq!(disk_files(&valid_root), disk_before);
        live.world_mut().remove_resource::<PreparedRules>();

        let mut open_store = candidate_host();
        open_store
            .world_mut()
            .insert_resource(SaveStore::new(SaveConfig {
                root: store_root.0.clone(),
                ..SaveConfig::default()
            }));
        let error = expect_err(
            SurvivalSlot::open(&valid_root, open_store),
            "旧 SaveStore 不得打开新槽位",
        );
        assert!(matches!(error, SurvivalSlotError::OldRuntimeMix));
        assert_eq!(disk_files(&valid_root), disk_before);

        live.world_mut().insert_resource(RuleSaveSession(None));
        let before = world_view(&mut live);
        let error = slot.save(live.world_mut()).unwrap_err();
        assert!(matches!(error, SurvivalSlotError::OldRuntimeMix));
        assert_eq!(world_view(&mut live), before);
        assert_eq!(slot.expected_generation(), 1);
        assert_eq!(disk_files(&valid_root), disk_before);
        live.world_mut().remove_resource::<RuleSaveSession>();

        live.world_mut().insert_resource(SaveStore::new(SaveConfig {
            root: store_root.0.clone(),
            ..SaveConfig::default()
        }));
        let before = world_view(&mut live);
        let error = slot.save(live.world_mut()).unwrap_err();
        assert!(matches!(error, SurvivalSlotError::OldRuntimeMix));
        assert_eq!(world_view(&mut live), before);
        assert_eq!(slot.expected_generation(), 1);
        assert_eq!(disk_files(&valid_root), disk_before);
    }

    #[test]
    fn voxel_volume_cannot_be_marked_transient() {
        let mut world = World::new();
        let _entity = world
            .spawn((
                StableEntityId(77),
                VoxVolume::new(FixedPoint::from_num(1)),
                SurvivalSaveOwnership::transient(),
            ))
            .id();
        let snapshot = GlobalSnapshot {
            tick: 0,
            fixed_hz: 60,
            next_entity_id: 78,
            definition: b"transient-voxel-test".to_vec(),
            modules: Vec::new(),
            entities: vec![EntitySnapshot {
                id: StableEntityId(77),
                components: Vec::new(),
            }],
            rule_timers: Vec::new(),
            entered: Vec::new(),
        };
        let error = ownership_from_world(&mut world, &snapshot).unwrap_err();
        assert_eq!(
            error,
            OwnershipError::TransientAffectsSimulation(StableEntityId(77))
        );
    }

    #[test]
    fn pure_render_group_is_skipped_by_ownership_and_slot_roundtrip() {
        let temp = temp_root("render-group");
        let root = temp.0.clone();
        let mut live = live_host(None);
        spawn_actor_player(&mut live, 42, 10, 10, 5);
        let _group = live
            .world_mut()
            .spawn((
                StableEntityId(88),
                VoxChunkGroupRaw::default(),
                Transform::from_xyz(1.0, 2.0, 3.0),
                RenderGroupBody(BodyKey::new(StableEntityId(42))),
            ))
            .id();
        step(&mut live);
        let mut slot = SurvivalSlot::create(&root, live.world_mut()).unwrap();
        assert_eq!(slot.save(live.world_mut()).unwrap().generation, 1);

        let stored = SnapshotSlotStore::open(&root)
            .unwrap()
            .read_current()
            .unwrap()
            .unwrap();
        let owned = recompose(&stored.snapshot, &OwnershipRegistry::default()).unwrap();
        assert!(!owned.ownership.contains_key(&StableEntityId(88)));
        assert!(stored
            .snapshot
            .entities
            .iter()
            .all(|item| item.id != StableEntityId(88)));

        drop(slot);
        drop(live);
        let (mut reopened, _dynamic, _slot) = SurvivalSlot::open(&root, candidate_host()).unwrap();
        assert!(entity_by_id(reopened.world_mut(), 42).is_some());
        assert!(entity_by_id(reopened.world_mut(), 88).is_none());
    }
}
