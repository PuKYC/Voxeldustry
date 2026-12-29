use super::*;

use bevy::prelude::*;
use game_engine::actor::{ActorInstance, ActorRuntime};
use game_engine::body_key::BodyKey;
use game_engine::definition::{FieldId, FieldValue as DefinitionFieldValue};
use game_engine::dynamic::DynamicWorld;
use game_engine::identity::{StableEntityId, StableIdAllocator};
use game_engine::input::control::{ControlledBy, InputSourceId, LocalPlayer};
use game_engine::input::snapshot::PlayerInput;
use game_engine::math::FixedPoint;
use game_engine::presentation::RenderTransform;
use game_engine::simulation::runtime::CheckpointError as EngineCheckpointError;
use game_engine::simulation::{state, Budget, SimulationState};
use game_engine::snapshot::{ComponentSnapshot, FieldValue as SnapshotFieldValue};
use game_engine::spatial::Size;
use game_engine::voxel::{ChunkKey, VoxVolume};
use serde_json::Value;

use crate::actor::{archetype_for_player, attach_actor};
use crate::gameplay::death::{DamageEvent, Deaths, PendingDespawn};
use crate::gameplay::survival::Hunger;
use crate::gameplay::{DeathPlugin, Facing, GameplayPlugin, Velocity};
use crate::presentation::{PresentedTransform, RenderGroupBody, VoxChunkGroupRaw, RAW_VOXELS};
use crate::privacy::ExactHealth;
use crate::simulation_rules::{
    compile_survival_simulation, CompiledSurvivalHost, HEALTH_CURRENT_ID, HEALTH_MAX_ID,
    HEALTH_TYPE_ID, HUNGER_CURRENT_ID, HUNGER_MAX_ID, HUNGER_TYPE_ID,
};
use crate::static_data::prototype::Prototype;

fn candidate_host() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.insert_resource(CompiledSurvivalHost::builtin().expect("内置生存宿主应编译成功"));
    app.add_plugins((GameplayPlugin, DeathPlugin));
    app
}

fn live_host() -> App {
    let mut app = candidate_host();
    app.finish();
    app.cleanup();
    app.world_mut().init_resource::<StableIdAllocator>();
    app.world_mut()
        .resource_mut::<StableIdAllocator>()
        .restore(1000);
    app
}

fn dynamic_candidate_host() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.insert_resource(
        CompiledSurvivalHost::dynamic_builtin().expect("内置动态生存宿主应编译成功"),
    );
    app.add_plugins((GameplayPlugin, DeathPlugin));
    app
}

fn dynamic_live_host() -> App {
    let mut app = dynamic_candidate_host();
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

fn spawn_actor_player(app: &mut App, id: u64, health: i32, max_health: i32, hunger: i32) -> Entity {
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
    attach_actor(app.world_mut(), entity, archetype).expect("挂载 Actor");
    entity
}

fn module<'a>(snapshot: &'a GlobalSnapshot, id: &str) -> &'a ModuleSnapshot {
    snapshot
        .modules
        .iter()
        .find(|module| module.id == id)
        .expect("模块应存在")
}

fn module_mut<'a>(snapshot: &'a mut GlobalSnapshot, id: &str) -> &'a mut ModuleSnapshot {
    snapshot
        .modules
        .iter_mut()
        .find(|module| module.id == id)
        .expect("模块应存在")
}

fn component(snapshot: &GlobalSnapshot, id: u64, type_id: u32) -> Option<ComponentSnapshot> {
    snapshot
        .entities
        .iter()
        .find(|entity| entity.id.0 == id)?
        .components
        .iter()
        .find(|component| component.type_id.get() == type_id)
        .cloned()
}

fn component_i32(component: &ComponentSnapshot, field_id: FieldId) -> Option<i32> {
    component
        .fields
        .iter()
        .find(|field| field.field_id == field_id)
        .and_then(|field| match field.value {
            SnapshotFieldValue::I32(value) => Some(value),
            _ => None,
        })
}

fn component_mut<'a>(
    snapshot: &'a mut GlobalSnapshot,
    id: u64,
    type_id: u32,
) -> &'a mut ComponentSnapshot {
    snapshot
        .entities
        .iter_mut()
        .find(|entity| entity.id.0 == id)
        .expect("实体快照")
        .components
        .iter_mut()
        .find(|component| component.type_id.get() == type_id)
        .expect("组件快照")
}

fn set_component_i32(component: &mut ComponentSnapshot, field_id: FieldId, value: i32) {
    component
        .fields
        .iter_mut()
        .find(|field| field.field_id == field_id)
        .expect("字段快照")
        .value = SnapshotFieldValue::I32(value);
}

