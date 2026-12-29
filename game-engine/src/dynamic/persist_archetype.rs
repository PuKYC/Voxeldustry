//! M8 候选捕获路径：按 Bevy Archetype 缓存已排序的字段访问计划。
//!
//! 默认路径仍是 [`DynamicWorld::capture_entities`] 的逐实体参考实现；本文件提供
//! 可显式选择的 [`DynamicWorld::capture_entities_archetype_cached`]。缓存只在单次
//! 采集调用内构造，按 Bevy Archetype 缓存当前世界实时解析出的逻辑组件与字段访问
//! 计划，不跨 World、绑定或调用保存；所有拒绝校验与参考路径保持一致，成功结果
//! 与参考路径逐字节一致。

use std::collections::{BTreeMap, BTreeSet};

use bevy::ecs::resource::IsResource;
use bevy::ecs::world::World;

use crate::definition::{ComponentDefinition, FieldId, FieldValue, StableTypeId};
use crate::identity::StableEntityId;
use crate::snapshot::{
    ComponentSnapshot, EntitySnapshot, FieldSnapshot, FieldValue as SnapshotFieldValue,
    MAX_COMPONENTS_PER_ENTITY, MAX_ENTITIES, MAX_FIELDS_PER_COMPONENT,
};

use super::super::adapter::LocalComponent;
use super::super::layout::{self, FieldPlan, StoragePlan};
use super::super::{DynamicValue, DynamicWorld};
use super::{component_definitions, native_persistable, over_budget, PersistError};

struct FieldAccess<'a> {
    field_id: FieldId,
    plan: &'a FieldPlan,
}

enum TypeStorage<'a> {
    Native { fields: Vec<FieldId> },
    Dynamic { fields: Vec<FieldAccess<'a>> },
}

struct TypePlan<'a> {
    type_id: StableTypeId,
    local: LocalComponent,
    definition: &'a ComponentDefinition,
    storage: TypeStorage<'a>,
}

fn build_type_plans<'a>(
    schema: &'a super::super::Schema,
    definitions: &BTreeMap<StableTypeId, &'a ComponentDefinition>,
) -> Result<Vec<TypePlan<'a>>, PersistError> {
    let mut plans = Vec::with_capacity(schema.components.len());
    for (&type_id, binding) in &schema.components {
        let definition = definitions
            .get(&type_id)
            .copied()
            .ok_or(PersistError::UnknownComponent { type_id })?;
        let storage = match &binding.storage {
            StoragePlan::NativeIdentity { .. } => continue,
            StoragePlan::Native { .. } => {
                let mut fields: Vec<FieldId> =
                    definition.fields.values().map(|field| field.id).collect();
                fields.sort_unstable();
                TypeStorage::Native { fields }
            }
            StoragePlan::Dynamic(layout) => {
                let fields = layout
                    .fields
                    .iter()
                    .map(|(&field_id, plan)| FieldAccess { field_id, plan })
                    .collect();
                TypeStorage::Dynamic { fields }
            }
        };
        plans.push(TypePlan {
            type_id,
            local: binding.local,
            definition,
            storage,
        });
    }
    Ok(plans)
}

