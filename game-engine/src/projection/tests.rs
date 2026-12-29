//! RFC §9/§10 双客户端无空间投影用例，复用 §5 共享温控夹具。

use super::wire::test_support::{
    encode_test_chunk, encode_test_frame, encode_test_handshake, encode_test_handshake_with,
    TestCatalogField, TestComponent, TestField, TestUpdate, TestValue, MAGIC, VERSION,
};
use super::*;
use crate::definition::{DeclarationFile, HostAuthorization, RuleCapabilities};
use crate::modding::{preflight_api4, Api4Preflight, ManifestInput};

const ENGINE_MANIFEST: &str = include_str!("../../tests/fixtures/incubator/engine/mod.json");
const ENGINE_IDENTITY: &str =
    include_str!("../../tests/fixtures/incubator/engine/data/identity.jsonc");
const LAB_MANIFEST: &str = include_str!("../../tests/fixtures/incubator/lab/mod.json");
const LAB_COMPONENTS: &str =
    include_str!("../../tests/fixtures/incubator/lab/data/components.jsonc");
const LAB_PROTOTYPES: &str =
    include_str!("../../tests/fixtures/incubator/lab/data/prototypes.jsonc");
const LAB_RULES: &str = include_str!("../../tests/fixtures/incubator/lab/rules/heat.jsonc");
const LAB_VIEWS: &str = include_str!("../../tests/fixtures/incubator/lab/views/thermal.jsonc");

const THERMAL: StableTypeId = StableTypeId::new(7001);

fn incubator_preflight() -> Api4Preflight {
    preflight_api4(&[
        ManifestInput::trusted_engine("engine/mod.json", ENGINE_MANIFEST),
        ManifestInput::new("lab/mod.json", LAB_MANIFEST),
    ])
    .expect("§5.1 清单预检必须成功")
}

fn compiled_incubator_with_components(components: &str) -> CompiledSimulation {
    let preflight = incubator_preflight();
    let declarations = vec![
        DeclarationFile::new("engine", "data/identity.jsonc", ENGINE_IDENTITY),
        DeclarationFile::new("lab", "data/components.jsonc", components),
        DeclarationFile::new("lab", "data/prototypes.jsonc", LAB_PROTOTYPES),
    ];
    preflight
        .compile_simulation(
            &declarations,
            &[DeclarationFile::new("lab", "rules/heat.jsonc", LAB_RULES)],
            &[DeclarationFile::new(
                "lab",
                "views/thermal.jsonc",
                LAB_VIEWS,
            )],
            &HostAuthorization::with_stable_entity_id(),
            &RuleCapabilities::with_core_ops(),
        )
        .expect("温控夹具必须通过唯一装配入口")
}

fn compiled_incubator() -> CompiledSimulation {
    compiled_incubator_with_components(LAB_COMPONENTS)
}

struct ProjectionHost {
    world: World,
    dynamic: DynamicWorld,
    compiled: CompiledSimulation,
    entity: Entity,
    stable: StableEntityId,
}

impl ProjectionHost {
    fn new() -> Self {
        let compiled = compiled_incubator();
        let mut world = World::new();
        let dynamic = DynamicWorld::bind(&mut world, compiled.definition()).expect("绑定动态定义");
        let (entity, stable) = dynamic
            .spawn_from_prototype(&mut world, "lab:incubator")
            .expect("生成无空间温控实体");
        Self {
            world,
            dynamic,
            compiled,
            entity,
            stable,
        }
    }

    fn projection(&mut self) -> Projection {
        Projection::from_compiled(&mut self.world, &self.compiled, &self.dynamic)
            .expect("温控投影必须校验通过")
    }

    fn spawn_subject(&mut self) -> (Entity, StableEntityId) {
        self.dynamic
            .spawn_from_prototype(&mut self.world, "lab:incubator")
            .expect("生成第二个温控实体")
    }

    fn write_current(&mut self, value: i32) {
        self.dynamic
            .write_field(
                &mut self.world,
                self.entity,
                THERMAL,
                FieldId::new(1),
                FieldValue::I32(value),
            )
            .expect("写入当前温度");
    }
}

struct ConnectedClient {
    observer: ObserverId,
    session: SessionId,
    state: ProjectedState,
}

impl ConnectedClient {
    fn connect(projection: &mut Projection, observer: ObserverId) -> Self {
        let session = projection.connect(observer).expect("建立观察者会话");
        let mut state = ProjectedState::new(observer);
        state.establish_session(session);
        Self {
            observer,
            session,
            state,
        }
    }

    fn apply(&mut self, frame: &ObserverFrame) {
        self.state.apply_frame(frame).expect("应用投影帧");
    }

    fn ack(&self, projection: &mut Projection, frame: &ObserverFrame) {
        projection
            .acknowledge(self.observer, self.session, frame.sequence)
            .expect("确认投影帧");
    }
}

fn single_update(frame: &ObserverFrame) -> &ProjectedEntityUpdate {
    assert_eq!(frame.updates.len(), 1, "期望单条更新：{frame:?}");
    &frame.updates[0]
}

fn full_entity(frame: &ObserverFrame) -> &ProjectedEntity {
    match single_update(frame) {
        ProjectedEntityUpdate::Full(entity) => entity,
        other => panic!("期望完整快照，实际 {other:?}"),
    }
}

fn full_update_for(frame: &ObserverFrame, id: StableEntityId) -> Option<&ProjectedEntity> {
    frame.updates.iter().find_map(|update| match update {
        ProjectedEntityUpdate::Full(entity) if entity.id == id => Some(entity),
        _ => None,
    })
}

fn removal(frame: &ObserverFrame) -> &ProjectedEntityRemoval {
    match single_update(frame) {
        ProjectedEntityUpdate::Removed(removal) => removal,
        other => panic!("期望移除消息，实际 {other:?}"),
    }
}

fn thermal(entity: &ProjectedEntity) -> Option<&ProjectedComponent> {
    entity
        .components
        .iter()
        .find(|component| component.component == "lab:thermal")
}

fn replication<'a>(
    component: &'a ProjectedComponent,
    name: &str,
) -> Option<&'a ProjectedReplicationField> {
    component
        .replication
        .iter()
        .find(|field| field.name == name)
}

fn presentation<'a>(
    component: &'a ProjectedComponent,
    alias: &str,
) -> Option<&'a ProjectedPresentationField> {
    component
        .presentation
        .iter()
        .find(|field| field.alias == alias)
}

fn assert_close(actual: f32, expected: f32) {
    assert!(
        (actual - expected).abs() < 1e-5,
        "显示值 {actual} 应接近 {expected}"
    );
}

fn frame_exposes(frame: &ObserverFrame, field_name: &str) -> bool {
    frame.updates.iter().any(|update| match update {
        ProjectedEntityUpdate::Full(entity) => entity.components.iter().any(|component| {
            component
                .replication
                .iter()
                .any(|field| field.name == field_name)
                || component
                    .presentation
                    .iter()
                    .any(|field| field.alias == field_name)
        }),
        ProjectedEntityUpdate::Removed(_) => false,
    })
}

#[test]
fn two_clients_receive_isolated_authorized_projections_and_revocations() {
    let mut host = ProjectionHost::new();
    let entity = host.stable;
    let mut projection = host.projection();
    let mut alice = ConnectedClient::connect(&mut projection, ObserverId::new(1));
    let mut bob = ConnectedClient::connect(&mut projection, ObserverId::new(2));

    // 拒绝优先：即使拥有所有权，未订阅也收不到任何实体。
    assert!(projection.set_owner(entity, Some(alice.observer)));
    let empty = projection
        .refresh_observer(&host.world, alice.observer)
        .unwrap();
    assert!(empty.updates.is_empty());
    assert_eq!(empty.session, alice.session);
    alice.apply(&empty);
    assert!(projection.subscribe(alice.observer, entity));
    assert!(projection.subscribe(bob.observer, entity));
    assert!(!projection.subscribe(bob.observer, entity));

    let alice_initial_frame = projection
        .refresh_observer(&host.world, alice.observer)
        .unwrap();
    let alice_initial = full_entity(&alice_initial_frame);
    assert_eq!(alice_initial.id, entity);
    assert_eq!(alice_initial.generation.get(), 1);
    assert_eq!(alice_initial.components.len(), 1);
    let alice_thermal = thermal(alice_initial).unwrap();
    assert_eq!(alice_thermal.replication.len(), 2);
    assert_eq!(
        replication(alice_thermal, "current_mc").unwrap().value,
        ProjectedValue::I32(20000)
    );
    assert_eq!(
        replication(alice_thermal, "target_mc").unwrap().value,
        ProjectedValue::I32(20500)
    );
    assert_eq!(alice_thermal.presentation.len(), 2);
    assert_close(
        presentation(alice_thermal, "temperature_c").unwrap().value,
        20.0,
    );
    assert_close(
        presentation(alice_thermal, "setpoint_c").unwrap().value,
        20.5,
    );
    assert!(alice_initial
        .components
        .iter()
        .all(|component| component.component != "lab:heater"));

    let bob_initial_frame = projection
        .refresh_observer(&host.world, bob.observer)
        .unwrap();
    let bob_initial = full_entity(&bob_initial_frame);
    assert_eq!(bob_initial.id, entity);
    assert_eq!(bob_initial.generation.get(), 1);
    let bob_thermal = thermal(bob_initial).unwrap();
    assert_eq!(bob_thermal.replication.len(), 1);
    assert_eq!(
        replication(bob_thermal, "current_mc").unwrap().value,
        ProjectedValue::I32(20000)
    );
    assert!(replication(bob_thermal, "target_mc").is_none());
    assert_eq!(bob_thermal.presentation.len(), 1);
    assert_close(
        presentation(bob_thermal, "temperature_c").unwrap().value,
        20.0,
    );
    assert!(presentation(bob_thermal, "setpoint_c").is_none());

    alice.apply(&alice_initial_frame);
    bob.apply(&bob_initial_frame);
    assert_eq!(alice.state.entity(entity), Some(alice_initial));
    assert_eq!(bob.state.entity(entity), Some(bob_initial));

    // 数值与权限均未变化时，观察者各自基线不重复发送（空帧仍推进会话序号）。
    let alice_idle = projection
        .refresh_observer(&host.world, alice.observer)
        .unwrap();
    assert!(alice_idle.updates.is_empty());
    alice.apply(&alice_idle);
    let bob_idle = projection
        .refresh_observer(&host.world, bob.observer)
        .unwrap();
    assert!(bob_idle.updates.is_empty());
    bob.apply(&bob_idle);

    // 转移所有权但不改任何字段值：旧所有者立即失去 owner 字段并递增代次。
    let alice_old = alice_initial.clone();
    let bob_old = bob_initial.clone();
    assert!(projection.set_owner(entity, Some(bob.observer)));

    let alice_after_frame = projection
        .refresh_observer(&host.world, alice.observer)
        .unwrap();
    let alice_after = full_entity(&alice_after_frame);
    assert!(alice_after.generation > alice_old.generation);
    let alice_thermal = thermal(alice_after).unwrap();
    assert_eq!(
        replication(alice_thermal, "current_mc").unwrap().value,
        ProjectedValue::I32(20000)
    );
    assert!(replication(alice_thermal, "target_mc").is_none());
    assert!(presentation(alice_thermal, "setpoint_c").is_none());
    assert_eq!(alice_thermal.replication.len(), 1);
    assert_eq!(alice_thermal.presentation.len(), 1);

    let bob_after_frame = projection
        .refresh_observer(&host.world, bob.observer)
        .unwrap();
    let bob_after = full_entity(&bob_after_frame);
    assert!(bob_after.generation > bob_old.generation);
    let bob_thermal = thermal(bob_after).unwrap();
    assert_eq!(
        replication(bob_thermal, "current_mc").unwrap().value,
        ProjectedValue::I32(20000),
        "转移所有权不得改变当前温度"
    );
    assert_eq!(
        replication(bob_thermal, "target_mc").unwrap().value,
        ProjectedValue::I32(20500),
        "转移所有权不得改变目标温度"
    );
    assert_close(presentation(bob_thermal, "setpoint_c").unwrap().value, 20.5);
    assert_eq!(bob_thermal.replication.len(), 2);
    assert_eq!(bob_thermal.presentation.len(), 2);

    alice.apply(&alice_after_frame);
    bob.apply(&bob_after_frame);

    // 用更高帧序号夹带旧代次实体也必须被拒绝。
    let stale_generation_frame = ObserverFrame {
        observer: alice.observer,
        session: alice.session,
        sequence: FrameSequence(alice_after_frame.sequence.get() + 1),
        kind: FrameKind::Incremental,
        updates: vec![ProjectedEntityUpdate::Full(alice_old.clone())],
    };
    assert!(matches!(
        alice.state.apply_frame(&stale_generation_frame),
        Err(ApplyError::StaleGeneration {
            entity: id,
            current: Some(current),
            incoming
        }) if id == entity
            && current == alice_after.generation
            && incoming == alice_old.generation
    ));
    assert!(matches!(
        bob.state.apply_frame(&stale_generation_frame),
        Err(ApplyError::WrongObserver { expected, actual })
            if expected == bob.observer && actual == alice.observer
    ));
    assert!(matches!(
        alice.state.apply_frame(&bob_after_frame),
        Err(ApplyError::WrongObserver { expected, actual })
            if expected == alice.observer && actual == bob.observer
    ));

    // 组件撤销同样递增代次并清空组件；两个客户端基线各自推进。
    assert!(host
        .dynamic
        .remove_component(&mut host.world, host.entity, THERMAL)
        .unwrap());
    let alice_component_gone = projection
        .refresh_observer(&host.world, alice.observer)
        .unwrap();
    let alice_without = full_entity(&alice_component_gone);
    assert!(alice_without.generation > alice_after.generation);
    assert!(alice_without.components.is_empty());
    let bob_component_gone = projection
        .refresh_observer(&host.world, bob.observer)
        .unwrap();
    let bob_without = full_entity(&bob_component_gone);
    assert!(bob_without.generation > bob_after.generation);
    assert!(bob_without.components.is_empty());

    alice.apply(&alice_component_gone);
    bob.apply(&bob_component_gone);
    assert!(alice.state.entity(entity).unwrap().components.is_empty());
    assert!(bob.state.entity(entity).unwrap().components.is_empty());
    let alice_idle = projection
        .refresh_observer(&host.world, alice.observer)
        .unwrap();
    assert!(alice_idle.updates.is_empty());
    alice.apply(&alice_idle);

    // 显式退订也立即撤销并递增代次，不影响仍订阅的 Bob。
    assert!(projection.unsubscribe(alice.observer, entity));
    let alice_unsubscribed_frame = projection
        .refresh_observer(&host.world, alice.observer)
        .unwrap();
    let alice_unsubscribed = removal(&alice_unsubscribed_frame);
    assert_eq!(alice_unsubscribed.id, entity);
    assert!(alice_unsubscribed.generation > alice_without.generation);
    alice.apply(&alice_unsubscribed_frame);
    assert!(alice.state.entity(entity).is_none());
    let bob_idle = projection
        .refresh_observer(&host.world, bob.observer)
        .unwrap();
    assert!(bob_idle.updates.is_empty());
    bob.apply(&bob_idle);
}