const PARTICIPANT_HEADER_LEN: usize = 9;

fn participant_json(snapshot: &GlobalSnapshot) -> Value {
    let payload = &module(snapshot, PARTICIPANT_MODULE_ID).payload;
    assert_eq!(&payload[..8], b"VXHSPRT1", "参与者段应带有 v2 魔数头");
    assert_eq!(
        payload[8] as u32, PARTICIPANT_MODULE_VERSION,
        "参与者段内部格式版本应与模块版本一致"
    );
    serde_json::from_slice(&payload[PARTICIPANT_HEADER_LEN..]).expect("参与者 JSON 主体")
}

fn restore_err(snapshot: &GlobalSnapshot) -> CheckpointError {
    match restore(snapshot, candidate_host()) {
        Err(error) => error,
        Ok(_) => panic!("restore 应当失败"),
    }
}

fn spawn_render_group(app: &mut App, id: StableEntityId, body: Option<u64>) -> Entity {
    let mut chunks = BTreeMap::new();
    chunks.insert(ChunkKey::new(0, 0, 0), (vec![0; RAW_VOXELS], 0));
    let position = Vec3::new(12.0, 4.0, -8.0);
    let mut presented = PresentedTransform::default();
    presented.set_sampled(
        RenderTransform::from_translation(position),
        RenderTransform::from_translation(position),
    );
    let mut entity = app.world_mut().spawn((
        id,
        VoxChunkGroupRaw { lod: 0, chunks },
        Transform::from_translation(position),
        Size(None),
        presented,
    ));
    if let Some(body) = body {
        entity.insert(RenderGroupBody(BodyKey::new(StableEntityId(body))));
    }
    entity.id()
}

#[test]
fn capture_roundtrip_preserves_native_survival_actor_controls_and_pending_death() {
    let mut live = live_host();
    let actor = spawn_actor_player(&mut live, 7, 2, 10, 5);
    live.world_mut().entity_mut(actor).insert(PlayerInput {
        pressed: 1,
        ..PlayerInput::NONE
    });
    live.world_mut().write_message(DamageEvent {
        entity: actor,
        amount: 2,
    });
    step(&mut live);
    assert_eq!(state(live.world()).unwrap().tick(), 1);
    assert!(live.world().get::<PendingDespawn>(actor).is_some());

    let snapshot = capture(live.world_mut()).expect("捕获检查点");
    assert_eq!(snapshot.tick, 1);
    assert_eq!(snapshot.next_entity_id, 1000);
    assert_eq!(snapshot.modules.len(), 3);
    assert_eq!(
        module(&snapshot, ACTOR_MODULE_ID).version,
        ACTOR_MODULE_VERSION
    );
    assert_eq!(
        module(&snapshot, DEATH_MODULE_ID).version,
        DEATH_MODULE_VERSION
    );
    assert_eq!(
        module(&snapshot, PARTICIPANT_MODULE_ID).version,
        PARTICIPANT_MODULE_VERSION
    );

    // 原生生存状态只出现在 ComponentSnapshot 中；参与者模块不重复保存。
    let health = component(&snapshot, 7, HEALTH_TYPE_ID.get()).expect("原生生命组件快照");
    assert_eq!(
        component_i32(&health, HEALTH_CURRENT_ID),
        Some(0),
        "致命伤害后的当前生命应保留"
    );
    assert_eq!(component_i32(&health, HEALTH_MAX_ID), Some(10));
    let hunger = component(&snapshot, 7, HUNGER_TYPE_ID.get()).expect("原生饥饿组件快照");
    assert_eq!(component_i32(&hunger, HUNGER_CURRENT_ID), Some(5));
    assert_eq!(component_i32(&hunger, HUNGER_MAX_ID), Some(10));
    let participant_body = participant_json(&snapshot);
    let participant_entry = participant_body
        .as_array()
        .expect("参与者段应为条目数组")
        .iter()
        .find(|entry| entry["id"] == 7)
        .expect("参与者段应包含实体 7");
    let participant_wire = participant_entry["participant"]
        .as_object()
        .expect("参与者条目应为对象");
    for forbidden in ["current", "max", "health", "hunger"] {
        assert!(
            !participant_wire.contains_key(forbidden),
            "参与者段不得重复保存原生生存字段 {forbidden}"
        );
    }
    assert!(participant_wire.contains_key("prototype"));
    assert!(participant_wire.contains_key("perception"));

    // 同一 GlobalSnapshot 槽位编码/解码后恢复。
    let bytes = snapshot.encode().expect("编码快照");
    let decoded = GlobalSnapshot::decode(&bytes).expect("解码快照");
    let (mut restored, _dynamic) = restore(&decoded, candidate_host()).expect("恢复候选");

    assert_eq!(state(restored.world()).unwrap().tick(), 1);
    let restored_actor = entity_by_id(restored.world_mut(), 7).expect("恢复稳定实体");
    assert_eq!(
        restored.world().get::<ExactHealth>(restored_actor),
        Some(&ExactHealth {
            current: 0,
            max: 10
        })
    );
    assert_eq!(
        restored
            .world()
            .get::<Hunger>(restored_actor)
            .map(|hunger| (hunger.current(), hunger.max())),
        Some((5, 10))
    );
    assert_eq!(
        restored
            .world()
            .get::<Transform>(restored_actor)
            .unwrap()
            .translation,
        Vec3::new(1.5, 2.5, 3.5)
    );
    assert_eq!(
        restored
            .world()
            .get::<Velocity>(restored_actor)
            .unwrap()
            .linear,
        Vec3::new(0.5, -0.25, 1.0)
    );
    assert_eq!(
        restored.world().get::<Facing>(restored_actor),
        Some(&Facing {
            yaw: 0.25,
            pitch: -0.5
        })
    );
    assert!(restored
        .world()
        .get::<LocalPlayer>(restored_actor)
        .is_some());
    assert_eq!(
        restored
            .world()
            .get::<ControlledBy>(restored_actor)
            .unwrap()
            .source,
        InputSourceId(3)
    );
    assert!(restored
        .world()
        .get::<ActorInstance>(restored_actor)
        .is_some());
    assert!(restored
        .world()
        .get::<PendingDespawn>(restored_actor)
        .is_some());
    // 读盘恢复不重放瞬时按键边沿。
    assert_eq!(
        restored.world().get::<PlayerInput>(restored_actor),
        Some(&PlayerInput::NONE)
    );

    // 两侧清除瞬时输入后，死亡流程与未中断世界一致。
    live.world_mut().entity_mut(actor).insert(PlayerInput::NONE);
    for _ in 0..3 {
        step(&mut live);
        step(&mut restored);
        assert_eq!(
            state(restored.world()).unwrap().tick(),
            state(live.world()).unwrap().tick()
        );
        assert_eq!(
            restored.world().resource::<Deaths>().count,
            live.world().resource::<Deaths>().count
        );
    }
    assert_eq!(
        entity_by_id(restored.world_mut(), 7).is_some(),
        entity_by_id(live.world_mut(), 7).is_some()
    );
}