impl DynamicWorld {
    /// 显式选择候选路径：按 Bevy Archetype 缓存一次采集内的字段访问计划。
    ///
    /// 缓存仅存活于本次调用：对每个 Archetype 只探测一次逻辑组件存在性并复用已按
    /// `StableTypeId` / `FieldId` 排好序的计划，避免逐实体重复遍历全部逻辑类型与
    /// 重复字段排序。实体遍历顺序、校验顺序、拒绝错误与最终字节均与参考路径
    /// [`Self::capture_entities`] 一致。
    pub fn capture_entities_archetype_cached(
        &self,
        world: &World,
    ) -> Result<Vec<EntitySnapshot>, PersistError> {
        self.check_world(world).map_err(PersistError::Dynamic)?;
        let definitions = component_definitions(&self.schema);
        let registry = self.schema.native_registry();
        for (&type_id, binding) in &self.schema.components {
            if !matches!(&binding.storage, StoragePlan::Native { .. }) {
                continue;
            }
            let definition = definitions
                .get(&type_id)
                .ok_or(PersistError::UnknownComponent { type_id })?;
            if !native_persistable(definition, registry, type_id) {
                return Err(PersistError::NativePersistenceUnsupported { type_id });
            }
        }
        let type_plans = build_type_plans(&self.schema, &definitions)?;

        let mut seen_ids = BTreeSet::new();
        let mut captured = Vec::new();

        // 缓存严格局限本次采集调用与当前绑定 World，不保存到 DynamicWorld 或全局。
        for archetype in world.archetypes().iter() {
            let Some(sample) = archetype.entities().first() else {
                continue;
            };
            let sample_entity = sample.id();
            let present_components: Vec<&TypePlan<'_>> = type_plans
                .iter()
                .filter(|plan| plan.local.contains(world, sample_entity))
                .collect();
            let present_state = present_components.first().map(|plan| plan.type_id);

            for archetype_entity in archetype.entities() {
                let entity = archetype_entity.id();
                let entity_ref = world.entity(entity);
                let is_resource = entity_ref.contains::<IsResource>();
                let identity = entity_ref.get::<StableEntityId>().copied();

                if is_resource {
                    if let Some(id) = identity {
                        return Err(PersistError::ResourceEntityHasStableId(id));
                    }
                    if let Some(type_id) = present_state {
                        return Err(PersistError::ResourceEntityHasDynamicState { type_id });
                    }
                    continue;
                }

                let Some(id) = identity else {
                    if let Some(component) = present_state {
                        return Err(PersistError::MissingStableEntityId { component });
                    }
                    continue;
                };
                if id.0 == 0 {
                    return Err(PersistError::InvalidStableEntityId(id));
                }
                if !seen_ids.insert(id.0) {
                    return Err(PersistError::DuplicateStableEntityId(id));
                }
                if captured.len() >= MAX_ENTITIES {
                    return Err(over_budget("entities"));
                }

                let mut components = Vec::new();
                for plan in &present_components {
                    let type_id = plan.type_id;
                    let definition = plan.definition;
                    match &plan.storage {
                        TypeStorage::Native { fields } => {
                            if !definition.persist {
                                return Err(PersistError::NativePersistenceUnsupported { type_id });
                            }
                            if components.len() >= MAX_COMPONENTS_PER_ENTITY {
                                return Err(over_budget("components"));
                            }
                            if fields.len() > MAX_FIELDS_PER_COMPONENT {
                                return Err(over_budget("fields"));
                            }
                            let registry = registry
                                .ok_or(PersistError::NativePersistenceUnsupported { type_id })?;
                            let mut fields_snapshot = Vec::with_capacity(fields.len());
                            for &field_id in fields {
                                let value = registry
                                    .read_world(type_id, world, entity, field_id)
                                    .ok_or(PersistError::NativeReadFailed {
                                    type_id,
                                    field: field_id,
                                })?;
                                let value = match value {
                                    FieldValue::I32(value) => SnapshotFieldValue::I32(value),
                                    FieldValue::Bool(value) => SnapshotFieldValue::Bool(value),
                                };
                                fields_snapshot.push(FieldSnapshot { field_id, value });
                            }
                            components.push(ComponentSnapshot {
                                type_id,
                                version: definition.version,
                                fields: fields_snapshot,
                            });
                        }
                        TypeStorage::Dynamic { fields } => {
                            if !definition.persist {
                                return Err(PersistError::NonPersistentDynamicState { type_id });
                            }
                            if components.len() >= MAX_COMPONENTS_PER_ENTITY {
                                return Err(over_budget("components"));
                            }
                            if fields.len() > MAX_FIELDS_PER_COMPONENT {
                                return Err(over_budget("fields"));
                            }
                            let fields_snapshot = plan
                                .local
                                .with_bytes(world, entity, |bytes| {
                                    let mut fields_snapshot = Vec::with_capacity(fields.len());
                                    for access in fields {
                                        let field_id = access.field_id;
                                        let value = match layout::decode_field(
                                            access.plan,
                                            type_id,
                                            field_id,
                                            bytes,
                                        )
                                        .map_err(PersistError::Dynamic)?
                                        {
                                            DynamicValue::I32(value) => {
                                                SnapshotFieldValue::I32(value)
                                            }
                                            DynamicValue::Bool(value) => {
                                                SnapshotFieldValue::Bool(value)
                                            }
                                            DynamicValue::StableEntityId(_) => {
                                                return Err(PersistError::FieldTypeMismatch {
                                                    type_id,
                                                    field: field_id,
                                                });
                                            }
                                        };
                                        fields_snapshot.push(FieldSnapshot { field_id, value });
                                    }
                                    Ok::<_, PersistError>(fields_snapshot)
                                })
                                .ok_or(PersistError::AdapterRejected)??;
                            components.push(ComponentSnapshot {
                                type_id,
                                version: definition.version,
                                fields: fields_snapshot,
                            });
                        }
                    }
                }
                captured.push(EntitySnapshot { id, components });
            }
        }

        captured.sort_by_key(|entity| entity.id.0);
        Ok(captured)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::{compile, DeclarationFile, FrozenDefinition, HostAuthorization};
    use crate::dynamic::DynamicError;
    use crate::snapshot::GlobalSnapshot;
    use bevy::prelude::{App, MinimalPlugins, Resource};

    const ENGINE_IDENTITY: &str =
        include_str!("../../tests/fixtures/incubator/engine/data/identity.jsonc");
    const LAB_COMPONENTS: &str =
        include_str!("../../tests/fixtures/incubator/lab/data/components.jsonc");
    const LAB_PROTOTYPES: &str =
        include_str!("../../tests/fixtures/incubator/lab/data/prototypes.jsonc");

    const THERMAL: StableTypeId = StableTypeId::new(7001);
    const HEATER: StableTypeId = StableTypeId::new(7002);

    #[derive(Resource)]
    struct TestResource(u32);

    fn fixture_with_components(components: &str) -> FrozenDefinition {
        compile(
            &[
                DeclarationFile::new("engine", "data/identity.jsonc", ENGINE_IDENTITY),
                DeclarationFile::new("lab", "data/components.jsonc", components),
                DeclarationFile::new("lab", "data/prototypes.jsonc", LAB_PROTOTYPES),
            ],
            &HostAuthorization::with_stable_entity_id(),
        )
        .expect("共享温控夹具必须编译成功")
    }

    fn fixture() -> FrozenDefinition {
        fixture_with_components(LAB_COMPONENTS)
    }

    fn f(raw: u32) -> FieldId {
        FieldId::new(raw)
    }

    fn assert_paths_match(
        binding: &DynamicWorld,
        world: &World,
    ) -> Result<Vec<EntitySnapshot>, PersistError> {
        let reference = binding.capture_entities(world);
        let candidate = binding.capture_entities_archetype_cached(world);
        assert_eq!(
            candidate, reference,
            "Archetype 缓存候选路径必须与逐实体参考路径一致"
        );
        reference
    }

    #[test]
    fn archetype_cached_capture_covers_multiple_and_newly_added_archetypes() {
        let definition = fixture();
        let mut world = World::new();
        let binding = DynamicWorld::bind(&mut world, &definition).unwrap();
        let (first, first_id) = binding
            .spawn_from_prototype(&mut world, "lab:incubator")
            .unwrap();
        let (second, second_id) = binding
            .spawn_from_prototype(&mut world, "lab:incubator")
            .unwrap();
        binding
            .write_field(&mut world, first, THERMAL, f(1), FieldValue::I32(1234))
            .unwrap();
        binding
            .write_field(&mut world, second, HEATER, f(2), FieldValue::I32(777))
            .unwrap();

        let baseline = assert_paths_match(&binding, &world).unwrap();
        assert_eq!(
            baseline.iter().map(|entity| entity.id).collect::<Vec<_>>(),
            vec![first_id, second_id]
        );

        // 新增只带身份与 HEATER 的 Archetype。
        let partial = world.spawn(StableEntityId(10)).id();
        binding.add_component(&mut world, partial, HEATER).unwrap();
        binding
            .write_field(&mut world, partial, HEATER, f(2), FieldValue::I32(900))
            .unwrap();
        // 新增只带身份、没有任何动态组件的 Archetype。
        world.spawn(StableEntityId(11));

        let captured = assert_paths_match(&binding, &world).unwrap();
        assert_eq!(
            captured.iter().map(|entity| entity.id).collect::<Vec<_>>(),
            vec![first_id, second_id, StableEntityId(10), StableEntityId(11)]
        );
        assert!(captured.iter().all(|entity| entity
            .components
            .windows(2)
            .all(|pair| pair[0].type_id < pair[1].type_id)));
        assert!(captured
            .iter()
            .all(|entity| entity.components.iter().all(|component| component
                .fields
                .windows(2)
                .all(|pair| pair[0].field_id < pair[1].field_id))));
        assert_eq!(
            captured[2]
                .components
                .iter()
                .map(|component| component.type_id)
                .collect::<Vec<_>>(),
            vec![HEATER]
        );
        assert!(captured[3].components.is_empty());
    }

    #[test]
    fn archetype_cached_capture_tracks_remove_and_readd_across_calls() {
        let definition = fixture();
        let mut world = World::new();
        let binding = DynamicWorld::bind(&mut world, &definition).unwrap();
        let (entity, id) = binding
            .spawn_from_prototype(&mut world, "lab:incubator")
            .unwrap();

        let full = assert_paths_match(&binding, &world).unwrap();
        assert_eq!(full[0].id, id);
        assert_eq!(full[0].components.len(), 2);

        assert!(binding
            .remove_component(&mut world, entity, THERMAL)
            .unwrap());
        binding
            .write_field(&mut world, entity, HEATER, f(2), FieldValue::I32(400))
            .unwrap();
        let removed = assert_paths_match(&binding, &world).unwrap();
        assert_eq!(removed[0].components.len(), 1);
        assert_eq!(removed[0].components[0].type_id, HEATER);

        assert!(binding.add_component(&mut world, entity, THERMAL).unwrap());
        let readded = assert_paths_match(&binding, &world).unwrap();
        assert_eq!(readded[0].components.len(), 2);
        assert_eq!(
            readded[0]
                .components
                .iter()
                .map(|component| component.type_id)
                .collect::<Vec<_>>(),
            vec![THERMAL, HEATER]
        );
        assert_eq!(
            readded[0].components[0].fields[0].value,
            SnapshotFieldValue::I32(20000)
        );

        assert!(binding
            .remove_component(&mut world, entity, HEATER)
            .unwrap());
        assert!(binding
            .remove_component(&mut world, entity, THERMAL)
            .unwrap());
        let identity_only = assert_paths_match(&binding, &world).unwrap();
        assert!(identity_only[0].components.is_empty());

        assert!(binding.add_component(&mut world, entity, HEATER).unwrap());
        let readded_again = assert_paths_match(&binding, &world).unwrap();
        assert_eq!(
            readded_again[0]
                .components
                .iter()
                .map(|component| component.type_id)
                .collect::<Vec<_>>(),
            vec![HEATER]
        );
    }

    #[test]
    fn archetype_cached_capture_is_scoped_to_bound_world() {
        let definition = fixture();
        let mut world_a = World::new();
        let mut world_b = World::new();
        let binding_a = DynamicWorld::bind(&mut world_a, &definition).unwrap();
        let binding_b = DynamicWorld::bind_with_order(&mut world_b, &definition, true).unwrap();
        let (entity_a, _) = binding_a
            .spawn_from_prototype(&mut world_a, "lab:incubator")
            .unwrap();
        let (entity_b, _) = binding_b
            .spawn_from_prototype(&mut world_b, "lab:incubator")
            .unwrap();
        binding_a
            .write_field(&mut world_a, entity_a, THERMAL, f(1), FieldValue::I32(111))
            .unwrap();
        binding_b
            .write_field(&mut world_b, entity_b, THERMAL, f(1), FieldValue::I32(222))
            .unwrap();

        let captured_a = assert_paths_match(&binding_a, &world_a).unwrap();
        let captured_b = assert_paths_match(&binding_b, &world_b).unwrap();
        assert_ne!(captured_a, captured_b);

        let expected = Err(PersistError::Dynamic(DynamicError::CrossWorld));
        assert_eq!(binding_a.capture_entities(&world_b), expected);
        assert_eq!(
            binding_a.capture_entities_archetype_cached(&world_b),
            expected
        );
        assert_eq!(binding_b.capture_entities(&world_a), expected);
        assert_eq!(
            binding_b.capture_entities_archetype_cached(&world_a),
            expected
        );

        // 带资源实体的 App World 也必须与参考路径一致。
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.insert_resource(TestResource(7));
        let binding_app = DynamicWorld::bind(app.world_mut(), &definition).unwrap();
        let captured = assert_paths_match(&binding_app, app.world()).unwrap();
        assert!(captured.is_empty());
        let snapshot = GlobalSnapshot {
            tick: 0,
            fixed_hz: 60,
            next_entity_id: 1,
            definition: b"incubator-sim-def".to_vec(),
            modules: Vec::new(),
            entities: Vec::new(),
            rule_timers: Vec::new(),
            entered: Vec::new(),
        };
        binding_app
            .restore_entities(app.world_mut(), &snapshot)
            .unwrap();
        let (entity, id) = binding_app
            .spawn_from_prototype(app.world_mut(), "lab:incubator")
            .unwrap();
        binding_app
            .write_field(app.world_mut(), entity, HEATER, f(2), FieldValue::I32(321))
            .unwrap();
        let captured = assert_paths_match(&binding_app, app.world()).unwrap();
        assert_eq!(
            captured.iter().map(|entity| entity.id).collect::<Vec<_>>(),
            vec![id]
        );
        assert_eq!(
            app.world().resource::<TestResource>().0,
            7,
            "资源实体不能被误当作普通实体或破坏"
        );
    }

    #[test]
    fn archetype_cached_capture_matches_reference_for_error_cases() {
        let definition = fixture();

        let mut world = World::new();
        let binding = DynamicWorld::bind(&mut world, &definition).unwrap();
        world.spawn(StableEntityId(0));
        assert_eq!(
            assert_paths_match(&binding, &world),
            Err(PersistError::InvalidStableEntityId(StableEntityId(0)))
        );

        let mut world = World::new();
        let binding = DynamicWorld::bind(&mut world, &definition).unwrap();
        world.spawn(StableEntityId(5));
        world.spawn(StableEntityId(5));
        assert_eq!(
            assert_paths_match(&binding, &world),
            Err(PersistError::DuplicateStableEntityId(StableEntityId(5)))
        );

        let mut world = World::new();
        let binding = DynamicWorld::bind(&mut world, &definition).unwrap();
        let entity = world.spawn_empty().id();
        binding.add_component(&mut world, entity, THERMAL).unwrap();
        assert_eq!(
            assert_paths_match(&binding, &world),
            Err(PersistError::MissingStableEntityId { component: THERMAL })
        );

        let non_persistent = fixture_with_components(&LAB_COMPONENTS.replacen(
            "\"persist\": true",
            "\"persist\": false",
            1,
        ));
        let mut world = World::new();
        let binding = DynamicWorld::bind(&mut world, &non_persistent).unwrap();
        binding
            .spawn_from_prototype(&mut world, "lab:incubator")
            .unwrap();
        assert_eq!(
            assert_paths_match(&binding, &world),
            Err(PersistError::NonPersistentDynamicState { type_id: THERMAL })
        );

        let mut world = World::new();
        let binding = DynamicWorld::bind(&mut world, &definition).unwrap();
        let resource_entity = world
            .resource_entities()
            .iter()
            .map(|(_, entity)| entity)
            .next()
            .expect("ActiveBinding 资源实体必须存在");
        world.entity_mut(resource_entity).insert(StableEntityId(9));
        assert_eq!(
            assert_paths_match(&binding, &world),
            Err(PersistError::ResourceEntityHasStableId(StableEntityId(9)))
        );

        world.entity_mut(resource_entity).remove::<StableEntityId>();
        binding
            .add_component(&mut world, resource_entity, THERMAL)
            .unwrap();
        assert_eq!(
            assert_paths_match(&binding, &world),
            Err(PersistError::ResourceEntityHasDynamicState { type_id: THERMAL })
        );
    }
}