#[test]
fn entity_removal_and_reconnect_invalidate_old_sessions_and_generations() {
    let mut host = ProjectionHost::new();
    let entity = host.stable;
    let mut projection = host.projection();
    let mut alice = ConnectedClient::connect(&mut projection, ObserverId::new(10));
    let mut bob = ConnectedClient::connect(&mut projection, ObserverId::new(11));
    assert!(projection.subscribe(alice.observer, entity));
    assert!(projection.subscribe(bob.observer, entity));
    assert!(projection.set_owner(entity, Some(alice.observer)));

    let alice_initial_frame = projection
        .refresh_observer(&host.world, alice.observer)
        .unwrap();
    let alice_initial = full_entity(&alice_initial_frame).clone();
    let bob_initial_frame = projection
        .refresh_observer(&host.world, bob.observer)
        .unwrap();
    let bob_initial = full_entity(&bob_initial_frame).clone();
    alice.apply(&alice_initial_frame);
    bob.apply(&bob_initial_frame);
    let old_session = alice.session;

    // 断线：服务端清空 Alice 的订阅/所有权/基线；客户端断线后拒绝任何帧。
    projection.disconnect(alice.observer);
    alice.state.disconnect();
    assert!(alice.state.entity(entity).is_none());
    assert_eq!(alice.state.generation(entity), None);
    assert!(matches!(
        alice.state.apply_frame(&alice_initial_frame),
        Err(ApplyError::SessionNotEstablished { .. })
    ));
    let forged_before_handshake = ObserverFrame {
        observer: alice.observer,
        session: SessionId(9_999),
        sequence: FrameSequence(9_999),
        kind: FrameKind::Incremental,
        updates: vec![ProjectedEntityUpdate::Full(ProjectedEntity {
            id: entity,
            generation: VisibilityGeneration(9_999),
            components: alice_initial.components.clone(),
        })],
    };
    assert!(matches!(
        alice.state.apply_frame(&forged_before_handshake),
        Err(ApplyError::SessionNotEstablished { .. })
    ));

    // Bob 的独立基线不受 Alice 断线影响。
    let bob_idle = projection
        .refresh_observer(&host.world, bob.observer)
        .unwrap();
    assert!(bob_idle.updates.is_empty());
    bob.apply(&bob_idle);

    // 重连握手得到新会话；旧会话帧即便伪造更高序号/代次也被拒。
    let new_session = projection.connect(alice.observer).unwrap();
    assert_ne!(new_session, old_session);
    alice.session = new_session;
    alice.state.establish_session(new_session);
    let forged_old_session = ObserverFrame {
        observer: alice.observer,
        session: old_session,
        sequence: FrameSequence(9_999),
        kind: FrameKind::Incremental,
        updates: vec![ProjectedEntityUpdate::Full(ProjectedEntity {
            id: entity,
            generation: VisibilityGeneration(9_999),
            components: alice_initial.components.clone(),
        })],
    };
    assert!(matches!(
        alice.state.apply_frame(&forged_old_session),
        Err(ApplyError::SessionMismatch { expected, actual })
            if expected == new_session && actual == old_session
    ));
    assert!(matches!(
        alice.state.apply_frame(&alice_initial_frame),
        Err(ApplyError::SessionMismatch { .. })
    ));

    // 重连不继承旧订阅与所有权：空帧后仅重新订阅只得到 subscribers 字段。
    let reconnected_empty = projection
        .refresh_observer(&host.world, alice.observer)
        .unwrap();
    assert_eq!(reconnected_empty.session, new_session);
    assert!(reconnected_empty.updates.is_empty());
    alice.apply(&reconnected_empty);
    assert!(!projection.set_owner(entity, Some(ObserverId::new(77))));
    assert!(projection.subscribe(alice.observer, entity));
    let reconnected_sub_frame = projection
        .refresh_observer(&host.world, alice.observer)
        .unwrap();
    let reconnected_sub = full_entity(&reconnected_sub_frame);
    assert_eq!(reconnected_sub.id, entity);
    assert_eq!(
        reconnected_sub.generation.get(),
        1,
        "重连新会话不继承旧代次墓碑"
    );
    let reconnected_old = reconnected_sub.clone();
    let thermal_sub = thermal(reconnected_sub).unwrap();
    assert_eq!(
        replication(thermal_sub, "current_mc").unwrap().value,
        ProjectedValue::I32(20000)
    );
    assert!(replication(thermal_sub, "target_mc").is_none());
    assert!(presentation(thermal_sub, "setpoint_c").is_none());
    alice.apply(&reconnected_sub_frame);
    assert_eq!(alice.state.entity(entity), Some(reconnected_sub));

    // 重新授予所有权后正常工作，新会话内旧代次仍被拒绝。
    assert!(projection.set_owner(entity, Some(alice.observer)));
    let owner_frame = projection
        .refresh_observer(&host.world, alice.observer)
        .unwrap();
    let owner_entity = full_entity(&owner_frame);
    assert!(owner_entity.generation > reconnected_sub.generation);
    assert!(replication(thermal(owner_entity).unwrap(), "target_mc").is_some());
    alice.apply(&owner_frame);
    let stale_generation_frame = ObserverFrame {
        observer: alice.observer,
        session: new_session,
        sequence: FrameSequence(owner_frame.sequence.get() + 1),
        kind: FrameKind::Incremental,
        updates: vec![ProjectedEntityUpdate::Full(reconnected_old)],
    };
    assert!(matches!(
        alice.state.apply_frame(&stale_generation_frame),
        Err(ApplyError::StaleGeneration { .. })
    ));

    // 实体移除：两个观察者都收到移除消息、递增代次并删除本地实体。
    host.world.despawn(host.entity);
    let alice_removed_frame = projection
        .refresh_observer(&host.world, alice.observer)
        .unwrap();
    let alice_removed = removal(&alice_removed_frame).clone();
    assert_eq!(alice_removed.id, entity);
    assert!(alice_removed.generation > owner_entity.generation);
    let bob_removed_frame = projection
        .refresh_observer(&host.world, bob.observer)
        .unwrap();
    let bob_removed = removal(&bob_removed_frame).clone();
    assert_eq!(bob_removed.id, entity);
    assert!(bob_removed.generation > bob_initial.generation);

    alice.apply(&alice_removed_frame);
    bob.apply(&bob_removed_frame);
    assert!(alice.state.entity(entity).is_none());
    assert!(bob.state.entity(entity).is_none());
    assert_eq!(
        alice.state.generation(entity),
        Some(alice_removed.generation)
    );
    assert_eq!(bob.state.generation(entity), Some(bob_removed.generation));

    // 移除后即使新序号携带旧实体也不能复活。
    let stale_after_removal = ObserverFrame {
        observer: alice.observer,
        session: new_session,
        sequence: FrameSequence(alice_removed_frame.sequence.get() + 1),
        kind: FrameKind::Incremental,
        updates: vec![ProjectedEntityUpdate::Full(owner_entity.clone())],
    };
    assert!(matches!(
        alice.state.apply_frame(&stale_after_removal),
        Err(ApplyError::StaleGeneration {
            current: Some(current),
            incoming,
            ..
        }) if current == alice_removed.generation
            && incoming == owner_entity.generation
    ));
    let alice_idle = projection
        .refresh_observer(&host.world, alice.observer)
        .unwrap();
    assert!(alice_idle.updates.is_empty());
    alice.apply(&alice_idle);
    let bob_idle = projection
        .refresh_observer(&host.world, bob.observer)
        .unwrap();
    assert!(bob_idle.updates.is_empty());
    bob.apply(&bob_idle);
}

#[test]
fn missing_and_duplicate_ownership_fail_closed() {
    let mut host = ProjectionHost::new();
    let entity = host.stable;
    let mut projection = host.projection();
    let alice = ConnectedClient::connect(&mut projection, ObserverId::new(20));
    let bob = ConnectedClient::connect(&mut projection, ObserverId::new(21));
    assert!(projection.subscribe(alice.observer, entity));
    assert!(projection.subscribe(bob.observer, entity));

    // 缺失所有权：订阅者只看到 subscribers 字段。
    let alice_none_frame = projection
        .refresh_observer(&host.world, alice.observer)
        .unwrap();
    let alice_none = full_entity(&alice_none_frame);
    assert!(replication(thermal(alice_none).unwrap(), "target_mc").is_none());
    let bob_none_frame = projection
        .refresh_observer(&host.world, bob.observer)
        .unwrap();
    assert!(replication(thermal(full_entity(&bob_none_frame)).unwrap(), "target_mc").is_none());

    // 授权唯一所有者：Alice 获得 owner 字段并递增代次。
    let alice_before = alice_none.clone();
    assert!(projection.grant_owner(entity, alice.observer));
    let alice_owner_frame = projection
        .refresh_observer(&host.world, alice.observer)
        .unwrap();
    let alice_owner = full_entity(&alice_owner_frame);
    assert!(alice_owner.generation > alice_before.generation);
    assert_eq!(
        replication(thermal(alice_owner).unwrap(), "target_mc")
            .unwrap()
            .value,
        ProjectedValue::I32(20500)
    );
    // Bob 权限未受影响，自己的基线保持独立且无新更新。
    assert!(projection
        .refresh_observer(&host.world, bob.observer)
        .unwrap()
        .updates
        .is_empty());

    // 重复所有者：受限字段对所有观察者隐藏（拒绝优先），Alice 代次继续递增。
    assert!(projection.grant_owner(entity, bob.observer));
    let alice_conflict_frame = projection
        .refresh_observer(&host.world, alice.observer)
        .unwrap();
    let alice_conflict = full_entity(&alice_conflict_frame);
    assert!(alice_conflict.generation > alice_owner.generation);
    assert!(replication(thermal(alice_conflict).unwrap(), "target_mc").is_none());
    assert!(presentation(thermal(alice_conflict).unwrap(), "setpoint_c").is_none());

    // 撤销多余所有者后恢复唯一所有权，仍需新代次完整快照。
    assert!(projection.revoke_owner(entity, bob.observer));
    let alice_restored_frame = projection
        .refresh_observer(&host.world, alice.observer)
        .unwrap();
    let alice_restored = full_entity(&alice_restored_frame);
    assert!(alice_restored.generation > alice_conflict.generation);
    assert!(replication(thermal(alice_restored).unwrap(), "target_mc").is_some());
}