#[test]
fn survival_validation_rejects_cross_field_violations_and_keeps_negative_health() {
    let mut live = live_host();
    let actor = spawn_actor_player(&mut live, 7, 10, 10, 5);
    live.world_mut().entity_mut(actor).insert(ExactHealth {
        current: -4,
        max: 10,
    });
    step(&mut live);
    let snapshot = capture(live.world_mut()).expect("负血量应可捕获");
    assert_eq!(
        component_i32(
            &component(&snapshot, 7, HEALTH_TYPE_ID.get()).expect("生命组件快照"),
            HEALTH_CURRENT_ID,
        ),
        Some(-4)
    );
    let (mut restored, _dynamic) = restore(&snapshot, candidate_host()).expect("负血量应可恢复");
    let restored_actor = entity_by_id(restored.world_mut(), 7).expect("恢复实体");
    assert_eq!(
        restored.world().get::<ExactHealth>(restored_actor),
        Some(&ExactHealth {
            current: -4,
            max: 10
        })
    );

    let mut bad_health = snapshot.clone();
    set_component_i32(
        component_mut(&mut bad_health, 7, HEALTH_TYPE_ID.get()),
        HEALTH_MAX_ID,
        0,
    );
    assert!(matches!(
        restore_err(&bad_health),
        CheckpointError::Engine(EngineCheckpointError::Snapshot(SnapshotError::Invalid(_)))
    ));

    let mut bad_hunger = snapshot.clone();
    set_component_i32(
        component_mut(&mut bad_hunger, 7, HUNGER_TYPE_ID.get()),
        HUNGER_CURRENT_ID,
        11,
    );
    assert!(matches!(
        restore_err(&bad_hunger),
        CheckpointError::Engine(EngineCheckpointError::Snapshot(SnapshotError::Invalid(_)))
    ));

    let mut invalid_capture = live_host();
    let actor = spawn_actor_player(&mut invalid_capture, 7, 10, 10, 5);
    invalid_capture
        .world_mut()
        .entity_mut(actor)
        .insert(ExactHealth { current: 1, max: 0 });
    assert!(matches!(
        capture(invalid_capture.world_mut()),
        Err(CheckpointError::Engine(EngineCheckpointError::Snapshot(
            SnapshotError::Invalid(_)
        )))
    ));
}

#[test]
fn dynamic_capture_and_restore_validate_survival_cross_fields() {
    let mut live = dynamic_live_host();
    let host = live.world().resource::<CompiledSurvivalHost>().clone();
    let dynamic =
        DynamicWorld::bind_compiled(live.world_mut(), host.simulation()).expect("绑定动态世界");
    let entity = live.world_mut().spawn(StableEntityId(7)).id();
    assert!(dynamic
        .add_component(live.world_mut(), entity, HEALTH_TYPE_ID)
        .expect("添加动态生命"));
    assert!(dynamic
        .add_component(live.world_mut(), entity, HUNGER_TYPE_ID)
        .expect("添加动态饥饿"));
    for (type_id, field_id, value) in [
        (HEALTH_TYPE_ID, HEALTH_CURRENT_ID, 1),
        (HEALTH_TYPE_ID, HEALTH_MAX_ID, 10),
        (HUNGER_TYPE_ID, HUNGER_MAX_ID, 10),
        (HUNGER_TYPE_ID, HUNGER_CURRENT_ID, 5),
    ] {
        dynamic
            .write_field(
                live.world_mut(),
                entity,
                type_id,
                field_id,
                DefinitionFieldValue::I32(value),
            )
            .expect("写入动态字段");
    }

    let snapshot = capture(live.world_mut()).expect("捕获动态生存快照");
    assert_eq!(
        component_i32(
            &component(&snapshot, 7, HEALTH_TYPE_ID.get()).expect("动态生命组件快照"),
            HEALTH_CURRENT_ID,
        ),
        Some(1)
    );

    let mut bad_restore = snapshot.clone();
    set_component_i32(
        component_mut(&mut bad_restore, 7, HUNGER_TYPE_ID.get()),
        HUNGER_CURRENT_ID,
        11,
    );
    assert!(matches!(
        restore(&bad_restore, dynamic_candidate_host()),
        Err(CheckpointError::Engine(EngineCheckpointError::Snapshot(
            SnapshotError::Invalid(_)
        )))
    ));

    dynamic
        .write_field(
            live.world_mut(),
            entity,
            HUNGER_TYPE_ID,
            HUNGER_CURRENT_ID,
            DefinitionFieldValue::I32(11),
        )
        .expect("单字段范围允许写越界交叉值");
    assert!(matches!(
        capture(live.world_mut()),
        Err(CheckpointError::Engine(EngineCheckpointError::Snapshot(
            SnapshotError::Invalid(_)
        )))
    ));
}

#[test]
fn missing_survival_components_remain_legal() {
    let mut live = live_host();
    live.world_mut().spawn(StableEntityId(7));
    let snapshot = capture(live.world_mut()).expect("缺失整个生存组件仍应合法");
    assert!(component(&snapshot, 7, HEALTH_TYPE_ID.get()).is_none());
    assert!(component(&snapshot, 7, HUNGER_TYPE_ID.get()).is_none());

    let (mut restored, _dynamic) =
        restore(&snapshot, candidate_host()).expect("缺失生存组件应可恢复");
    let entity = entity_by_id(restored.world_mut(), 7).expect("恢复实体");
    assert!(restored.world().get::<ExactHealth>(entity).is_none());
    assert!(restored.world().get::<Hunger>(entity).is_none());
}