#[test]
fn views_definitions_and_world_belonging_are_validated() {
    let mut host = ProjectionHost::new();

    // 外部视图若来自把 owner 字段放宽为 subscribers 的另一份定义，必须拒绝挂接。
    let preflight = incubator_preflight();
    let widened_components =
        LAB_COMPONENTS.replace("\"audience\": \"owner\"", "\"audience\": \"subscribers\"");
    assert_ne!(widened_components, LAB_COMPONENTS);
    let widened_definition = preflight
        .compile_declarations(
            &[
                DeclarationFile::new("engine", "data/identity.jsonc", ENGINE_IDENTITY),
                DeclarationFile::new("lab", "data/components.jsonc", &widened_components),
                DeclarationFile::new("lab", "data/prototypes.jsonc", LAB_PROTOTYPES),
            ],
            &HostAuthorization::with_stable_entity_id(),
        )
        .unwrap();
    let widened_views = preflight
        .compile_views(
            &widened_definition,
            &[DeclarationFile::new(
                "lab",
                "views/thermal.jsonc",
                LAB_VIEWS,
            )],
        )
        .unwrap();
    let error = Projection::new(
        &mut host.world,
        host.compiled.definition(),
        &widened_views,
        &host.dynamic,
    )
    .err()
    .expect("放宽受众的视图不得通过校验");
    assert_eq!(
        error,
        ProjectionError::ViewFieldAudienceMismatch {
            component: "lab:thermal".to_string(),
            field: "target_mc".to_string(),
        }
    );

    // 定义与活跃 World 绑定不一致时必须拒绝，即使字段名/受众表面相同。
    let changed_components = LAB_COMPONENTS.replace("\"default\": 20000", "\"default\": 20001");
    let changed_definition = preflight
        .compile_declarations(
            &[
                DeclarationFile::new("engine", "data/identity.jsonc", ENGINE_IDENTITY),
                DeclarationFile::new("lab", "data/components.jsonc", &changed_components),
                DeclarationFile::new("lab", "data/prototypes.jsonc", LAB_PROTOTYPES),
            ],
            &HostAuthorization::with_stable_entity_id(),
        )
        .unwrap();
    let error = Projection::new(
        &mut host.world,
        &changed_definition,
        host.compiled.views(),
        &host.dynamic,
    )
    .err()
    .expect("不同定义不得复用既有 World 绑定");
    assert_eq!(
        error,
        ProjectionError::Dynamic(DynamicError::DefinitionMismatch)
    );

    // DynamicWorld 与无关 World 混用必须拒绝。
    let mut other_world = World::new();
    let error = Projection::new(
        &mut other_world,
        host.compiled.definition(),
        host.compiled.views(),
        &host.dynamic,
    )
    .err()
    .expect("跨 World 绑定必须被拒绝");
    assert_eq!(error, ProjectionError::Dynamic(DynamicError::CrossWorld));

    // 刷新阶段同样不能把投影与无关 World 混用。
    let mut projection = host.projection();
    let alice = ConnectedClient::connect(&mut projection, ObserverId::new(30));
    assert!(projection.subscribe(alice.observer, host.stable));
    let error = projection
        .refresh_observer(&other_world, alice.observer)
        .expect_err("无关 World 不得读取投影");
    assert_eq!(error, ProjectionError::Dynamic(DynamicError::CrossWorld));
}

#[test]
fn refresh_is_transactional_on_mid_frame_error() {
    let mut host = ProjectionHost::new();
    let entity_one = host.stable;
    let (_entity_two, stable_two) = host.spawn_subject();
    let mut projection = host.projection();
    let mut alice = ConnectedClient::connect(&mut projection, ObserverId::new(40));
    assert!(projection.subscribe(alice.observer, entity_one));
    assert!(projection.subscribe(alice.observer, stable_two));

    let initial_frame = projection
        .refresh_observer(&host.world, alice.observer)
        .unwrap();
    let initial_one = full_update_for(&initial_frame, entity_one)
        .expect("初始帧包含实体 1")
        .clone();
    alice.apply(&initial_frame);
    let initial_status = projection.delivery_status(alice.observer).unwrap();

    // 让实体 1 进入待撤销/授权变化状态，随后实体 2 的重复 ID 在帧中途报错。
    assert!(projection.grant_owner(entity_one, alice.observer));
    let duplicate = host.world.spawn(StableEntityId(stable_two.0)).id();
    let error = projection
        .refresh_observer(&host.world, alice.observer)
        .expect_err("重复稳定 ID 必须使刷新失败");
    assert_eq!(error, ProjectionError::DuplicateStableEntityId(stable_two));
    assert_eq!(
        projection.delivery_status(alice.observer).unwrap(),
        initial_status,
        "失败刷新不得推进帧序号或吞掉确认状态"
    );

    // 移除重复实体后，实体 1 的脏标记仍应存在并生成新代次完整快照。
    host.world.despawn(duplicate);
    let recovered_frame = projection
        .refresh_observer(&host.world, alice.observer)
        .unwrap();
    assert_eq!(
        recovered_frame.sequence,
        FrameSequence(initial_frame.sequence.get() + 1),
        "失败刷新不得消耗帧序号"
    );
    assert_eq!(recovered_frame.updates.len(), 1);
    let recovered =
        full_update_for(&recovered_frame, entity_one).expect("脏标记与基线必须整体回滚后保留");
    assert!(recovered.generation > initial_one.generation);
    assert_eq!(
        replication(thermal(recovered).unwrap(), "target_mc")
            .unwrap()
            .value,
        ProjectedValue::I32(20500)
    );
}

#[test]
fn monotonic_frame_sequence_prevents_same_generation_overwrite() {
    let mut host = ProjectionHost::new();
    let entity = host.stable;
    let mut projection = host.projection();
    let mut alice = ConnectedClient::connect(&mut projection, ObserverId::new(45));
    assert!(projection.subscribe(alice.observer, entity));
    assert!(projection.set_owner(entity, Some(alice.observer)));

    let frame_one = projection
        .refresh_observer(&host.world, alice.observer)
        .unwrap();
    let initial = full_entity(&frame_one).clone();
    alice.apply(&frame_one);

    // 值变化保持同一可见性代次，但帧序号必须递增。
    host.write_current(20250);
    let frame_two = projection
        .refresh_observer(&host.world, alice.observer)
        .unwrap();
    let updated = full_entity(&frame_two).clone();
    assert_eq!(updated.generation, initial.generation);
    assert_eq!(
        replication(thermal(&updated).unwrap(), "current_mc")
            .unwrap()
            .value,
        ProjectedValue::I32(20250)
    );
    alice.apply(&frame_two);

    // 同代次旧帧不能覆盖新值；重复帧同样被拒。
    assert!(matches!(
        alice.state.apply_frame(&frame_one),
        Err(ApplyError::StaleFrameSequence {
            last_applied: Some(last),
            incoming
        }) if last == frame_two.sequence && incoming == frame_one.sequence
    ));
    assert!(matches!(
        alice.state.apply_frame(&frame_two),
        Err(ApplyError::StaleFrameSequence { .. })
    ));
    let current = alice.state.entity(entity).unwrap();
    assert_eq!(
        replication(thermal(current).unwrap(), "current_mc")
            .unwrap()
            .value,
        ProjectedValue::I32(20250)
    );
    assert_eq!(alice.state.generation(entity), Some(initial.generation));
}

#[test]
fn incremental_gap_requires_full_resync_and_clears_old_state() {
    let mut host = ProjectionHost::new();
    let entity = host.stable;
    let mut projection = host.projection();
    let mut alice = ConnectedClient::connect(&mut projection, ObserverId::new(46));
    assert!(projection.subscribe(alice.observer, entity));
    assert!(projection.set_owner(entity, Some(alice.observer)));

    let frame_one = projection
        .refresh_observer(&host.world, alice.observer)
        .unwrap();
    let initial = full_entity(&frame_one).clone();
    alice.apply(&frame_one);

    host.write_current(20100);
    let frame_two = projection
        .refresh_observer(&host.world, alice.observer)
        .unwrap();
    host.write_current(20200);
    let frame_three = projection
        .refresh_observer(&host.world, alice.observer)
        .unwrap();
    assert_eq!(frame_three.kind, FrameKind::Incremental);

    // 跳号普通增量必须要求重同步，且不得改变本地值。
    assert!(matches!(
        alice.state.apply_frame(&frame_three),
        Err(ApplyError::ResyncRequired { expected, incoming })
            if expected == FrameSequence(frame_two.sequence.get())
                && incoming == frame_three.sequence
    ));
    assert_eq!(
        replication(
            thermal(alice.state.entity(entity).unwrap()).unwrap(),
            "current_mc"
        )
        .unwrap()
        .value,
        ProjectedValue::I32(20000)
    );

    // 构造一个连续增量，让本地多出一个服务端从未追踪过的旧实体。
    let extra = StableEntityId(entity.0 + 1000);
    let bridge = ObserverFrame {
        observer: alice.observer,
        session: alice.session,
        sequence: frame_two.sequence,
        kind: FrameKind::Incremental,
        updates: vec![
            ProjectedEntityUpdate::Full(initial.clone()),
            ProjectedEntityUpdate::Full(ProjectedEntity {
                id: extra,
                generation: VisibilityGeneration(1),
                components: initial.components.clone(),
            }),
        ],
    };
    alice.apply(&bridge);
    assert!(alice.state.entity(extra).is_some());

    // 显式全量重同步可跨序号间隙并清除帧外旧状态。
    let resync = projection
        .resync_observer(&host.world, alice.observer)
        .unwrap();
    assert_eq!(resync.kind, FrameKind::FullResync);
    assert!(resync.sequence > frame_three.sequence);
    let resync_entity = full_entity(&resync);
    assert_eq!(
        replication(thermal(resync_entity).unwrap(), "current_mc")
            .unwrap()
            .value,
        ProjectedValue::I32(20200)
    );
    alice.apply(&resync);
    assert!(alice.state.entity(extra).is_none());
    assert_eq!(
        replication(
            thermal(alice.state.entity(entity).unwrap()).unwrap(),
            "current_mc"
        )
        .unwrap()
        .value,
        ProjectedValue::I32(20200)
    );

    // 重同步后旧增量/乱序帧均不能回写。
    assert!(matches!(
        alice.state.apply_frame(&frame_two),
        Err(ApplyError::StaleFrameSequence { .. })
    ));
    assert!(matches!(
        alice.state.apply_frame(&frame_three),
        Err(ApplyError::StaleFrameSequence { .. })
    ));
}