#[test]
fn restore_rejects_corrupt_unknown_missing_version_and_clock_modules() {
    let mut live = live_host();
    let _actor = spawn_actor_player(&mut live, 7, 10, 10, 5);
    step(&mut live);
    let snapshot = capture(live.world_mut()).expect("捕获检查点");

    let mut bad_actor = snapshot.clone();
    module_mut(&mut bad_actor, ACTOR_MODULE_ID)
        .payload
        .truncate(5);
    assert!(matches!(
        restore(&bad_actor, candidate_host()),
        Err(CheckpointError::ModuleCorrupt {
            id: ACTOR_MODULE_ID,
            ..
        })
    ));

    let mut bad_death = snapshot.clone();
    module_mut(&mut bad_death, DEATH_MODULE_ID).payload[0] ^= 0xFF;
    assert!(matches!(
        restore(&bad_death, candidate_host()),
        Err(CheckpointError::ModuleCorrupt {
            id: DEATH_MODULE_ID,
            ..
        })
    ));

    // 破坏 v2 JSON 主体：缺少必需的隐私需求字段（等同旧格式负载）。
    let mut bad_participant = snapshot.clone();
    let payload = &mut module_mut(&mut bad_participant, PARTICIPANT_MODULE_ID).payload;
    let mut body: Value =
        serde_json::from_slice(&payload[PARTICIPANT_HEADER_LEN..]).expect("参与者 JSON");
    body.as_array_mut().expect("参与者数组")[0]["participant"]
        .as_object_mut()
        .expect("参与者对象")
        .remove("perception");
    let body = serde_json::to_vec(&body).expect("重新编码参与者 JSON");
    payload.truncate(PARTICIPANT_HEADER_LEN);
    payload.extend_from_slice(&body);
    assert!(matches!(
        restore(&bad_participant, candidate_host()),
        Err(CheckpointError::ModuleCorrupt {
            id: PARTICIPANT_MODULE_ID,
            ..
        })
    ));

    // 旧版内部格式版本也必须拒绝。
    let mut legacy_participant_version = snapshot.clone();
    let legacy_payload =
        &mut module_mut(&mut legacy_participant_version, PARTICIPANT_MODULE_ID).payload;
    legacy_payload[8] = 1;
    assert!(matches!(
        restore(&legacy_participant_version, candidate_host()),
        Err(CheckpointError::ModuleCorrupt {
            id: PARTICIPANT_MODULE_ID,
            ..
        })
    ));

    let mut unknown = snapshot.clone();
    unknown.modules.push(ModuleSnapshot {
        id: "lab:extra".into(),
        version: 1,
        payload: Vec::new(),
    });
    assert_eq!(
        restore_err(&unknown),
        CheckpointError::UnknownModule {
            id: "lab:extra".into()
        }
    );

    let mut missing = snapshot.clone();
    missing
        .modules
        .retain(|module| module.id != PARTICIPANT_MODULE_ID);
    assert_eq!(
        restore_err(&missing),
        CheckpointError::MissingModule {
            id: PARTICIPANT_MODULE_ID
        }
    );

    let mut wrong_version = snapshot.clone();
    module_mut(&mut wrong_version, DEATH_MODULE_ID).version += 1;
    assert_eq!(
        restore_err(&wrong_version),
        CheckpointError::ModuleVersionMismatch {
            id: DEATH_MODULE_ID,
            expected: DEATH_MODULE_VERSION,
            actual: DEATH_MODULE_VERSION + 1,
        }
    );

    // 死亡模块时钟：DTH1 头部 tick 在偏移 20..28。
    let mut death_clock = snapshot.clone();
    let death_payload = &mut module_mut(&mut death_clock, DEATH_MODULE_ID).payload;
    let wrong_tick = snapshot.tick + 1;
    death_payload[20..28].copy_from_slice(&wrong_tick.to_le_bytes());
    assert_eq!(
        restore_err(&death_clock),
        CheckpointError::ClockMismatch {
            module: "death",
            expected: snapshot.tick,
            actual: wrong_tick,
        }
    );

    // Actor 模块时钟：保持 JSON 结构合法，只改 tick。
    let mut actor_clock = snapshot.clone();
    let actor_payload = &mut module_mut(&mut actor_clock, ACTOR_MODULE_ID).payload;
    let mut value: Value = serde_json::from_slice(actor_payload).expect("Actor JSON");
    value["V1"]["Present"]["tick"] = Value::from(wrong_tick);
    *actor_payload = serde_json::to_vec(&value).expect("重新编码 Actor JSON");
    assert_eq!(
        restore_err(&actor_clock),
        CheckpointError::ClockMismatch {
            module: "actor",
            expected: snapshot.tick,
            actual: wrong_tick,
        }
    );

    // 身份不符由引擎在模块全部通过后拒绝。
    let mut wrong_definition = snapshot.clone();
    wrong_definition.definition = b"another-simulation".to_vec();
    assert_eq!(
        restore_err(&wrong_definition),
        CheckpointError::Engine(EngineCheckpointError::DefinitionMismatch)
    );

    let mut wrong_rate = snapshot;
    wrong_rate.fixed_hz = 30;
    assert_eq!(
        restore_err(&wrong_rate),
        CheckpointError::Engine(EngineCheckpointError::FixedRateMismatch { expected_hz: 60 })
    );
}

#[test]
fn reverse_stable_id_actor_order_survives_roundtrip_and_recapture() {
    let mut live = live_host();
    // Bevy 的 Entity 排序不保证与分配顺序相同。
    let high = spawn_actor_player(&mut live, 42, 10, 10, 5);
    let low = spawn_actor_player(&mut live, 7, 10, 10, 5);
    if high > low {
        live.world_mut().entity_mut(high).insert(StableEntityId(7));
        live.world_mut().entity_mut(low).insert(StableEntityId(42));
    }
    step(&mut live);

    let snapshot = capture(live.world_mut()).expect("捕获检查点");
    let actor_payload = module(&snapshot, ACTOR_MODULE_ID).payload.clone();
    let value: Value = serde_json::from_slice(&actor_payload).expect("Actor JSON");
    let entities = value["V1"]["Present"]["entities"]
        .as_array()
        .expect("Actor entities");
    assert_eq!(
        entities
            .iter()
            .map(|item| item["entity"].as_u64().expect("Actor entity id"))
            .collect::<Vec<_>>(),
        vec![42, 7],
        "Actor 实体应按源 Entity 次序保留，不得按稳定 ID 重排"
    );
    let live_actor = ActorCheckpoint::capture(live.world_mut()).expect("重新捕获 Actor");
    assert_eq!(
        actor_payload,
        live_actor.encode_v1().expect("编码 Actor"),
        "捕获应保留原始 encode_v1 字节"
    );

    let bytes = snapshot.encode().expect("编码快照");
    let decoded = GlobalSnapshot::decode(&bytes).expect("解码快照");
    let mut candidate = candidate_host();
    candidate.finish();
    candidate.cleanup();
    let (mut restored, _dynamic) = restore(&decoded, candidate).expect("恢复候选");

    let high = entity_by_id(restored.world_mut(), 42).expect("实体 42");
    let low = entity_by_id(restored.world_mut(), 7).expect("实体 7");
    assert!(high < low, "恢复应保留 Actor 本地 Entity 相对次序");

    let recaptured = capture(restored.world_mut()).expect("恢复后重新捕获");
    assert_eq!(recaptured, snapshot);
    assert_eq!(
        module(&recaptured, ACTOR_MODULE_ID).payload,
        actor_payload,
        "恢复后重新 capture 的 Actor 字节应一致"
    );
}

#[test]
fn restore_rejects_duplicate_and_missing_actor_entities() {
    let mut live = live_host();
    let _a = spawn_actor_player(&mut live, 7, 10, 10, 5);
    let _b = spawn_actor_player(&mut live, 42, 10, 10, 5);
    step(&mut live);
    let snapshot = capture(live.world_mut()).expect("捕获检查点");

    let mut duplicate = snapshot.clone();
    let payload = &mut module_mut(&mut duplicate, ACTOR_MODULE_ID).payload;
    let mut value: Value = serde_json::from_slice(payload).expect("Actor JSON");
    let entities = value["V1"]["Present"]["entities"]
        .as_array_mut()
        .expect("Actor entities");
    let first = entities[0].clone();
    entities.push(first);
    *payload = serde_json::to_vec(&value).expect("重新编码 Actor JSON");
    assert!(matches!(
        restore(&duplicate, candidate_host()),
        Err(CheckpointError::ModuleCorrupt {
            id: ACTOR_MODULE_ID,
            ..
        })
    ));

    let mut missing = snapshot.clone();
    let payload = &mut module_mut(&mut missing, ACTOR_MODULE_ID).payload;
    let mut value: Value = serde_json::from_slice(payload).expect("Actor JSON");
    value["V1"]["Present"]["entities"][0]["entity"] = Value::from(999u64);
    *payload = serde_json::to_vec(&value).expect("重新编码 Actor JSON");
    assert!(matches!(
        restore(&missing, candidate_host()),
        Err(CheckpointError::ModuleCorrupt {
            id: ACTOR_MODULE_ID,
            ..
        })
    ));
}