#[test]
fn delivery_ack_and_resync_handle_lost_updates_and_revocations() {
    let mut host = ProjectionHost::new();
    let entity = host.stable;
    let mut projection = host.projection();
    let mut alice = ConnectedClient::connect(&mut projection, ObserverId::new(50));
    let mut bob = ConnectedClient::connect(&mut projection, ObserverId::new(51));
    assert!(projection.subscribe(alice.observer, entity));
    assert!(projection.subscribe(bob.observer, entity));
    assert!(projection.set_owner(entity, Some(alice.observer)));

    let frame_one = projection
        .refresh_observer(&host.world, alice.observer)
        .unwrap();
    let initial = full_entity(&frame_one).clone();
    alice.apply(&frame_one);

    // 已生成不等于已确认；错误会话/越界确认被拒绝。
    let status = projection.delivery_status(alice.observer).unwrap();
    assert_eq!(status.session, alice.session);
    assert_eq!(status.last_generated, Some(frame_one.sequence));
    assert_eq!(status.last_acknowledged, None);
    assert_eq!(status.unacknowledged_frames, 1);
    assert_eq!(
        projection
            .acknowledge(alice.observer, SessionId(9_999), frame_one.sequence)
            .unwrap_err(),
        ProjectionError::SessionMismatch {
            expected: alice.session,
            actual: SessionId(9_999),
        }
    );
    assert!(matches!(
        projection.acknowledge(
            alice.observer,
            alice.session,
            FrameSequence(frame_one.sequence.get() + 10)
        ),
        Err(ProjectionError::AckBeyondGenerated { .. })
    ));
    alice.ack(&mut projection, &frame_one);
    let acked = projection.delivery_status(alice.observer).unwrap();
    assert_eq!(acked.last_generated, Some(frame_one.sequence));
    assert_eq!(acked.last_acknowledged, Some(frame_one.sequence));
    assert_eq!(acked.unacknowledged_frames, 0);

    // 数值变化帧丢失且未确认：重同步发送完整授权状态，旧帧不能回写旧值。
    host.write_current(20250);
    let lost_value_frame = projection
        .refresh_observer(&host.world, alice.observer)
        .unwrap();
    assert_eq!(lost_value_frame.session, alice.session);
    assert!(lost_value_frame.sequence > frame_one.sequence);
    let lost_status = projection.delivery_status(alice.observer).unwrap();
    assert_eq!(lost_status.last_generated, Some(lost_value_frame.sequence));
    assert_eq!(lost_status.last_acknowledged, Some(frame_one.sequence));
    assert_eq!(lost_status.unacknowledged_frames, 1);

    let resync_value_frame = projection
        .resync_observer(&host.world, alice.observer)
        .unwrap();
    assert!(resync_value_frame.sequence > lost_value_frame.sequence);
    let resync_entity = full_entity(&resync_value_frame);
    assert_eq!(
        replication(thermal(resync_entity).unwrap(), "current_mc")
            .unwrap()
            .value,
        ProjectedValue::I32(20250)
    );
    assert_eq!(
        replication(thermal(resync_entity).unwrap(), "target_mc")
            .unwrap()
            .value,
        ProjectedValue::I32(20500)
    );
    assert_close(
        presentation(thermal(resync_entity).unwrap(), "temperature_c")
            .unwrap()
            .value,
        20.25,
    );
    assert_close(
        presentation(thermal(resync_entity).unwrap(), "setpoint_c")
            .unwrap()
            .value,
        20.5,
    );
    alice.apply(&resync_value_frame);
    assert!(matches!(
        alice.state.apply_frame(&lost_value_frame),
        Err(ApplyError::StaleFrameSequence { .. })
    ));
    assert_eq!(
        replication(
            thermal(alice.state.entity(entity).unwrap()).unwrap(),
            "current_mc"
        )
        .unwrap()
        .value,
        ProjectedValue::I32(20250)
    );

    // 所有权撤销帧丢失：重同步只发送当前授权结果，绝不重发已撤销字段。
    assert!(projection.set_owner(entity, Some(bob.observer)));
    let lost_revoke_frame = projection
        .refresh_observer(&host.world, alice.observer)
        .unwrap();
    assert!(!frame_exposes(&lost_revoke_frame, "target_mc"));
    assert!(!frame_exposes(&lost_revoke_frame, "setpoint_c"));
    // 新所有者尚未发送的授权帧也由重同步直接生成完整授权初值。
    let resync_grant_frame = projection
        .resync_observer(&host.world, bob.observer)
        .unwrap();
    assert!(frame_exposes(&resync_grant_frame, "target_mc"));
    assert!(frame_exposes(&resync_grant_frame, "setpoint_c"));
    bob.apply(&resync_grant_frame);
    assert!(replication(
        thermal(bob.state.entity(entity).unwrap()).unwrap(),
        "target_mc"
    )
    .is_some());
    let resync_revoke_frame = projection
        .resync_observer(&host.world, alice.observer)
        .unwrap();
    assert!(resync_revoke_frame.sequence > lost_revoke_frame.sequence);
    assert!(!frame_exposes(&resync_revoke_frame, "target_mc"));
    assert!(!frame_exposes(&resync_revoke_frame, "setpoint_c"));
    let revoked_entity = full_entity(&resync_revoke_frame);
    assert!(revoked_entity.generation > initial.generation);
    assert!(replication(thermal(revoked_entity).unwrap(), "target_mc").is_none());
    assert!(presentation(thermal(revoked_entity).unwrap(), "setpoint_c").is_none());
    alice.apply(&resync_revoke_frame);
    assert!(replication(
        thermal(alice.state.entity(entity).unwrap()).unwrap(),
        "target_mc"
    )
    .is_none());

    // 实体移除帧丢失：重同步只发送移除，不重发任何已撤销内容。
    host.world.despawn(host.entity);
    let lost_removal_frame = projection
        .refresh_observer(&host.world, alice.observer)
        .unwrap();
    let lost_removal = removal(&lost_removal_frame).clone();
    assert_eq!(lost_removal.id, entity);
    let resync_removal_frame = projection
        .resync_observer(&host.world, alice.observer)
        .unwrap();
    assert!(resync_removal_frame.sequence > lost_removal_frame.sequence);
    assert_eq!(resync_removal_frame.updates.len(), 1);
    assert!(matches!(
        resync_removal_frame.updates[0],
        ProjectedEntityUpdate::Removed(_)
    ));
    let resync_removed = removal(&resync_removal_frame);
    assert_eq!(resync_removed.id, entity);
    assert_eq!(resync_removed.generation, lost_removal.generation);
    assert!(!frame_exposes(&resync_removal_frame, "current_mc"));
    alice.apply(&resync_removal_frame);
    assert!(alice.state.entity(entity).is_none());
    assert_eq!(
        alice.state.generation(entity),
        Some(resync_removed.generation)
    );

    // 累计确认最新帧后所有挂起帧都被确认。
    alice.ack(&mut projection, &resync_removal_frame);
    let final_status = projection.delivery_status(alice.observer).unwrap();
    assert_eq!(
        final_status.last_generated,
        Some(resync_removal_frame.sequence)
    );
    assert_eq!(
        final_status.last_acknowledged,
        Some(resync_removal_frame.sequence)
    );
    assert_eq!(final_status.unacknowledged_frames, 0);
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

#[test]
fn wire_two_clients_emit_authorized_raw_bytes_and_refresh_catalog() {
    let mut host = ProjectionHost::new();
    let entity = host.stable;
    let mut projection = host.projection();
    let alice = ObserverId::new(60);
    let bob = ObserverId::new(61);
    let alice_session = projection.connect(alice).unwrap();
    let bob_session = projection.connect(bob).unwrap();
    assert!(projection.subscribe(alice, entity));
    assert!(projection.subscribe(bob, entity));
    assert!(projection.set_owner(entity, Some(alice)));

    let alice_handshake = projection.encode_handshake(alice, MAX_WIRE_BYTES).unwrap();
    let bob_handshake = projection.encode_handshake(bob, MAX_WIRE_BYTES).unwrap();
    let mut alice_rx = WireReceiver::new(alice, MAX_WIRE_BYTES);
    let mut bob_rx = WireReceiver::new(bob, MAX_WIRE_BYTES);
    assert!(matches!(
        alice_rx.receive(&alice_handshake).unwrap(),
        WireReceive::Handshake { session, catalog_version }
            if session == alice_session && catalog_version.get() == 1
    ));
    assert!(matches!(
        bob_rx.receive(&bob_handshake).unwrap(),
        WireReceive::Handshake { session, catalog_version }
            if session == bob_session && catalog_version.get() == 1
    ));

    let alice_catalog = alice_rx.catalog().unwrap();
    assert_eq!(alice_catalog.fields.len(), 2);
    assert!(alice_catalog.fields.iter().any(|field| {
        field.field_id == FieldId::new(2)
            && field.replication.as_deref() == Some("target_mc")
            && field
                .presentation
                .as_ref()
                .is_some_and(|presentation| presentation.alias == "setpoint_c")
    }));
    let bob_catalog = bob_rx.catalog().unwrap();
    assert_eq!(bob_catalog.fields.len(), 1);
    assert_eq!(bob_catalog.fields[0].field_id, FieldId::new(1));
    assert!(bob_catalog
        .fields
        .iter()
        .all(|field| field.field_id != FieldId::new(2)));

    let alice_frame = projection.refresh_observer(&host.world, alice).unwrap();
    let bob_frame = projection.refresh_observer(&host.world, bob).unwrap();
    let alice_initial_generation = full_entity(&alice_frame).generation;
    let bob_initial_generation = full_entity(&bob_frame).generation;
    let alice_bytes = projection
        .encode_frame_bytes(alice, &alice_frame, MAX_WIRE_BYTES)
        .unwrap();
    let bob_bytes = projection
        .encode_frame_bytes(bob, &bob_frame, MAX_WIRE_BYTES)
        .unwrap();

    // 真实出站字节核查：Bob 的握手/帧与 Alice 的数据帧都不携带未授权值、展示 float 或别名。
    let encoded_target_value = postcard::to_allocvec(&20500i32).unwrap();
    assert!(contains_bytes(&alice_bytes, &encoded_target_value));
    assert!(!contains_bytes(&bob_bytes, &encoded_target_value));
    assert!(!contains_bytes(&bob_handshake, &encoded_target_value));
    for forbidden in ["target_mc", "setpoint_c"] {
        assert!(!contains_bytes(&bob_handshake, forbidden.as_bytes()));
        assert!(!contains_bytes(&bob_bytes, forbidden.as_bytes()));
    }
    for alias in ["temperature_c", "setpoint_c", "target_mc"] {
        assert!(!contains_bytes(&alice_bytes, alias.as_bytes()));
        assert!(!contains_bytes(&bob_bytes, alias.as_bytes()));
    }
    let display_float = 20.5f32.to_le_bytes();
    assert!(!contains_bytes(&alice_bytes, &display_float));
    assert!(!contains_bytes(&bob_bytes, &display_float));

    assert!(matches!(
        alice_rx.receive(&alice_bytes).unwrap(),
        WireReceive::Frame {
            session,
            kind: FrameKind::Incremental,
            updates: 1,
            ..
        } if session == alice_session
    ));
    assert!(matches!(
        bob_rx.receive(&bob_bytes).unwrap(),
        WireReceive::Frame {
            session,
            kind: FrameKind::Incremental,
            updates: 1,
            ..
        } if session == bob_session
    ));
    let alice_entity = alice_rx.state().entity(entity).unwrap();
    assert_eq!(
        replication(thermal(alice_entity).unwrap(), "target_mc")
            .unwrap()
            .value,
        ProjectedValue::I32(20500)
    );
    let setpoint = presentation(thermal(alice_entity).unwrap(), "setpoint_c").unwrap();
    assert_close(setpoint.value, 20.5);
    assert_eq!(setpoint.raw_value, ProjectedValue::I32(20500));
    let bob_entity = bob_rx.state().entity(entity).unwrap();
    assert!(replication(thermal(bob_entity).unwrap(), "target_mc").is_none());
    assert!(presentation(thermal(bob_entity).unwrap(), "setpoint_c").is_none());
    assert_close(
        presentation(thermal(bob_entity).unwrap(), "temperature_c")
            .unwrap()
            .value,
        20.0,
    );

    // 转移所有权后目录随权限变化刷新版本；Bob 仅扩权不丢状态，
    // Alice 被撤权字段及其展示派生在目录刷新时立即清除。
    assert!(projection.set_owner(entity, Some(bob)));
    let alice_generation_before_catalog = alice_rx.state().entity(entity).unwrap().generation;
    let bob_state_before_catalog = bob_rx.state().clone();
    let alice_handshake_two = projection.encode_handshake(alice, MAX_WIRE_BYTES).unwrap();
    let bob_handshake_two = projection.encode_handshake(bob, MAX_WIRE_BYTES).unwrap();
    assert!(matches!(
        alice_rx.receive(&alice_handshake_two).unwrap(),
        WireReceive::Handshake { session, catalog_version }
            if session == alice_session && catalog_version.get() == 2
    ));
    assert!(matches!(
        bob_rx.receive(&bob_handshake_two).unwrap(),
        WireReceive::Handshake { session, catalog_version }
            if session == bob_session && catalog_version.get() == 2
    ));
    let alice_pruned = alice_rx
        .state()
        .entity(entity)
        .expect("目录撤权只清字段，不移除实体存在性");
    assert_eq!(alice_pruned.generation, alice_generation_before_catalog);
    assert!(replication(thermal(alice_pruned).unwrap(), "target_mc").is_none());
    assert!(presentation(thermal(alice_pruned).unwrap(), "setpoint_c").is_none());
    assert!(replication(thermal(alice_pruned).unwrap(), "current_mc").is_some());
    assert!(presentation(thermal(alice_pruned).unwrap(), "temperature_c").is_some());
    let alice_state_after_catalog = alice_rx.state().clone();
    assert_eq!(bob_rx.state(), &bob_state_before_catalog);
    assert_eq!(alice_rx.catalog().unwrap().fields.len(), 1);
    assert!(bob_rx
        .catalog()
        .unwrap()
        .fields
        .iter()
        .any(|field| field.field_id == FieldId::new(2)));

    // 目录版本已刷新，旧目录版本帧被拒绝且不改状态。
    assert!(matches!(
        alice_rx.receive(&alice_bytes),
        Err(WireError::CatalogVersionMismatch { expected, actual })
            if expected.get() == 2 && actual.get() == 1
    ));
    assert_eq!(alice_rx.state(), &alice_state_after_catalog);

    let alice_revoked_frame = projection.refresh_observer(&host.world, alice).unwrap();
    let bob_granted_frame = projection.refresh_observer(&host.world, bob).unwrap();
    let alice_revoked_bytes = projection
        .encode_frame_bytes(alice, &alice_revoked_frame, MAX_WIRE_BYTES)
        .unwrap();
    let bob_granted_bytes = projection
        .encode_frame_bytes(bob, &bob_granted_frame, MAX_WIRE_BYTES)
        .unwrap();
    assert!(!contains_bytes(&alice_revoked_bytes, &encoded_target_value));
    assert!(contains_bytes(&bob_granted_bytes, &encoded_target_value));
    alice_rx.receive(&alice_revoked_bytes).unwrap();
    bob_rx.receive(&bob_granted_bytes).unwrap();
    let alice_entity = alice_rx.state().entity(entity).unwrap();
    assert!(alice_entity.generation > alice_initial_generation);
    assert!(replication(thermal(alice_entity).unwrap(), "target_mc").is_none());
    assert!(presentation(thermal(alice_entity).unwrap(), "setpoint_c").is_none());
    let bob_entity = bob_rx.state().entity(entity).unwrap();
    assert!(bob_entity.generation > bob_initial_generation);
    let bob_setpoint = presentation(thermal(bob_entity).unwrap(), "setpoint_c").unwrap();
    assert_close(bob_setpoint.value, 20.5);
    assert_eq!(bob_setpoint.raw_value, ProjectedValue::I32(20500));
}

#[test]
fn wire_gap_out_of_order_and_resync_recovery() {
    let mut host = ProjectionHost::new();
    let entity = host.stable;
    let mut projection = host.projection();
    let alice = ObserverId::new(70);
    projection.connect(alice).unwrap();
    assert!(projection.subscribe(alice, entity));
    assert!(projection.set_owner(entity, Some(alice)));
    let handshake = projection.encode_handshake(alice, MAX_WIRE_BYTES).unwrap();
    let mut rx = WireReceiver::new(alice, MAX_WIRE_BYTES);
    rx.receive(&handshake).unwrap();

    let frame_one = projection.refresh_observer(&host.world, alice).unwrap();
    let bytes_one = projection
        .encode_frame_bytes(alice, &frame_one, MAX_WIRE_BYTES)
        .unwrap();
    rx.receive(&bytes_one).unwrap();
    host.write_current(20100);
    let frame_two = projection.refresh_observer(&host.world, alice).unwrap();
    let bytes_two = projection
        .encode_frame_bytes(alice, &frame_two, MAX_WIRE_BYTES)
        .unwrap();
    host.write_current(20200);
    let frame_three = projection.refresh_observer(&host.world, alice).unwrap();
    let bytes_three = projection
        .encode_frame_bytes(alice, &frame_three, MAX_WIRE_BYTES)
        .unwrap();

    assert!(matches!(
        rx.receive(&bytes_three),
        Err(WireError::Apply(ApplyError::ResyncRequired { expected, incoming }))
            if expected.get() == 2 && incoming.get() == 3
    ));
    assert_eq!(
        replication(
            thermal(rx.state().entity(entity).unwrap()).unwrap(),
            "current_mc"
        )
        .unwrap()
        .value,
        ProjectedValue::I32(20000)
    );

    let resync = projection.resync_observer(&host.world, alice).unwrap();
    assert_eq!(resync.kind, FrameKind::FullResync);
    let resync_bytes = projection
        .encode_frame_bytes(alice, &resync, MAX_WIRE_BYTES)
        .unwrap();
    assert!(matches!(
        rx.receive(&resync_bytes).unwrap(),
        WireReceive::Frame {
            kind: FrameKind::FullResync,
            ..
        }
    ));
    assert_eq!(
        replication(
            thermal(rx.state().entity(entity).unwrap()).unwrap(),
            "current_mc"
        )
        .unwrap()
        .value,
        ProjectedValue::I32(20200)
    );
    assert!(matches!(
        rx.receive(&bytes_two),
        Err(WireError::Apply(ApplyError::StaleFrameSequence { .. }))
    ));
    assert!(matches!(
        rx.receive(&bytes_three),
        Err(WireError::Apply(ApplyError::StaleFrameSequence { .. }))
    ));
    assert_eq!(
        replication(
            thermal(rx.state().entity(entity).unwrap()).unwrap(),
            "current_mc"
        )
        .unwrap()
        .value,
        ProjectedValue::I32(20200)
    );

    // 丢失移除帧后，全量重同步字节只含移除，接收端清除实体。
    host.world.despawn(host.entity);
    let lost_removal = projection.refresh_observer(&host.world, alice).unwrap();
    let lost_removal_bytes = projection
        .encode_frame_bytes(alice, &lost_removal, MAX_WIRE_BYTES)
        .unwrap();
    let resync_removal = projection.resync_observer(&host.world, alice).unwrap();
    let resync_removal_bytes = projection
        .encode_frame_bytes(alice, &resync_removal, MAX_WIRE_BYTES)
        .unwrap();
    assert!(!contains_bytes(&resync_removal_bytes, b"lab:thermal"));
    rx.receive(&resync_removal_bytes).unwrap();
    assert!(rx.state().entity(entity).is_none());
    assert!(matches!(
        rx.receive(&lost_removal_bytes),
        Err(WireError::Apply(ApplyError::StaleFrameSequence { .. }))
    ));
}

#[test]
fn wire_reconnect_clears_tombstones_and_refreshes_catalog() {
    let mut host = ProjectionHost::new();
    let entity = host.stable;
    let mut projection = host.projection();
    let alice = ObserverId::new(80);
    let session_one = projection.connect(alice).unwrap();
    assert!(projection.subscribe(alice, entity));
    assert!(projection.set_owner(entity, Some(alice)));
    let handshake_one = projection.encode_handshake(alice, MAX_WIRE_BYTES).unwrap();
    let mut rx = WireReceiver::new(alice, MAX_WIRE_BYTES);
    assert!(matches!(
        rx.receive(&handshake_one).unwrap(),
        WireReceive::Handshake { session, .. } if session == session_one
    ));
    let frame_one = projection.refresh_observer(&host.world, alice).unwrap();
    let bytes_one = projection
        .encode_frame_bytes(alice, &frame_one, MAX_WIRE_BYTES)
        .unwrap();
    rx.receive(&bytes_one).unwrap();
    assert!(rx.state().entity(entity).is_some());

    projection.disconnect(alice);
    rx.disconnect();
    let forged = encode_test_frame(
        alice.get(),
        session_one.get(),
        999,
        FrameKind::Incremental,
        1,
        vec![TestUpdate::Full {
            entity: entity.0,
            generation: 999,
            components: vec![TestComponent {
                component: "lab:thermal".to_string(),
                fields: vec![TestField {
                    field_id: 1,
                    value: TestValue::I32(9999),
                }],
            }],
        }],
    );
    assert_eq!(
        rx.receive(&forged).unwrap_err(),
        WireError::HandshakeRequired
    );
    assert_eq!(
        rx.receive(&bytes_one).unwrap_err(),
        WireError::HandshakeRequired
    );

    let session_two = projection.connect(alice).unwrap();
    assert!(session_two.get() > session_one.get());
    let handshake_two = projection.encode_handshake(alice, MAX_WIRE_BYTES).unwrap();
    assert!(matches!(
        rx.receive(&handshake_two).unwrap(),
        WireReceive::Handshake { session, catalog_version }
            if session == session_two && catalog_version.get() == 1
    ));
    assert!(rx.catalog().unwrap().fields.is_empty());
    assert_eq!(
        rx.receive(&handshake_one).unwrap_err(),
        WireError::StaleSession {
            incoming: session_one,
            highest: session_two,
        }
    );
    assert_eq!(
        rx.receive(&bytes_one).unwrap_err(),
        WireError::SessionMismatch {
            expected: session_two,
            actual: session_one,
        }
    );

    // 重连不继承旧授权；订阅后目录版本刷新，而新会话代次不继承旧墓碑。
    assert!(projection.subscribe(alice, entity));
    let sub_frame = projection.refresh_observer(&host.world, alice).unwrap();
    let sub_bytes = projection
        .encode_frame_bytes(alice, &sub_frame, MAX_WIRE_BYTES)
        .unwrap();
    assert!(matches!(
        rx.receive(&sub_bytes),
        Err(WireError::CatalogVersionMismatch { expected, actual })
            if expected.get() == 1 && actual.get() == 2
    ));
    let handshake_three = projection.encode_handshake(alice, MAX_WIRE_BYTES).unwrap();
    assert!(matches!(
        rx.receive(&handshake_three).unwrap(),
        WireReceive::Handshake { session, catalog_version }
            if session == session_two && catalog_version.get() == 2
    ));
    assert_eq!(rx.catalog().unwrap().fields.len(), 1);
    rx.receive(&sub_bytes).unwrap();
    let entity_state = rx.state().entity(entity).unwrap();
    assert_eq!(entity_state.generation.get(), 1);
    assert!(replication(thermal(entity_state).unwrap(), "target_mc").is_none());
    assert!(presentation(thermal(entity_state).unwrap(), "setpoint_c").is_none());
    assert_close(
        presentation(thermal(entity_state).unwrap(), "temperature_c")
            .unwrap()
            .value,
        20.0,
    );
}

#[test]
fn wire_bad_packets_budget_and_resync_recovery() {
    let mut host = ProjectionHost::new();
    let entity = host.stable;
    let mut projection = host.projection();
    let alice = ObserverId::new(90);
    let session = projection.connect(alice).unwrap();
    assert!(projection.subscribe(alice, entity));
    assert!(projection.set_owner(entity, Some(alice)));
    let handshake = projection.encode_handshake(alice, MAX_WIRE_BYTES).unwrap();
    let mut rx = WireReceiver::new(alice, MAX_WIRE_BYTES);
    rx.receive(&handshake).unwrap();
    let frame_one = projection.refresh_observer(&host.world, alice).unwrap();
    let bytes_one = projection
        .encode_frame_bytes(alice, &frame_one, MAX_WIRE_BYTES)
        .unwrap();
    rx.receive(&bytes_one).unwrap();
    projection
        .acknowledge(alice, session, frame_one.sequence)
        .unwrap();
    let baseline = rx.state().clone();

    // 截断、尾随字节、版本/魔数错误。
    assert!(matches!(
        rx.receive(&bytes_one[..bytes_one.len() / 2]),
        Err(WireError::Malformed(_))
    ));
    let mut trailing = bytes_one.clone();
    trailing.push(0);
    assert_eq!(
        rx.receive(&trailing).unwrap_err(),
        WireError::TrailingBytes(1)
    );
    let bad_version = encode_test_handshake_with(alice.get(), 1, 1, Vec::new(), VERSION + 1, MAGIC);
    assert!(matches!(
        rx.receive(&bad_version),
        Err(WireError::VersionMismatch { expected, actual })
            if expected == VERSION && actual == VERSION + 1
    ));
    let bad_magic = encode_test_handshake_with(alice.get(), 1, 1, Vec::new(), VERSION, MAGIC ^ 1);
    assert!(matches!(
        rx.receive(&bad_magic),
        Err(WireError::Malformed(_))
    ));

    // 重复目录字段、未授权字段、类型错误、重复字段、目录版本错、超预算。
    let duplicate_catalog = encode_test_handshake(
        alice.get(),
        session.get(),
        1,
        vec![
            TestCatalogField {
                component: "lab:thermal".to_string(),
                field_id: 1,
                value_type: WireValueType::I32,
                replication: Some("current_mc".to_string()),
                presentation: None,
            },
            TestCatalogField {
                component: "lab:thermal".to_string(),
                field_id: 1,
                value_type: WireValueType::I32,
                replication: Some("current_mc".to_string()),
                presentation: None,
            },
        ],
    );
    assert!(matches!(
        rx.receive(&duplicate_catalog),
        Err(WireError::DuplicateCatalogField { .. })
    ));
    let unauthorized_field = encode_test_frame(
        alice.get(),
        session.get(),
        2,
        FrameKind::Incremental,
        1,
        vec![TestUpdate::Full {
            entity: entity.0,
            generation: 2,
            components: vec![TestComponent {
                component: "lab:thermal".to_string(),
                fields: vec![TestField {
                    field_id: 99,
                    value: TestValue::I32(1),
                }],
            }],
        }],
    );
    assert!(matches!(
        rx.receive(&unauthorized_field),
        Err(WireError::UnauthorizedField { field_id, .. }) if field_id == FieldId::new(99)
    ));
    let type_mismatch = encode_test_frame(
        alice.get(),
        session.get(),
        2,
        FrameKind::Incremental,
        1,
        vec![TestUpdate::Full {
            entity: entity.0,
            generation: 2,
            components: vec![TestComponent {
                component: "lab:thermal".to_string(),
                fields: vec![TestField {
                    field_id: 1,
                    value: TestValue::Bool(true),
                }],
            }],
        }],
    );
    assert!(matches!(
        rx.receive(&type_mismatch),
        Err(WireError::TypeMismatch { .. })
    ));
    let duplicate_field = encode_test_frame(
        alice.get(),
        session.get(),
        2,
        FrameKind::Incremental,
        1,
        vec![TestUpdate::Full {
            entity: entity.0,
            generation: 2,
            components: vec![TestComponent {
                component: "lab:thermal".to_string(),
                fields: vec![
                    TestField {
                        field_id: 1,
                        value: TestValue::I32(20100),
                    },
                    TestField {
                        field_id: 1,
                        value: TestValue::I32(20200),
                    },
                ],
            }],
        }],
    );
    assert!(matches!(
        rx.receive(&duplicate_field),
        Err(WireError::DuplicateField { .. })
    ));
    let stale_catalog = encode_test_frame(
        alice.get(),
        session.get(),
        2,
        FrameKind::Incremental,
        999,
        vec![TestUpdate::Full {
            entity: entity.0,
            generation: 2,
            components: vec![TestComponent {
                component: "lab:thermal".to_string(),
                fields: vec![TestField {
                    field_id: 1,
                    value: TestValue::I32(20100),
                }],
            }],
        }],
    );
    assert!(matches!(
        rx.receive(&stale_catalog),
        Err(WireError::CatalogVersionMismatch { expected, actual })
            if expected.get() == 1 && actual.get() == 999
    ));
    let oversized = vec![0u8; MAX_WIRE_BYTES + 1];
    assert!(matches!(
        rx.receive(&oversized),
        Err(WireError::OverBudget { actual, limit })
            if actual == MAX_WIRE_BYTES + 1 && limit == MAX_WIRE_BYTES
    ));
    assert_eq!(rx.state(), &baseline);

    // 编码超限不吞撤权/确认：先撤销所有权，正常刷新生成新代次但用极小预算编码失败。
    assert!(projection.set_owner(entity, None));
    let revoked_frame = projection.refresh_observer(&host.world, alice).unwrap();
    let status_before_encode = projection.delivery_status(alice).unwrap();
    assert_eq!(
        status_before_encode.last_acknowledged,
        Some(frame_one.sequence)
    );
    assert!(matches!(
        projection.encode_frame_bytes(alice, &revoked_frame, 4),
        Err(WireError::OverBudget { limit: 4, .. })
    ));
    assert_eq!(
        projection.delivery_status(alice).unwrap(),
        status_before_encode
    );

    // 刷新目录（版本 2）并发送握手 + 全量重同步恢复，接收端清除已撤销字段。
    let handshake_two = projection.encode_handshake(alice, MAX_WIRE_BYTES).unwrap();
    assert!(matches!(
        rx.receive(&handshake_two).unwrap(),
        WireReceive::Handshake { catalog_version, .. } if catalog_version.get() == 2
    ));
    assert!(rx
        .catalog()
        .unwrap()
        .fields
        .iter()
        .all(|field| field.field_id != FieldId::new(2)));
    let resync = projection.resync_observer(&host.world, alice).unwrap();
    assert_eq!(resync.kind, FrameKind::FullResync);
    let resync_bytes = projection
        .encode_frame_bytes(alice, &resync, MAX_WIRE_BYTES)
        .unwrap();
    rx.receive(&resync_bytes).unwrap();
    let recovered = rx.state().entity(entity).unwrap();
    assert!(recovered.generation > full_entity(&frame_one).generation);
    assert!(replication(thermal(recovered).unwrap(), "target_mc").is_none());
    assert!(presentation(thermal(recovered).unwrap(), "setpoint_c").is_none());
    projection
        .acknowledge(alice, session, resync.sequence)
        .unwrap();
    let final_status = projection.delivery_status(alice).unwrap();
    assert_eq!(final_status.last_acknowledged, Some(resync.sequence));
    assert_eq!(final_status.unacknowledged_frames, 0);
}

#[test]
fn revoked_history_is_reclaimed_by_ack_boundary_and_reentry_stays_monotonic() {
    let mut host = ProjectionHost::new();
    let mut projection = host.projection();
    let alice = ObserverId::new(100);
    let session = projection.connect(alice).unwrap();
    let stable = host.stable;

    // 同一稳定 ID 离场并确认后，重入必须获得更高的单调代次，而不是回收回 1。
    assert!(projection.subscribe(alice, stable));
    let initial = projection.refresh_observer(&host.world, alice).unwrap();
    let initial_generation = full_entity(&initial).generation;
    projection
        .acknowledge(alice, session, initial.sequence)
        .unwrap();
    assert!(projection.unsubscribe(alice, stable));
    let removed = projection.refresh_observer(&host.world, alice).unwrap();
    let removal_generation = removal(&removed).generation;
    assert!(removal_generation > initial_generation);
    projection
        .acknowledge(alice, session, removed.sequence)
        .unwrap();

    assert!(projection.subscribe(alice, stable));
    let reentered = projection.refresh_observer(&host.world, alice).unwrap();
    let reentered_entity = full_entity(&reentered);
    assert!(
        reentered_entity.generation > removal_generation,
        "回收已确认历史后重入仍须分配更高代次"
    );
    projection
        .acknowledge(alice, session, reentered.sequence)
        .unwrap();
    assert!(projection.unsubscribe(alice, stable));
    let reentered_removed = projection.refresh_observer(&host.world, alice).unwrap();
    projection
        .acknowledge(alice, session, reentered_removed.sequence)
        .unwrap();

    // 连续 130 个不同实体离场并确认，超过单帧 128 更新上限后仍可正常全量重同步。
    for _ in 0..130 {
        let (entity, stable) = host.spawn_subject();
        assert!(projection.subscribe(alice, stable));
        let full = projection.refresh_observer(&host.world, alice).unwrap();
        assert_eq!(full.updates.len(), 1);
        projection
            .acknowledge(alice, session, full.sequence)
            .unwrap();
        assert!(projection.unsubscribe(alice, stable));
        host.world.despawn(entity);
        let removed = projection.refresh_observer(&host.world, alice).unwrap();
        assert!(matches!(
            removed.updates.as_slice(),
            [ProjectedEntityUpdate::Removed(removal)] if removal.id == stable
        ));
        projection
            .acknowledge(alice, session, removed.sequence)
            .unwrap();
    }
    let resync = projection.resync_observer(&host.world, alice).unwrap();
    assert!(
        resync.updates.is_empty(),
        "已确认的撤销历史不得残留进全量重同步：{:?}",
        resync.updates
    );
    let resync_bytes = projection
        .encode_frame_bytes(alice, &resync, MAX_WIRE_BYTES)
        .unwrap();
    assert!(!resync_bytes.is_empty());

    // 断线观察者的完整状态被回收，不再残留在投影器内。
    projection.disconnect(alice);
    assert!(!projection.is_connected(alice));
    assert!(!projection.observers.contains_key(&alice));
    assert!(projection.delivery_status(alice).is_none());
    assert!(projection.connect(alice).is_ok());
}

#[test]
fn wire_catalog_revocation_prunes_fields_immediately_and_accepts_same_generation_update() {
    let mut host = ProjectionHost::new();
    let entity = host.stable;
    let mut projection = host.projection();
    let alice = ObserverId::new(110);
    let bob = ObserverId::new(111);
    let alice_session = projection.connect(alice).unwrap();
    projection.connect(bob).unwrap();
    assert!(projection.subscribe(alice, entity));
    assert!(projection.set_owner(entity, Some(alice)));

    let handshake_one = projection.encode_handshake(alice, MAX_WIRE_BYTES).unwrap();
    let mut rx = WireReceiver::new(alice, MAX_WIRE_BYTES);
    rx.receive(&handshake_one).unwrap();
    let frame_one = projection.refresh_observer(&host.world, alice).unwrap();
    let initial = full_entity(&frame_one).clone();
    let bytes_one = projection
        .encode_frame_bytes(alice, &frame_one, MAX_WIRE_BYTES)
        .unwrap();
    rx.receive(&bytes_one).unwrap();
    assert!(replication(
        thermal(rx.state().entity(entity).unwrap()).unwrap(),
        "target_mc"
    )
    .is_some());
    assert!(presentation(
        thermal(rx.state().entity(entity).unwrap()).unwrap(),
        "setpoint_c"
    )
    .is_some());

    // 同会话撤权目录先到、后续数据帧尚未到达时，已撤权字段与展示派生立即消失。
    assert!(projection.set_owner(entity, Some(bob)));
    let handshake_two = projection.encode_handshake(alice, MAX_WIRE_BYTES).unwrap();
    assert!(matches!(
        rx.receive(&handshake_two).unwrap(),
        WireReceive::Handshake { session, catalog_version }
            if session == alice_session && catalog_version.get() == 2
    ));
    let pruned = rx
        .state()
        .entity(entity)
        .expect("目录撤权不得删除实体存在性");
    assert_eq!(pruned.generation, initial.generation);
    assert!(replication(thermal(pruned).unwrap(), "target_mc").is_none());
    assert!(presentation(thermal(pruned).unwrap(), "setpoint_c").is_none());
    assert!(replication(thermal(pruned).unwrap(), "current_mc").is_some());
    assert!(presentation(thermal(pruned).unwrap(), "temperature_c").is_some());

    // 保留实体存在性与原代次后，同代次更新仍被接受，不会误判过期代次。
    let same_generation_frame = encode_test_frame(
        alice.get(),
        alice_session.get(),
        2,
        FrameKind::Incremental,
        2,
        vec![TestUpdate::Full {
            entity: entity.0,
            generation: initial.generation.get(),
            components: vec![TestComponent {
                component: "lab:thermal".to_string(),
                fields: vec![TestField {
                    field_id: 1,
                    value: TestValue::I32(20300),
                }],
            }],
        }],
    );
    assert!(matches!(
        rx.receive(&same_generation_frame).unwrap(),
        WireReceive::Frame {
            sequence,
            kind: FrameKind::Incremental,
            updates: 1,
            ..
        } if sequence == FrameSequence(2)
    ));
    let updated = rx.state().entity(entity).unwrap();
    assert_eq!(updated.generation, initial.generation);
    assert_eq!(
        replication(thermal(updated).unwrap(), "current_mc")
            .unwrap()
            .value,
        ProjectedValue::I32(20300)
    );
    assert_close(
        presentation(thermal(updated).unwrap(), "temperature_c")
            .unwrap()
            .value,
        20.3,
    );
    assert!(replication(thermal(updated).unwrap(), "target_mc").is_none());
    assert!(presentation(thermal(updated).unwrap(), "setpoint_c").is_none());
}

#[test]
fn wire_packets_reject_cross_observer_handshakes_and_frames() {
    let mut host = ProjectionHost::new();
    let entity = host.stable;
    let mut projection = host.projection();
    let alice = ObserverId::new(120);
    let bob = ObserverId::new(121);
    let alice_session = projection.connect(alice).unwrap();
    let bob_session = projection.connect(bob).unwrap();
    assert!(projection.subscribe(alice, entity));
    assert!(projection.subscribe(bob, entity));
    assert!(projection.set_owner(entity, Some(alice)));

    let alice_handshake = projection.encode_handshake(alice, MAX_WIRE_BYTES).unwrap();
    let bob_handshake = projection.encode_handshake(bob, MAX_WIRE_BYTES).unwrap();
    let mut alice_rx = WireReceiver::new(alice, MAX_WIRE_BYTES);
    assert_eq!(
        alice_rx.receive(&bob_handshake).unwrap_err(),
        WireError::WrongObserver {
            expected: alice,
            actual: bob,
        }
    );
    assert!(alice_rx.catalog().is_none());
    assert!(matches!(
        alice_rx.receive(&alice_handshake).unwrap(),
        WireReceive::Handshake { session, .. } if session == alice_session
    ));

    let alice_frame = projection.refresh_observer(&host.world, alice).unwrap();
    let bob_frame = projection.refresh_observer(&host.world, bob).unwrap();
    let alice_bytes = projection
        .encode_frame_bytes(alice, &alice_frame, MAX_WIRE_BYTES)
        .unwrap();
    let bob_bytes = projection
        .encode_frame_bytes(bob, &bob_frame, MAX_WIRE_BYTES)
        .unwrap();
    let before = alice_rx.state().clone();
    assert_eq!(
        alice_rx.receive(&bob_bytes).unwrap_err(),
        WireError::WrongObserver {
            expected: alice,
            actual: bob,
        }
    );
    assert_eq!(alice_rx.state(), &before);
    assert!(matches!(
        alice_rx.receive(&alice_bytes).unwrap(),
        WireReceive::Frame {
            session,
            updates: 1,
            ..
        } if session == alice_session
    ));

    let mut bob_rx = WireReceiver::new(bob, MAX_WIRE_BYTES);
    assert_eq!(
        bob_rx.receive(&alice_handshake).unwrap_err(),
        WireError::WrongObserver {
            expected: bob,
            actual: alice,
        }
    );
    assert!(matches!(
        bob_rx.receive(&bob_handshake).unwrap(),
        WireReceive::Handshake { session, .. } if session == bob_session
    ));
    assert_eq!(
        bob_rx.receive(&alice_bytes).unwrap_err(),
        WireError::WrongObserver {
            expected: bob,
            actual: alice,
        }
    );
    assert!(matches!(
        bob_rx.receive(&bob_bytes).unwrap(),
        WireReceive::Frame {
            session,
            updates: 1,
            ..
        } if session == bob_session
    ));
}

fn test_full_update(entity: StableEntityId, generation: u64, value: i32) -> TestUpdate {
    TestUpdate::Full {
        entity: entity.0,
        generation,
        components: vec![TestComponent {
            component: "lab:thermal".to_string(),
            fields: vec![TestField {
                field_id: 1,
                value: TestValue::I32(value),
            }],
        }],
    }
}

struct ChunkedClient {
    host: ProjectionHost,
    projection: Projection,
    observer: ObserverId,
    session: SessionId,
    rx: WireReceiver,
    entities: Vec<(Entity, StableEntityId)>,
}

impl ChunkedClient {
    fn new(entity_count: usize) -> Self {
        let mut host = ProjectionHost::new();
        let mut entities = vec![(host.entity, host.stable)];
        for _ in 1..entity_count {
            entities.push(host.spawn_subject());
        }
        let mut projection = host.projection();
        let observer = ObserverId::new(300);
        let session = projection.connect(observer).unwrap();
        for (_, stable) in &entities {
            assert!(projection.subscribe(observer, *stable));
            assert!(projection.set_owner(*stable, Some(observer)));
        }
        let handshake = projection
            .encode_handshake(observer, MAX_WIRE_BYTES)
            .unwrap();
        let mut rx = WireReceiver::new(observer, MAX_WIRE_BYTES);
        assert!(matches!(
            rx.receive_chunked(&handshake).unwrap(),
            WireChunkReceive::Handshake {
                session: active,
                catalog_version,
            } if active == session && catalog_version.get() == 1
        ));
        let initial = projection.refresh_observer(&host.world, observer).unwrap();
        let chunks = projection
            .encode_frame_chunks(observer, &initial, MAX_WIRE_BYTES)
            .unwrap();
        let mut applied = false;
        for chunk in &chunks {
            match rx.receive_chunked(chunk).unwrap() {
                WireChunkReceive::Frame {
                    session: active,
                    sequence,
                    kind: FrameKind::Incremental,
                    updates,
                } => {
                    assert_eq!(active, session);
                    assert_eq!(sequence, initial.sequence);
                    assert_eq!(updates, entities.len());
                    assert!(!applied, "每帧只能返回一次 Frame 确认边界");
                    applied = true;
                }
                WireChunkReceive::ChunkPending { .. } => {}
                other => panic!("初始帧接收结果异常：{other:?}"),
            }
        }
        assert!(applied);
        assert_eq!(rx.pending_chunk_count(), 0);
        assert_eq!(rx.state().entities().count(), entities.len());
        Self {
            host,
            projection,
            observer,
            session,
            rx,
            entities,
        }
    }

    fn changed_frame_chunks(&mut self, budget: usize) -> (ObserverFrame, Vec<Vec<u8>>) {
        for (index, (entity, _)) in self.entities.iter().enumerate() {
            let value = 21_000 + i32::try_from(index).unwrap();
            self.host
                .dynamic
                .write_field(
                    &mut self.host.world,
                    *entity,
                    THERMAL,
                    FieldId::new(1),
                    FieldValue::I32(value),
                )
                .unwrap();
        }
        let frame = self
            .projection
            .refresh_observer(&self.host.world, self.observer)
            .unwrap();
        let chunks = self
            .projection
            .encode_frame_chunks(self.observer, &frame, budget)
            .unwrap();
        assert!(chunks.len() > 1, "测试预算必须触发分片");
        (frame, chunks)
    }

    fn current_value(&self, entity: StableEntityId) -> i32 {
        match replication(
            thermal(self.rx.state().entity(entity).unwrap()).unwrap(),
            "current_mc",
        )
        .unwrap()
        .value
        {
            ProjectedValue::I32(value) => value,
            other => panic!("期望 i32 当前温度，实际 {other:?}"),
        }
    }
}

#[test]
fn wire_chunked_over_128_entities_reassembles_out_of_order_incrementally() {
    let mut client = ChunkedClient::new(130);
    for (_, stable) in &client.entities {
        assert!(client.projection.unsubscribe(client.observer, *stable));
    }
    let handshake = client
        .projection
        .encode_handshake(client.observer, MAX_WIRE_BYTES)
        .unwrap();
    assert!(matches!(
        client.rx.receive_chunked(&handshake).unwrap(),
        WireChunkReceive::Handshake { catalog_version, .. } if catalog_version.get() == 2
    ));
    let removal_frame = client
        .projection
        .refresh_observer(&client.host.world, client.observer)
        .unwrap();
    assert!(removal_frame.updates.len() > MAX_WIRE_UPDATES);
    assert!(matches!(
        client
            .projection
            .encode_frame_bytes(client.observer, &removal_frame, MAX_WIRE_BYTES),
        Err(WireError::LimitExceeded("updates"))
    ));
    let chunks = client
        .projection
        .encode_frame_chunks(client.observer, &removal_frame, MAX_WIRE_BYTES)
        .unwrap();
    assert!(chunks.len() >= 2 && chunks.len() <= MAX_WIRE_CHUNKS);
    for chunk in &chunks {
        assert!(chunk.len() <= MAX_WIRE_BYTES);
    }
    let baseline = client.rx.state().clone();
    for chunk in chunks[1..].iter().rev() {
        let result = client.rx.receive_chunked(chunk).unwrap();
        assert!(matches!(result, WireChunkReceive::ChunkPending { .. }));
        assert_eq!(client.rx.state(), &baseline);
    }
    let final_result = client.rx.receive_chunked(chunks.first().unwrap()).unwrap();
    assert!(matches!(
        final_result,
        WireChunkReceive::Frame {
            session: active,
            sequence,
            kind: FrameKind::Incremental,
            updates,
        } if active == client.session
            && sequence == removal_frame.sequence
            && updates == removal_frame.updates.len()
    ));
    assert_eq!(client.rx.pending_chunk_count(), 0);
    assert_eq!(client.rx.state().entities().count(), 0);

    // 完整应用后再重复分片必须按旧序号拒绝且不修改状态。
    let after = client.rx.state().clone();
    assert!(matches!(
        client.rx.receive_chunked(&chunks[0]),
        Err(WireError::Apply(ApplyError::StaleFrameSequence { .. }))
    ));
    assert_eq!(client.rx.state(), &after);
    client
        .projection
        .acknowledge(client.observer, client.session, removal_frame.sequence)
        .unwrap();
    assert_eq!(
        client
            .projection
            .delivery_status(client.observer)
            .unwrap()
            .last_acknowledged,
        Some(removal_frame.sequence)
    );
}

#[test]
fn wire_chunked_over_128_entities_full_resync_splits_and_applies() {
    let mut client = ChunkedClient::new(130);
    let resync = client
        .projection
        .resync_observer(&client.host.world, client.observer)
        .unwrap();
    assert_eq!(resync.kind, FrameKind::FullResync);
    assert!(resync.updates.len() > MAX_WIRE_UPDATES);
    let chunks = client
        .projection
        .encode_frame_chunks(client.observer, &resync, MAX_WIRE_BYTES)
        .unwrap();
    assert!(chunks.len() >= 2 && chunks.len() <= MAX_WIRE_CHUNKS);
    for chunk in &chunks {
        assert!(chunk.len() <= MAX_WIRE_BYTES);
    }
    let baseline = client.rx.state().clone();
    for chunk in chunks.iter().skip(1) {
        let received = client.rx.receive_chunked(chunk).unwrap();
        assert!(matches!(received, WireChunkReceive::ChunkPending { .. }));
        assert_eq!(client.rx.state(), &baseline);
    }
    let received = client.rx.receive_chunked(&chunks[0]).unwrap();
    assert!(matches!(
        received,
        WireChunkReceive::Frame {
            session: active,
            sequence,
            kind: FrameKind::FullResync,
            updates,
        } if active == client.session
            && sequence == resync.sequence
            && updates == resync.updates.len()
    ));
    assert_eq!(client.rx.state().entities().count(), 130);
}

#[test]
fn wire_chunked_missing_chunks_never_partially_commit() {
    let mut client = ChunkedClient::new(8);
    let (frame, chunks) = client.changed_frame_chunks(128);
    let baseline = client.rx.state().clone();
    // 先喂首片和末片，故意缺中间片：一直只返回 Pending，状态完全不变。
    assert!(matches!(
        client.rx.receive_chunked(&chunks[0]).unwrap(),
        WireChunkReceive::ChunkPending { .. }
    ));
    let last = chunks.last().unwrap();
    if chunks.len() > 2 {
        assert!(matches!(
            client.rx.receive_chunked(last).unwrap(),
            WireChunkReceive::ChunkPending { .. }
        ));
    }
    assert_eq!(client.rx.state(), &baseline);
    assert_eq!(client.rx.pending_chunk_sequence(), Some(frame.sequence));
    assert!(client.rx.pending_chunk_count() >= 1);
    assert!(client.rx.state().entities().all(|entity| {
        entity
            .components
            .iter()
            .filter(|component| component.component == "lab:thermal")
            .all(|component| {
                component.replication.iter().all(|field| {
                    field.name != "current_mc" || field.value == ProjectedValue::I32(20000)
                })
            })
    }));
    // 补齐其余所有片后才一次性提交 8 条新值。
    let mut completed = 0usize;
    for (index, chunk) in chunks.iter().enumerate() {
        if index == 0 || (chunks.len() > 2 && index == chunks.len() - 1) {
            continue;
        }
        match client.rx.receive_chunked(chunk).unwrap() {
            WireChunkReceive::ChunkPending { .. } => {
                assert_eq!(client.rx.state(), &baseline);
            }
            WireChunkReceive::Frame {
                session: active,
                sequence,
                updates,
                ..
            } => {
                assert_eq!(active, client.session);
                assert_eq!(sequence, frame.sequence);
                assert_eq!(updates, client.entities.len());
                completed += 1;
            }
            other => panic!("意外接收结果：{other:?}"),
        }
    }
    assert_eq!(completed, 1);
    assert_eq!(client.rx.pending_chunk_count(), 0);
    for (index, (_, stable)) in client.entities.iter().enumerate() {
        assert_eq!(
            client.current_value(*stable),
            21_000 + i32::try_from(index).unwrap()
        );
    }
}

#[test]
fn wire_chunked_duplicate_mixed_and_corrupt_chunks_fail_cleanly() {
    let client = ChunkedClient::new(4);
    let baseline = client.rx.state().clone();
    let e0 = client.entities[0].1;
    let e1 = client.entities[1].1;
    let observer = client.observer.get();
    let session = client.session.get();
    let chunk0 = encode_test_chunk(
        observer,
        session,
        2,
        FrameKind::Incremental,
        1,
        0,
        2,
        2,
        vec![test_full_update(e0, 1, 22_000)],
    );
    let chunk1 = encode_test_chunk(
        observer,
        session,
        2,
        FrameKind::Incremental,
        1,
        1,
        2,
        2,
        vec![test_full_update(e1, 1, 22_100)],
    );

    // 重复分片：拒绝并清空暂存，绝不提交。
    let mut rx = client.rx.clone();
    assert!(matches!(
        rx.receive_chunked(&chunk0).unwrap(),
        WireChunkReceive::ChunkPending { .. }
    ));
    assert!(matches!(
        rx.receive_chunked(&chunk0),
        Err(WireError::DuplicateChunk { sequence, index: 0 }) if sequence == FrameSequence(2)
    ));
    assert_eq!(rx.pending_chunk_count(), 0);
    assert_eq!(rx.state(), &baseline);
    assert!(matches!(
        rx.receive_chunked(&chunk1).unwrap(),
        WireChunkReceive::ChunkPending { .. }
    ));
    assert_eq!(rx.state(), &baseline);

    // 混入不同序号的分片。
    let mut rx = client.rx.clone();
    assert!(matches!(
        rx.receive_chunked(&chunk0).unwrap(),
        WireChunkReceive::ChunkPending { .. }
    ));
    let other_sequence = encode_test_chunk(
        observer,
        session,
        3,
        FrameKind::Incremental,
        1,
        1,
        2,
        2,
        vec![test_full_update(e1, 1, 22_100)],
    );
    assert!(matches!(
        rx.receive_chunked(&other_sequence),
        Err(WireError::ChunkMismatch {
            expected_sequence,
            actual_sequence,
        }) if expected_sequence == FrameSequence(2) && actual_sequence == FrameSequence(3)
    ));
    assert_eq!(rx.pending_chunk_count(), 0);
    assert_eq!(rx.state(), &baseline);

    // 混入不同帧语义/分片总数的分片。
    for mixed in [
        encode_test_chunk(
            observer,
            session,
            2,
            FrameKind::FullResync,
            1,
            1,
            2,
            2,
            vec![test_full_update(e1, 1, 22_100)],
        ),
        encode_test_chunk(
            observer,
            session,
            2,
            FrameKind::Incremental,
            1,
            1,
            3,
            3,
            vec![test_full_update(e1, 1, 22_100)],
        ),
    ] {
        let mut rx = client.rx.clone();
        assert!(matches!(
            rx.receive_chunked(&chunk0).unwrap(),
            WireChunkReceive::ChunkPending { .. }
        ));
        assert!(matches!(
            rx.receive_chunked(&mixed),
            Err(WireError::ChunkMismatch { .. })
        ));
        assert_eq!(rx.pending_chunk_count(), 0);
        assert_eq!(rx.state(), &baseline);
    }

    // 混入其他观察者/会话/目录版本。
    let mut rx = client.rx.clone();
    assert!(matches!(
        rx.receive_chunked(&chunk0).unwrap(),
        WireChunkReceive::ChunkPending { .. }
    ));
    let wrong_observer = encode_test_chunk(
        observer + 1,
        session,
        2,
        FrameKind::Incremental,
        1,
        1,
        2,
        2,
        vec![test_full_update(e1, 1, 22_100)],
    );
    assert!(matches!(
        rx.receive_chunked(&wrong_observer),
        Err(WireError::WrongObserver { .. })
    ));
    assert_eq!(rx.pending_chunk_count(), 0);
    assert_eq!(rx.state(), &baseline);

    let mut rx = client.rx.clone();
    assert!(matches!(
        rx.receive_chunked(&chunk0).unwrap(),
        WireChunkReceive::ChunkPending { .. }
    ));
    let wrong_session = encode_test_chunk(
        observer,
        session + 1,
        2,
        FrameKind::Incremental,
        1,
        1,
        2,
        2,
        vec![test_full_update(e1, 1, 22_100)],
    );
    assert!(matches!(
        rx.receive_chunked(&wrong_session),
        Err(WireError::SessionMismatch { .. })
    ));
    assert_eq!(rx.pending_chunk_count(), 0);
    assert_eq!(rx.state(), &baseline);

    let mut rx = client.rx.clone();
    assert!(matches!(
        rx.receive_chunked(&chunk0).unwrap(),
        WireChunkReceive::ChunkPending { .. }
    ));
    let wrong_catalog = encode_test_chunk(
        observer,
        session,
        2,
        FrameKind::Incremental,
        2,
        1,
        2,
        2,
        vec![test_full_update(e1, 1, 22_100)],
    );
    assert!(matches!(
        rx.receive_chunked(&wrong_catalog),
        Err(WireError::CatalogVersionMismatch { .. })
    ));
    assert_eq!(rx.pending_chunk_count(), 0);
    assert_eq!(rx.state(), &baseline);

    // 损坏分片：尾随字节、未授权字段、跨片重复实体、非法分片元数据。
    let mut rx = client.rx.clone();
    assert!(matches!(
        rx.receive_chunked(&chunk0).unwrap(),
        WireChunkReceive::ChunkPending { .. }
    ));
    let mut trailing = chunk1.clone();
    trailing.push(0);
    assert_eq!(
        rx.receive_chunked(&trailing).unwrap_err(),
        WireError::TrailingBytes(1)
    );
    assert_eq!(rx.pending_chunk_count(), 0);
    assert_eq!(rx.state(), &baseline);

    let mut rx = client.rx.clone();
    assert!(matches!(
        rx.receive_chunked(&chunk0).unwrap(),
        WireChunkReceive::ChunkPending { .. }
    ));
    let truncated = &chunk1[..chunk1.len() / 2];
    assert!(rx.receive_chunked(truncated).is_err());
    assert_eq!(rx.pending_chunk_count(), 0);
    assert_eq!(rx.state(), &baseline);

    let unauthorized = encode_test_chunk(
        observer,
        session,
        2,
        FrameKind::Incremental,
        1,
        1,
        2,
        2,
        vec![TestUpdate::Full {
            entity: e1.0,
            generation: 1,
            components: vec![TestComponent {
                component: "lab:thermal".to_string(),
                fields: vec![TestField {
                    field_id: 99,
                    value: TestValue::I32(1),
                }],
            }],
        }],
    );
    let mut rx = client.rx.clone();
    assert!(matches!(
        rx.receive_chunked(&chunk0).unwrap(),
        WireChunkReceive::ChunkPending { .. }
    ));
    assert!(matches!(
        rx.receive_chunked(&unauthorized),
        Err(WireError::UnauthorizedField { field_id, .. }) if field_id == FieldId::new(99)
    ));
    assert_eq!(rx.pending_chunk_count(), 0);
    assert_eq!(rx.state(), &baseline);

    let duplicate_entity = encode_test_chunk(
        observer,
        session,
        2,
        FrameKind::Incremental,
        1,
        1,
        2,
        2,
        vec![test_full_update(e0, 1, 22_100)],
    );
    let mut rx = client.rx.clone();
    assert!(matches!(
        rx.receive_chunked(&chunk0).unwrap(),
        WireChunkReceive::ChunkPending { .. }
    ));
    assert!(matches!(
        rx.receive_chunked(&duplicate_entity),
        Err(WireError::DuplicateEntity(id)) if id == e0
    ));
    assert_eq!(rx.pending_chunk_count(), 0);
    assert_eq!(rx.state(), &baseline);

    let bad_index = encode_test_chunk(
        observer,
        session,
        2,
        FrameKind::Incremental,
        1,
        2,
        2,
        2,
        vec![test_full_update(e1, 1, 22_100)],
    );
    let mut rx = client.rx.clone();
    assert!(matches!(
        rx.receive_chunked(&chunk0).unwrap(),
        WireChunkReceive::ChunkPending { .. }
    ));
    assert!(matches!(
        rx.receive_chunked(&bad_index),
        Err(WireError::Malformed(_))
    ));
    assert_eq!(rx.pending_chunk_count(), 0);
    assert_eq!(rx.state(), &baseline);
}

#[test]
fn wire_chunked_disconnect_and_revocation_catalog_clear_fragments() {
    let mut client = ChunkedClient::new(16);
    let (_frame, chunks) = client.changed_frame_chunks(128);
    let baseline = client.rx.state().clone();
    assert!(matches!(
        client.rx.receive_chunked(&chunks[0]).unwrap(),
        WireChunkReceive::ChunkPending { .. }
    ));
    assert!(client.rx.pending_chunk_count() > 0);

    // 撤权导致公共目录版本变化：先清理暂存分片，再拒绝旧目录分片。
    for (_, stable) in &client.entities {
        assert!(client.projection.set_owner(*stable, None));
    }
    let handshake_two = client
        .projection
        .encode_handshake(client.observer, MAX_WIRE_BYTES)
        .unwrap();
    assert!(matches!(
        client.rx.receive_chunked(&handshake_two).unwrap(),
        WireChunkReceive::Handshake {
            catalog_version, ..
        } if catalog_version.get() == 2
    ));
    assert_eq!(client.rx.pending_chunk_count(), 0);
    assert_eq!(client.rx.pending_chunk_sequence(), None);
    let entity_before = client
        .rx
        .state()
        .entity(client.entities[0].1)
        .unwrap()
        .clone();
    assert!(replication(thermal(&entity_before).unwrap(), "target_mc").is_none());
    assert_eq!(
        replication(thermal(&entity_before).unwrap(), "current_mc")
            .unwrap()
            .value,
        ProjectedValue::I32(20000)
    );
    assert!(matches!(
        client.rx.receive_chunked(&chunks[1]),
        Err(WireError::CatalogVersionMismatch { .. })
    ));
    assert_eq!(client.rx.pending_chunk_count(), 0);

    // 新目录下暂存分片后断线：分片与会话/状态一并清理，旧片不再可用。
    let e0 = client.entities[0].1;
    let e1 = client.entities[1].1;
    let disconnect_chunk0 = encode_test_chunk(
        client.observer.get(),
        client.session.get(),
        3,
        FrameKind::FullResync,
        2,
        0,
        2,
        2,
        vec![test_full_update(e0, 2, 23_000)],
    );
    let disconnect_chunk1 = encode_test_chunk(
        client.observer.get(),
        client.session.get(),
        3,
        FrameKind::FullResync,
        2,
        1,
        2,
        2,
        vec![test_full_update(e1, 2, 23_100)],
    );
    assert!(matches!(
        client.rx.receive_chunked(&disconnect_chunk0).unwrap(),
        WireChunkReceive::ChunkPending { .. }
    ));
    client.rx.disconnect();
    assert_eq!(client.rx.pending_chunk_count(), 0);
    assert_eq!(client.rx.pending_chunk_sequence(), None);
    assert!(client.rx.state().session().is_none());
    assert_eq!(client.rx.state().entities().count(), 0);
    assert_eq!(
        client.rx.receive_chunked(&disconnect_chunk1).unwrap_err(),
        WireError::HandshakeRequired
    );
    assert_eq!(client.rx.pending_chunk_count(), 0);
    assert_ne!(client.rx.state(), &baseline);
}

#[test]
fn wire_chunked_encode_failure_preserves_pending_revocation_and_recovers() {
    let mut host = ProjectionHost::new();
    let entity = host.stable;
    let mut projection = host.projection();
    let alice = ObserverId::new(400);
    let session = projection.connect(alice).unwrap();
    assert!(projection.subscribe(alice, entity));
    assert!(projection.set_owner(entity, Some(alice)));
    let handshake = projection.encode_handshake(alice, MAX_WIRE_BYTES).unwrap();
    let mut rx = WireReceiver::new(alice, MAX_WIRE_BYTES);
    assert!(matches!(
        rx.receive_chunked(&handshake).unwrap(),
        WireChunkReceive::Handshake { .. }
    ));
    let frame_one = projection.refresh_observer(&host.world, alice).unwrap();
    let initial_generation = full_entity(&frame_one).generation;
    let chunks_one = projection
        .encode_frame_chunks(alice, &frame_one, MAX_WIRE_BYTES)
        .unwrap();
    assert_eq!(chunks_one.len(), 1, "合法旧单包仍保持单包兼容");
    assert!(matches!(
        rx.receive_chunked(&chunks_one[0]).unwrap(),
        WireChunkReceive::Frame {
            kind: FrameKind::Incremental,
            updates: 1,
            ..
        }
    ));
    projection
        .acknowledge(alice, session, frame_one.sequence)
        .unwrap();

    // 撤权后刷新生成新代次；极小预算/超总量导致的编码失败不得提交目录或吞掉撤权。
    assert!(projection.set_owner(entity, None));
    let revoked_frame = projection.refresh_observer(&host.world, alice).unwrap();
    assert!(!frame_exposes(&revoked_frame, "target_mc"));
    let status_before = projection.delivery_status(alice).unwrap();
    assert!(matches!(
        projection.encode_frame_chunks(alice, &revoked_frame, 4),
        Err(WireError::OverBudget { limit: 4, .. })
    ));
    assert_eq!(projection.delivery_status(alice).unwrap(), status_before);
    let mut oversized_frame = revoked_frame.clone();
    let template = revoked_frame.updates[0].clone();
    oversized_frame.updates = vec![template; MAX_WIRE_CHUNKED_UPDATES + 1];
    assert!(matches!(
        projection.encode_frame_chunks(alice, &oversized_frame, MAX_WIRE_BYTES),
        Err(WireError::LimitExceeded("updates"))
    ));
    assert_eq!(projection.delivery_status(alice).unwrap(), status_before);

    // 失败后重新握手仍是包含撤权的新目录版本，后续重同步可恢复且不重发已撤字段。
    let handshake_two = projection.encode_handshake(alice, MAX_WIRE_BYTES).unwrap();
    assert!(matches!(
        rx.receive_chunked(&handshake_two).unwrap(),
        WireChunkReceive::Handshake {
            catalog_version, ..
        } if catalog_version.get() == 2
    ));
    assert!(rx
        .catalog()
        .unwrap()
        .fields
        .iter()
        .all(|field| field.field_id != FieldId::new(2)));
    let resync = projection.resync_observer(&host.world, alice).unwrap();
    assert!(!frame_exposes(&resync, "target_mc"));
    let resync_chunks = projection
        .encode_frame_chunks(alice, &resync, MAX_WIRE_BYTES)
        .unwrap();
    assert_eq!(resync_chunks.len(), 1);
    assert!(matches!(
        rx.receive_chunked(&resync_chunks[0]).unwrap(),
        WireChunkReceive::Frame {
            kind: FrameKind::FullResync,
            ..
        }
    ));
    let recovered = rx.state().entity(entity).unwrap();
    assert!(recovered.generation > initial_generation);
    assert!(replication(thermal(recovered).unwrap(), "target_mc").is_none());
    assert!(presentation(thermal(recovered).unwrap(), "setpoint_c").is_none());
    projection
        .acknowledge(alice, session, resync.sequence)
        .unwrap();
    let final_status = projection.delivery_status(alice).unwrap();
    assert_eq!(final_status.last_acknowledged, Some(resync.sequence));
    assert_eq!(final_status.unacknowledged_frames, 0);
}