#[test]
fn mid_run_restore_resumes_actor_and_queued_death_like_uninterrupted() {
    let mut live = live_host();
    let a = spawn_actor_player(&mut live, 7, 2, 10, 5);
    let _b = spawn_actor_player(&mut live, 42, 3, 10, 8);
    live.world_mut().write_message(DamageEvent {
        entity: a,
        amount: 2,
    });
    step(&mut live);
    let snapshot = capture(live.world_mut()).expect("捕获中途检查点");
    assert_eq!(snapshot.tick, 1);
    assert_eq!(state(live.world()).unwrap().tick(), 1);

    let bytes = snapshot.encode().expect("编码中途快照");
    let decoded = GlobalSnapshot::decode(&bytes).expect("解码中途快照");
    let (mut restored, _dynamic) = restore(&decoded, candidate_host()).expect("恢复中途候选");
    assert_eq!(state(restored.world()).unwrap().tick(), 1);
    assert_eq!(restored.world().resource::<Deaths>().count, 0);
    let mut pending_query = restored
        .world_mut()
        .query_filtered::<Entity, With<PendingDespawn>>();
    assert_eq!(pending_query.iter(restored.world()).count(), 1);

    for _ in 0..4 {
        step(&mut live);
        step(&mut restored);
        assert_eq!(
            state(restored.world()).unwrap().tick(),
            state(live.world()).unwrap().tick()
        );
        assert_eq!(
            restored.world().resource::<Deaths>().count,
            live.world().resource::<Deaths>().count
        );
        for id in [7, 42] {
            assert_eq!(
                entity_by_id(restored.world_mut(), id).is_some(),
                entity_by_id(live.world_mut(), id).is_some(),
                "稳定实体 {id} 存活状态应一致"
            );
        }
    }
}

#[test]
fn render_group_presentation_entities_are_excluded_without_residue_or_world_mutation() {
    let mut live = live_host();
    let _actor = spawn_actor_player(&mut live, 7, 10, 10, 5);
    let stream_id = live
        .world_mut()
        .resource_mut::<StableIdAllocator>()
        .allocate();
    let stream_group = spawn_render_group(&mut live, stream_id, Some(7));
    let eager_id = live
        .world_mut()
        .resource_mut::<StableIdAllocator>()
        .allocate();
    let eager_group = spawn_render_group(&mut live, eager_id, None);
    let stream_transform = *live
        .world()
        .get::<Transform>(stream_group)
        .expect("流式渲染组 Transform");
    let eager_transform = *live
        .world()
        .get::<Transform>(eager_group)
        .expect("Eager 分组 Transform");
    let watermark = eager_id.0 + 1;
    assert_eq!(
        live.world().resource::<StableIdAllocator>().next_id(),
        watermark
    );

    step(&mut live);
    let snapshot = capture(live.world_mut()).expect("捕获应排除纯表现组");
    assert_eq!(
        snapshot.next_entity_id, watermark,
        "稳定 ID 发号水位不得因展示组排除而回退"
    );
    assert_eq!(
        snapshot
            .entities
            .iter()
            .map(|entity| entity.id)
            .collect::<Vec<_>>(),
        vec![StableEntityId(7)],
        "空壳展示组不得进入逻辑实体快照"
    );
    let participants = participant_json(&snapshot);
    let entries = participants.as_array().expect("参与者段为数组");
    assert!(
        entries
            .iter()
            .all(|entry| entry["id"].as_u64() != Some(stream_id.0)
                && entry["id"].as_u64() != Some(eager_id.0)),
        "ParticipantSet 不得保存纯表现组 Transform"
    );

    // 捕获不得改变原世界中的展示组实体、Transform 或发号器。
    assert_eq!(
        live.world().resource::<StableIdAllocator>().next_id(),
        watermark
    );
    assert_eq!(
        live.world().get::<Transform>(stream_group).copied(),
        Some(stream_transform)
    );
    assert_eq!(
        live.world().get::<Transform>(eager_group).copied(),
        Some(eager_transform)
    );
    assert!(live.world().get::<VoxChunkGroupRaw>(stream_group).is_some());
    assert!(live.world().get::<VoxChunkGroupRaw>(eager_group).is_some());

    let bytes = snapshot.encode().expect("编码快照");
    let decoded = GlobalSnapshot::decode(&bytes).expect("解码快照");
    let (mut restored, _dynamic) = restore(&decoded, candidate_host()).expect("恢复候选");
    assert!(entity_by_id(restored.world_mut(), stream_id.0).is_none());
    assert!(entity_by_id(restored.world_mut(), eager_id.0).is_none());
    assert!(entity_by_id(restored.world_mut(), 7).is_some());
    let mut groups = restored
        .world_mut()
        .query_filtered::<Entity, With<VoxChunkGroupRaw>>();
    assert_eq!(groups.iter(restored.world()).count(), 0);
    let mut bodies = restored
        .world_mut()
        .query_filtered::<Entity, With<RenderGroupBody>>();
    assert_eq!(bodies.iter(restored.world()).count(), 0);
    assert_eq!(
        restored.world().resource::<StableIdAllocator>().next_id(),
        watermark
    );

    let recaptured = capture(restored.world_mut()).expect("恢复后再次捕获");
    assert_eq!(recaptured.entities, snapshot.entities);
    assert_eq!(recaptured.next_entity_id, snapshot.next_entity_id);
    let (mut restored_again, _dynamic) = restore(&recaptured, candidate_host()).expect("再次恢复");
    assert!(entity_by_id(restored_again.world_mut(), stream_id.0).is_none());
    assert!(entity_by_id(restored_again.world_mut(), eager_id.0).is_none());
}

#[test]
fn presentation_groups_keep_original_capture_subject_budget_semantics() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.insert_resource(CompiledSurvivalHost::new(
        compile_survival_simulation().expect("生存模拟应编译成功"),
        Budget::new(1, 1_048_576, 65_536),
    ));
    app.add_plugins((GameplayPlugin, DeathPlugin));
    app.finish();
    app.cleanup();
    app.world_mut().init_resource::<StableIdAllocator>();
    app.world_mut()
        .resource_mut::<StableIdAllocator>()
        .restore(1000);
    let _actor = spawn_actor_player(&mut app, 7, 10, 10, 5);
    let group_id = app
        .world_mut()
        .resource_mut::<StableIdAllocator>()
        .allocate();
    let _group = spawn_render_group(&mut app, group_id, Some(7));
    let error = match capture(app.world_mut()) {
        Err(error) => error,
        Ok(_) => panic!("max_subjects=1 时 2 个稳定主体必须拒绝捕获"),
    };
    assert_eq!(
        error,
        CheckpointError::Engine(EngineCheckpointError::BudgetExceeded {
            resource: "subjects",
            limit: 1,
            actual: 2,
        })
    );
}

fn assert_mixed_presentation_group_rejected(label: &str, add: impl FnOnce(&mut App, Entity)) {
    let mut live = live_host();
    let id = live
        .world_mut()
        .resource_mut::<StableIdAllocator>()
        .allocate();
    let group = spawn_render_group(&mut live, id, Some(7));
    add(&mut live, group);
    let error = match capture(live.world_mut()) {
        Err(error) => error,
        Ok(_) => panic!("{label}: 混合权威状态的纯表现组必须拒绝捕获"),
    };
    assert!(
        matches!(error, CheckpointError::PresentationGroupMixed { .. }),
        "{label}: 期望 PresentationGroupMixed，实际 {error:?}"
    );
}

#[test]
fn mixed_presentation_group_with_authoritative_state_is_rejected() {
    assert_mixed_presentation_group_rejected("actor", |app, entity| {
        let archetype = archetype_for_player(app.world().resource::<ActorRuntime>());
        attach_actor(app.world_mut(), entity, archetype).expect("挂载 Actor");
    });
    assert_mixed_presentation_group_rejected("death", |app, entity| {
        app.world_mut().entity_mut(entity).insert(PendingDespawn);
    });
    assert_mixed_presentation_group_rejected("survival", |app, entity| {
        app.world_mut()
            .entity_mut(entity)
            .insert(ExactHealth::full(10));
    });
    assert_mixed_presentation_group_rejected("control", |app, entity| {
        app.world_mut().entity_mut(entity).insert(LocalPlayer);
    });
    assert_mixed_presentation_group_rejected("prototype", |app, entity| {
        app.world_mut()
            .entity_mut(entity)
            .insert(Prototype::new(42));
    });
    assert_mixed_presentation_group_rejected("voxel_volume", |app, entity| {
        app.world_mut()
            .entity_mut(entity)
            .insert(VoxVolume::new(FixedPoint::from_num(1)));
    });
    assert_mixed_presentation_group_rejected("logic_component", |app, entity| {
        app.world_mut()
            .entity_mut(entity)
            .insert(Velocity { linear: Vec3::ZERO });
    });
    assert_mixed_presentation_group_rejected("render_body_without_raw", |app, entity| {
        app.world_mut()
            .entity_mut(entity)
            .remove::<VoxChunkGroupRaw>();
    });
}

// 确认测试用 SimulationState 资源在恢复后仍可继续推进。
#[test]
fn restored_candidate_advances_simulation_clock() {
    let mut live = live_host();
    let _actor = spawn_actor_player(&mut live, 7, 10, 10, 5);
    step(&mut live);
    let snapshot = capture(live.world_mut()).expect("捕获检查点");
    let (mut restored, _dynamic) = restore(&snapshot, candidate_host()).expect("恢复候选");
    let before = state(restored.world()).unwrap().tick();
    step(&mut restored);
    let after = state(restored.world()).unwrap().tick();
    assert_eq!(after, before + 1);
    assert!(restored.world().get_resource::<SimulationState>().is_some());
}
