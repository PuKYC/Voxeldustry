use bevy::prelude::{App, FixedPostUpdate, FixedUpdate, MinimalPlugins, PostUpdate, Time, World};
use bevy::time::Fixed;
use game_engine::definition::rules::HostRequestArgument;
use game_engine::definition::views::{ConvertOp, SampleMethod};
use game_engine::definition::{
    Access, ActionPlan, Audience, CompiledSimulation, DeclarationFile, Diagnostic, FieldId,
    FieldValue, HostAuthorization, RuleCapabilities, RulePhase, StableTypeId, TriggerPlan,
    ValueType,
};
use game_engine::dynamic::{DynamicValue, DynamicWorld};
use game_engine::identity::StableEntityId;
use game_engine::modding::{preflight_api4, ManifestInput};
use game_engine::projection::{
    ObserverId, ProjectedValue, Projection, PublicFieldDescriptor, WireReceive, WireReceiver,
    WireValueType, MAX_WIRE_BYTES,
};
use game_engine::simulation::{self, Budget};

use super::native::{read_health, read_hunger, restore_health, restore_hunger};
use super::*;
use crate::gameplay::survival::Hunger;
use crate::presentation::local_projection::{LocalProjection, LocalProjectionPlugin};
use crate::privacy::ExactHealth;

fn compile_core(
    declaration: &str,
    host: &HostAuthorization,
) -> Result<CompiledSimulation, Diagnostic> {
    let preflight =
        preflight_api4(&[trusted_core_manifest()]).expect("宿主可信 core 清单应预检成功");
    let views = [core_view_file()];
    preflight.compile_simulation(
        &[DeclarationFile::new(
            "core",
            CORE_DECLARATION_PATH,
            declaration,
        )],
        &[],
        &views,
        host,
        &RuleCapabilities::new(),
    )
}

#[test]
fn core_declaration_compiles_registered_health_and_hunger_read_only_fields() {
    let host = host_authorization().expect("生存原生注册应成功");
    let compiled = compile_core(CORE_SURVIVAL_DECLARATION, &host).expect("可信声明应编译成功");

    let health = compiled.definition().component(HEALTH_COMPONENT).unwrap();
    assert_eq!(health.type_id, StableTypeId::new(3));
    assert_eq!(health.type_id, HEALTH_TYPE_ID);
    assert_eq!(health.version, SURVIVAL_SCHEMA_VERSION);
    assert!(health.persist);
    assert_eq!(health.access, Access::ReadOnly);
    assert_eq!(
        health.binding.as_ref().map(|binding| binding.name.as_str()),
        Some(HEALTH_COMPONENT)
    );
    assert_eq!(health.fields.len(), 2);
    for (name, id) in [("current", HEALTH_CURRENT_ID), ("max", HEALTH_MAX_ID)] {
        let field = health.field(name).unwrap();
        assert_eq!(field.id, id);
        assert_eq!(field.value_type, ValueType::I32);
        assert_eq!(field.audience, Audience::ServerOnly);
        assert_eq!(field.default, None);
        assert_eq!(field.min, None);
        assert_eq!(field.max, None);
    }

    let hunger = compiled.definition().component(HUNGER_COMPONENT).unwrap();
    assert_eq!(hunger.type_id, StableTypeId::new(4));
    assert_eq!(hunger.type_id, HUNGER_TYPE_ID);
    assert_eq!(hunger.version, SURVIVAL_SCHEMA_VERSION);
    assert!(hunger.persist);
    assert_eq!(hunger.access, Access::ReadOnly);
    assert_eq!(
        hunger.binding.as_ref().map(|binding| binding.name.as_str()),
        Some(HUNGER_COMPONENT)
    );
    assert_eq!(hunger.field("current").unwrap().id, HUNGER_CURRENT_ID);
    assert_eq!(hunger.field("max").unwrap().id, HUNGER_MAX_ID);
    assert_eq!(hunger.field("current").unwrap().audience, Audience::Owner);
    assert_eq!(hunger.field("max").unwrap().audience, Audience::Owner);

    let view = compiled
        .views()
        .view(HUNGER_COMPONENT)
        .expect("可信 core 视图应只注册 owner 饥饿视图");
    assert!(compiled.views().view(HEALTH_COMPONENT).is_none());
    assert_eq!(
        view.replication
            .as_ref()
            .unwrap()
            .fields
            .iter()
            .map(|field| field.name.as_str())
            .collect::<Vec<_>>(),
        ["current", "max"]
    );
    for (source, alias) in [("current", "hunger_current"), ("max", "hunger_max")] {
        let presentation = view
            .presentation
            .as_ref()
            .unwrap()
            .fields
            .iter()
            .find(|field| field.source == source)
            .unwrap();
        assert_eq!(presentation.alias, alias);
        assert_eq!(presentation.audience, Audience::Owner);
        assert_eq!(presentation.convert, ConvertOp::ScaleF32 { factor: 1.0 });
        assert_eq!(presentation.sample, SampleMethod::Step);
    }

    let registry = compiled.native_registry();
    assert_eq!(
        registry.spec_by_binding(HEALTH_COMPONENT).unwrap().type_id,
        HEALTH_TYPE_ID
    );
    assert_eq!(
        registry.spec_by_binding(HUNGER_COMPONENT).unwrap().type_id,
        HUNGER_TYPE_ID
    );
    assert!(registry
        .spec_by_binding(HEALTH_COMPONENT)
        .unwrap()
        .is_persistent());
    assert!(registry
        .spec_by_binding(HUNGER_COMPONENT)
        .unwrap()
        .is_persistent());
    assert!(registry.spec_by_binding("core:missing").is_none());

    let mut world = World::new();
    let bindings = registry.register_world(&mut world);
    assert_eq!(
        bindings.component_id_in(&world, HEALTH_TYPE_ID),
        world.component_id::<ExactHealth>()
    );
    assert_eq!(
        bindings.component_id_in(&world, HUNGER_TYPE_ID),
        world.component_id::<Hunger>()
    );
    let other_world = World::new();
    assert_eq!(bindings.component_id_in(&other_world, HEALTH_TYPE_ID), None);
    let entity = world
        .spawn((
            ExactHealth {
                current: -3,
                max: 10,
            },
            Hunger::new(4, 10).unwrap(),
        ))
        .id();
    assert_eq!(
        registry.read_world(HEALTH_TYPE_ID, &world, entity, HEALTH_CURRENT_ID),
        Some(FieldValue::I32(-3))
    );
    assert_eq!(
        registry.read_world_by_binding(HEALTH_COMPONENT, &world, entity, HEALTH_MAX_ID),
        Some(FieldValue::I32(10))
    );
    assert_eq!(
        registry.read_world(HUNGER_TYPE_ID, &world, entity, HUNGER_CURRENT_ID),
        Some(FieldValue::I32(4))
    );
    assert_eq!(
        registry.read_world(HUNGER_TYPE_ID, &world, entity, FieldId::new(99)),
        None
    );
    let entity_ref = world.get_entity(entity).unwrap();
    let filtered = bevy::ecs::world::FilteredEntityRef::from(entity_ref);
    assert_eq!(
        registry.read_filtered(HUNGER_TYPE_ID, filtered, HUNGER_MAX_ID),
        Some(FieldValue::I32(10))
    );
}

#[test]
fn compiled_persistence_requires_complete_native_field_exposure() {
    let host = host_authorization().expect("生存原生注册应成功");
    let complete = compile_core(CORE_SURVIVAL_DECLARATION, &host).expect("完整字段声明应编译成功");
    for component_id in [HEALTH_COMPONENT, HUNGER_COMPONENT] {
        let component = complete.definition().component(component_id).unwrap();
        assert!(component.persist);
        assert_eq!(component.fields.len(), 2);
        let spec = complete
            .native_registry()
            .spec_by_binding(component_id)
            .unwrap();
        assert!(spec.is_persistent());
        assert_eq!(spec.fields.len(), 2);
    }

    let missing_health_max = CORE_SURVIVAL_DECLARATION.replacen(
        "\"expose\": [\"current\", \"max\"]",
        "\"expose\": [\"current\"]",
        1,
    );
    assert_ne!(missing_health_max, CORE_SURVIVAL_DECLARATION);
    let partial = compile_core(&missing_health_max, &host).expect("字段子集声明仍应可编译");
    let health = partial.definition().component(HEALTH_COMPONENT).unwrap();
    assert!(!health.persist);
    assert_eq!(health.fields.len(), 1);
    assert!(health.field("current").is_some());
    assert!(health.field("max").is_none());
    let health_spec = partial
        .native_registry()
        .spec_by_binding(HEALTH_COMPONENT)
        .unwrap();
    assert!(!health_spec.is_persistent());
    assert_eq!(health_spec.fields.len(), 1);
    assert_eq!(health_spec.fields[0].name, "current");
    let hunger = partial.definition().component(HUNGER_COMPONENT).unwrap();
    assert!(hunger.persist);
    assert!(partial
        .native_registry()
        .spec_by_binding(HUNGER_COMPONENT)
        .unwrap()
        .is_persistent());
}

#[test]
fn trusted_core_dynamic_health_and_hunger_reuse_existing_host_specs_and_storage() {
    let host = host_authorization().expect("生存原生注册应成功");
    let declaration = r#"{
      "components": [
        {
          "id": "core:health",
          "type_id": 3,
          "version": 1,
          "persist": true,
          "fields": {
            "current": { "id": 1, "type": "i32", "default": 10 },
            "max": { "id": 2, "type": "i32", "default": 10 }
          }
        },
        {
          "id": "core:hunger",
          "type_id": 4,
          "version": 1,
          "persist": true,
          "fields": {
            "current": { "id": 1, "type": "i32", "default": 10, "audience": "owner" },
            "max": { "id": 2, "type": "i32", "default": 10, "audience": "owner" }
          }
        }
      ]
    }"#;
    let compiled = compile_core(declaration, &host).expect("动态核心组件应获宿主精确授权");
    for (component_id, type_id, audience) in [
        (HEALTH_COMPONENT, HEALTH_TYPE_ID, Audience::ServerOnly),
        (HUNGER_COMPONENT, HUNGER_TYPE_ID, Audience::Owner),
    ] {
        let component = compiled.definition().component(component_id).unwrap();
        assert_eq!(component.type_id, type_id);
        assert_eq!(component.version, SURVIVAL_SCHEMA_VERSION);
        assert!(component.persist);
        assert_eq!(component.access, Access::ReadWrite);
        assert!(component.binding.is_none());
        assert_eq!(component.field("current").unwrap().id, FieldId::new(1));
        assert_eq!(component.field("max").unwrap().id, FieldId::new(2));
        assert_eq!(
            component.field("current").unwrap().value_type,
            ValueType::I32
        );
        assert_eq!(component.field("max").unwrap().value_type, ValueType::I32);
        assert_eq!(component.field("current").unwrap().audience, audience);
        assert_eq!(component.field("max").unwrap().audience, audience);
    }
    let registry = compiled.native_registry();
    assert!(registry.spec_by_binding(HEALTH_COMPONENT).is_none());
    assert!(registry.spec_by_binding(HUNGER_COMPONENT).is_none());
    assert!(registry.spec_by_component_id(HEALTH_COMPONENT).is_none());
    assert!(registry.spec_by_component_id(HUNGER_COMPONENT).is_none());
    assert!(registry.spec_by_type_id(HEALTH_TYPE_ID).is_none());
    assert!(registry.spec_by_type_id(HUNGER_TYPE_ID).is_none());
    assert_eq!(registry.specs().count(), 0);

    let mut world = World::new();
    let dynamic = DynamicWorld::bind_compiled(&mut world, &compiled).unwrap();
    let entity = world.spawn_empty().id();
    assert!(dynamic
        .add_component(&mut world, entity, HEALTH_TYPE_ID)
        .unwrap());
    assert_eq!(
        dynamic
            .read_field(&world, entity, HEALTH_TYPE_ID, HEALTH_CURRENT_ID)
            .unwrap(),
        DynamicValue::I32(10)
    );
    dynamic
        .write_field(
            &mut world,
            entity,
            HEALTH_TYPE_ID,
            HEALTH_CURRENT_ID,
            FieldValue::I32(3),
        )
        .unwrap();
    dynamic
        .write_field(
            &mut world,
            entity,
            HEALTH_TYPE_ID,
            HEALTH_MAX_ID,
            FieldValue::I32(20),
        )
        .unwrap();
    assert_eq!(
        dynamic
            .read_field(&world, entity, HEALTH_TYPE_ID, HEALTH_CURRENT_ID)
            .unwrap(),
        DynamicValue::I32(3)
    );
    assert_eq!(
        dynamic
            .read_field(&world, entity, HEALTH_TYPE_ID, HEALTH_MAX_ID)
            .unwrap(),
        DynamicValue::I32(20)
    );
    assert!(world.get::<ExactHealth>(entity).is_none());
    assert!(world.get::<Hunger>(entity).is_none());
}

#[test]
fn core_namespace_requires_trusted_core_input_and_core_declaration_requires_trust() {
    let forged = preflight_api4(&[ManifestInput::new(
        "mods/core/mod.json",
        CORE_MODULE_MANIFEST,
    )])
    .unwrap_err();
    assert_eq!(forged.package, "core");
    assert_eq!(forged.field, "id");
    assert!(
        forged.message.contains("core") && forged.message.contains("宿主"),
        "{forged}"
    );

    let trusted = preflight_api4(&[trusted_core_manifest()]).unwrap();
    assert!(trusted.trusted_core_present());
    assert!(!trusted.trusted_engine_present());
    assert!(trusted.manifest("core").unwrap().trusted_core);
    assert!(!trusted.manifest("core").unwrap().trusted_engine);
    assert!(trusted
        .check_declaration_reference("core", "core:health")
        .is_ok());

    let lab_manifest = r#"{"id":"lab","version":1,"engine_api":4}"#;
    let without_core = preflight_api4(&[ManifestInput::new("lab/mod.json", lab_manifest)]).unwrap();
    let missing = without_core
        .check_declaration_reference("lab", "core:health")
        .unwrap_err();
    assert!(
        missing.message.contains("core") && missing.message.contains("宿主可信"),
        "{missing}"
    );

    let with_core_no_dependency = preflight_api4(&[
        trusted_core_manifest(),
        ManifestInput::new("mods/lab/mod.json", lab_manifest),
    ])
    .unwrap();
    let no_dependency = with_core_no_dependency
        .check_declaration_reference("lab", "core:health")
        .unwrap_err();
    assert_eq!(no_dependency.field, "reference");
    assert!(no_dependency.message.contains("硬依赖"), "{no_dependency}");

    let with_core_dependency = preflight_api4(&[
        trusted_core_manifest(),
        ManifestInput::new(
            "mods/lab/mod.json",
            r#"{"id":"lab","version":1,"engine_api":4,"load_after":["core"]}"#,
        ),
    ])
    .unwrap();
    assert!(with_core_dependency
        .check_declaration_reference("lab", "core:health")
        .is_ok());

    let forged_file = without_core
        .compile_declarations(
            &[DeclarationFile::new(
                "core",
                CORE_DECLARATION_PATH,
                CORE_SURVIVAL_DECLARATION,
            )],
            &host_authorization().unwrap(),
        )
        .unwrap_err();
    assert_eq!(forged_file.package, "core");
    assert!(forged_file.message.contains("宿主可信"), "{forged_file}");
}

#[test]
fn generic_native_declarations_are_limited_to_authorized_bind_id_and_expose_subset() {
    let host = host_authorization().unwrap();

    let unauthorized_bind = CORE_SURVIVAL_DECLARATION.replace(
        "\"bind\": \"core:health\"",
        "\"bind\": \"core:health_forged\"",
    );
    let error = compile_core(&unauthorized_bind, &host).unwrap_err();
    assert_eq!(error.field, "components[0].bind");
    assert!(error.message.contains("未获宿主授权"), "{error}");

    let wrong_id =
        CORE_SURVIVAL_DECLARATION.replace("\"id\": \"core:health\"", "\"id\": \"core:other\"");
    let error = compile_core(&wrong_id, &host).unwrap_err();
    assert_eq!(error.field, "components[0].id");
    assert!(error.message.contains("不一致"), "{error}");

    let extra_expose = CORE_SURVIVAL_DECLARATION.replace(
        "\"expose\": [\"current\", \"max\"]",
        "\"expose\": [\"current\", \"hidden\"]",
    );
    let error = compile_core(&extra_expose, &host).unwrap_err();
    assert_eq!(error.field, "components[0].expose[1]");
    assert!(error.message.contains("宿主未导出"), "{error}");

    let empty_expose =
        CORE_SURVIVAL_DECLARATION.replace("\"expose\": [\"current\", \"max\"]", "\"expose\": []");
    let error = compile_core(&empty_expose, &host).unwrap_err();
    assert_eq!(error.field, "components[0].expose");
    assert!(error.message.contains("至少包含一个字段"), "{error}");

    let schema_not_writable = CORE_SURVIVAL_DECLARATION
        .replace("\"access\": \"read_only\"", "\"access\": \"read_write\"");
    let error = compile_core(&schema_not_writable, &host).unwrap_err();
    assert_eq!(error.field, "components[0].access");
    assert!(error.message.contains("非法写入"), "{error}");

    let lab_manifest =
        r#"{"id":"lab","version":1,"engine_api":4,"declarations":["data/prototypes.jsonc"]}"#;
    let preflight_without_dependency = preflight_api4(&[
        trusted_core_manifest(),
        ManifestInput::new("lab/mod.json", lab_manifest),
    ])
    .unwrap();
    let prototype = DeclarationFile::new(
        "lab",
        "data/prototypes.jsonc",
        r#"{"prototypes":[{"id":"lab:probe","residence":"global","components":{"core:health":{}}}]}"#,
    );
    let error = preflight_without_dependency
        .compile_declarations(&[core_declaration_file(), prototype.clone()], &host)
        .unwrap_err();
    assert_eq!(error.package, "lab");
    assert!(error.message.contains("无权引用"), "{error}");

    let lab_with_dependency = r#"{"id":"lab","version":1,"engine_api":4,"load_after":["core"],"declarations":["data/prototypes.jsonc"]}"#;
    let preflight = preflight_api4(&[
        trusted_core_manifest(),
        ManifestInput::new("lab/mod.json", lab_with_dependency),
    ])
    .unwrap();
    let writable_prototype = DeclarationFile::new(
        "lab",
        "data/prototypes.jsonc",
        r#"{"prototypes":[{"id":"lab:probe","residence":"global","components":{"core:health":{"current":1}}}]}"#,
    );
    let error = preflight
        .compile_declarations(&[core_declaration_file(), writable_prototype], &host)
        .unwrap_err();
    assert_eq!(error.package, "lab");
    assert!(error.field.contains("core:health.current"), "{error}");
    assert!(error.message.contains("非法写入"), "{error}");
}

#[test]
fn schema_version_changes_frozen_identity_without_putting_accessors_in_definition() {
    let declaration = CORE_SURVIVAL_DECLARATION;
    let first = compile_core(declaration, &host_authorization().unwrap()).unwrap();
    let first_health = first.definition().component(HEALTH_COMPONENT).unwrap();
    let first_hunger = first.definition().component(HUNGER_COMPONENT).unwrap();
    assert!(first_health.persist);
    assert!(first_hunger.persist);

    let mut changed_host = HostAuthorization::with_stable_entity_id();
    changed_host
        .register_persistent_native_component::<ExactHealth>(
            game_engine::definition::NativeComponentSpec::new(
                HEALTH_COMPONENT,
                HEALTH_COMPONENT,
                HEALTH_TYPE_ID,
                SURVIVAL_SCHEMA_VERSION + 1,
            )
            .with_fields([
                game_engine::definition::NativeFieldSpec::i32("current", HEALTH_CURRENT_ID),
                game_engine::definition::NativeFieldSpec::i32("max", HEALTH_MAX_ID),
            ]),
            read_health,
            restore_health,
        )
        .unwrap();
    changed_host
        .register_persistent_native_component::<Hunger>(
            game_engine::definition::NativeComponentSpec::new(
                HUNGER_COMPONENT,
                HUNGER_COMPONENT,
                HUNGER_TYPE_ID,
                SURVIVAL_SCHEMA_VERSION,
            )
            .with_fields([
                game_engine::definition::NativeFieldSpec::i32("current", HUNGER_CURRENT_ID)
                    .with_audience(Audience::Owner),
                game_engine::definition::NativeFieldSpec::i32("max", HUNGER_MAX_ID)
                    .with_audience(Audience::Owner),
            ]),
            read_hunger,
            restore_hunger,
        )
        .unwrap();
    let second = compile_core(declaration, &changed_host).unwrap();
    let second_health = second.definition().component(HEALTH_COMPONENT).unwrap();
    let mut expected_health = first_health.clone();
    expected_health.version = SURVIVAL_SCHEMA_VERSION + 1;
    assert_eq!(second_health, &expected_health);
    assert_eq!(
        second.definition().component(HUNGER_COMPONENT),
        first.definition().component(HUNGER_COMPONENT)
    );
    assert!(second
        .native_registry()
        .spec_by_binding(HEALTH_COMPONENT)
        .unwrap()
        .is_persistent());
    assert!(second
        .native_registry()
        .spec_by_binding(HUNGER_COMPONENT)
        .unwrap()
        .is_persistent());
    assert_ne!(
        first.simulation_identity_bytes(),
        second.simulation_identity_bytes()
    );
    assert_eq!(first.definition(), first.definition());
    assert_eq!(first.definition().prototypes().count(), 0);
}

#[test]
fn trusted_core_rules_compile_starvation_and_death_as_host_requests() {
    let compiled = compile_survival_simulation().expect("可信 core 规则应编译成功");
    let starvation = compiled.rules().rule(STARVATION_RULE_ID).unwrap();
    assert_eq!(starvation.phase, RulePhase::EngineSimulate);
    assert_eq!(starvation.trigger, TriggerPlan::Interval { ticks: 60 });
    assert_eq!(
        starvation.actions,
        vec![ActionPlan::HostRequest {
            op: GAMEPLAY_DAMAGE_OP.into(),
            version: HOST_REQUEST_VERSION,
            rule_id: STARVATION_RULE_ID.into(),
            phase: RulePhase::EngineSimulate,
            argument: HostRequestArgument::PositiveI32(1),
        }]
    );

    let death = compiled.rules().rule(DEATH_RULE_ID).unwrap();
    assert_eq!(death.phase, RulePhase::EngineReaction);
    assert_eq!(death.trigger, TriggerPlan::OnEnter);
    assert_eq!(
        death.actions,
        vec![ActionPlan::HostRequest {
            op: GAMEPLAY_DEATH_OP.into(),
            version: HOST_REQUEST_VERSION,
            rule_id: DEATH_RULE_ID.into(),
            phase: RulePhase::EngineReaction,
            argument: HostRequestArgument::None,
        }]
    );

    let host = CompiledSurvivalHost::builtin().expect("内置宿主选择应成功");
    assert!(host.simulation().rules().rule(STARVATION_RULE_ID).is_some());
    assert!(host.simulation().rules().rule(DEATH_RULE_ID).is_some());

    let forged = preflight_api4(&[ManifestInput::new(
        "mods/core/mod.json",
        CORE_RULES_MANIFEST,
    )])
    .unwrap_err();
    assert_eq!(forged.package, "core");
    assert_eq!(forged.field, "id");
    assert!(forged.message.contains("core") && forged.message.contains("宿主"));
}

#[test]
fn trusted_core_view_is_identical_across_builtin_prepared_packages_and_dynamic_paths() {
    let prepared = crate::rules::PreparedRules::builtin(true).unwrap();
    let hosts = [
        (
            "builtin",
            CompiledSurvivalHost::builtin().expect("内置宿主"),
        ),
        (
            "from_prepared",
            CompiledSurvivalHost::from_prepared(&prepared, Budget::default()).expect("转换宿主"),
        ),
        (
            "from_packages",
            CompiledSurvivalHost::from_packages(&[], Budget::default()).expect("包装配宿主"),
        ),
        (
            "from_packages_with_prepared",
            CompiledSurvivalHost::from_packages_with_prepared(&prepared, &[], Budget::default())
                .expect("包转换宿主"),
        ),
        (
            "dynamic_builtin",
            CompiledSurvivalHost::dynamic_builtin().expect("动态内置宿主"),
        ),
    ];
    let expected_views = hosts[0].1.simulation().views().clone();
    assert!(expected_views.view(HUNGER_COMPONENT).is_some());
    assert!(expected_views.view(HEALTH_COMPONENT).is_none());
    for (path, host) in &hosts {
        let simulation = host.simulation();
        assert_eq!(
            simulation.views(),
            &expected_views,
            "{path} 视图应与内置一致"
        );
        let definition = simulation.definition();
        let health = definition.component(HEALTH_COMPONENT).unwrap();
        assert_eq!(
            health.field("current").unwrap().audience,
            Audience::ServerOnly,
            "{path}: 生命保持 server_only"
        );
        assert_eq!(
            health.field("max").unwrap().audience,
            Audience::ServerOnly,
            "{path}: 生命保持 server_only"
        );
        let hunger = definition.component(HUNGER_COMPONENT).unwrap();
        assert_eq!(
            hunger.field("current").unwrap().audience,
            Audience::Owner,
            "{path}: 饥饿 current 仅 owner"
        );
        assert_eq!(
            hunger.field("max").unwrap().audience,
            Audience::Owner,
            "{path}: 饥饿 max 仅 owner"
        );
        assert!(simulation.views().view(HEALTH_COMPONENT).is_none());
        let view = simulation
            .views()
            .view(HUNGER_COMPONENT)
            .expect("可信 core 饥饿视图");
        let replication = view.replication.as_ref().expect("饥饿复制视图");
        assert_eq!(
            replication
                .fields
                .iter()
                .map(|field| field.name.as_str())
                .collect::<Vec<_>>(),
            ["current", "max"]
        );
        assert!(replication
            .fields
            .iter()
            .all(|field| field.audience == Audience::Owner));
        let presentation = view.presentation.as_ref().expect("饥饿展示视图");
        assert_eq!(presentation.fields.len(), 2);
        for (source, alias) in [("current", "hunger_current"), ("max", "hunger_max")] {
            let field = presentation
                .fields
                .iter()
                .find(|field| field.source == source)
                .unwrap_or_else(|| panic!("{path}: 缺少 {source} 展示字段"));
            assert_eq!(field.alias, alias);
            assert_eq!(field.audience, Audience::Owner);
            assert_eq!(field.convert, ConvertOp::ScaleF32 { factor: 1.0 });
            assert_eq!(field.sample, SampleMethod::Step);
            assert_eq!(
                field.display_value(FieldValue::I32(7)),
                Some(7.0),
                "{path}: 单位系数 1 的显示值"
            );
        }
    }
}

#[test]
fn ordinary_packages_and_core_widening_cannot_tamper_core_views_or_audiences() {
    let host = host_authorization().unwrap();

    let dynamic_core = |health_audience: &str, hunger_audience: &str| {
        format!(
            r#"{{
              "components": [
                {{
                  "id": "core:health",
                  "type_id": 3,
                  "version": 1,
                  "persist": true,
                  "fields": {{
                    "current": {{ "id": 1, "type": "i32", "default": 1, "audience": "{health_audience}" }},
                    "max": {{ "id": 2, "type": "i32", "default": 1, "min": 1, "audience": "{health_audience}" }}
                  }}
                }},
                {{
                  "id": "core:hunger",
                  "type_id": 4,
                  "version": 1,
                  "persist": true,
                  "fields": {{
                    "current": {{ "id": 1, "type": "i32", "default": 0, "min": 0, "audience": "{hunger_audience}" }},
                    "max": {{ "id": 2, "type": "i32", "default": 1, "min": 1, "audience": "{hunger_audience}" }}
                  }}
                }}
              ]
            }}"#
        )
    };
    let health_widened = compile_core(&dynamic_core("owner", "owner"), &host).unwrap_err();
    assert_eq!(
        health_widened.field,
        "components[0].fields.current.audience"
    );
    assert!(
        health_widened.message.contains("受众不得扩大"),
        "{health_widened}"
    );
    let hunger_widened =
        compile_core(&dynamic_core("server_only", "subscribers"), &host).unwrap_err();
    assert_eq!(
        hunger_widened.field,
        "components[1].fields.current.audience"
    );
    assert!(
        hunger_widened.message.contains("受众不得扩大"),
        "{hunger_widened}"
    );
    let canonical = compile_core(&dynamic_core("server_only", "owner"), &host).unwrap();
    assert_eq!(
        canonical
            .definition()
            .component(HEALTH_COMPONENT)
            .unwrap()
            .field("current")
            .unwrap()
            .audience,
        Audience::ServerOnly
    );
    assert_eq!(
        canonical
            .definition()
            .component(HUNGER_COMPONENT)
            .unwrap()
            .field("current")
            .unwrap()
            .audience,
        Audience::Owner
    );

    let lab_manifest = r#"{"id":"lab","version":1,"engine_api":4,"load_after":["core"],"views":["views/steal.jsonc"]}"#;
    let preflight = preflight_api4(&[
        trusted_core_manifest(),
        ManifestInput::new("mods/lab/mod.json", lab_manifest),
    ])
    .unwrap();
    let definition = preflight
        .compile_declarations(&[core_declaration_file()], &host)
        .unwrap();
    let steal = DeclarationFile::new(
        "lab",
        "views/steal.jsonc",
        r#"{"views":[{"component":"core:hunger","replication":{"mode":"on_change","encoding":"delta","fields":["current"]}}]}"#,
    );
    let error = preflight
        .compile_views(&definition, &[core_view_file(), steal])
        .unwrap_err();
    assert_eq!(error.package, "lab");
    assert_eq!(error.file, "views/steal.jsonc");
    assert_eq!(error.field, "views[0].component");
    assert!(error.message.contains("不能声明 core:hunger"), "{error}");

    let lab_declaration = DeclarationFile::new(
        "lab",
        "data/components.jsonc",
        r#"{"components":[{"id":"core:hunger","type_id":4,"version":1,"persist":true,"fields":{"current":{"id":1,"type":"i32","default":1},"max":{"id":2,"type":"i32","default":1}}}]}"#,
    );
    let lab_preflight = preflight_api4(&[
        trusted_core_manifest(),
        ManifestInput::new(
            "mods/lab/mod.json",
            r#"{"id":"lab","version":1,"engine_api":4,"declarations":["data/components.jsonc"]}"#,
        ),
    ])
    .unwrap();
    let error = lab_preflight
        .compile_declarations(&[core_declaration_file(), lab_declaration], &host)
        .unwrap_err();
    assert_eq!(error.package, "lab");
    assert_eq!(error.field, "components[0].id");
    assert!(error.message.contains("不属于声明包"), "{error}");
}

#[derive(Debug, PartialEq)]
struct LocalSurvivalComparison {
    catalog: Vec<(String, String, Audience, SampleMethod)>,
    samples: Vec<(String, Option<f32>)>,
    components: Vec<String>,
    after_revoke_catalog_empty: bool,
    after_revoke_history_empty: bool,
    after_revoke_components_empty: bool,
}

fn local_survival_projection(dynamic_mode: bool) -> LocalSurvivalComparison {
    let host = if dynamic_mode {
        CompiledSurvivalHost::dynamic_builtin().unwrap()
    } else {
        CompiledSurvivalHost::builtin().unwrap()
    };
    let compiled = host.simulation().clone();
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.insert_resource(Time::<Fixed>::from_hz(60.0));
    let dynamic = simulation::install(&mut app, compiled.clone(), Budget::default())
        .expect("安装真实生存运行时");
    let stable = StableEntityId(7);
    let entity = app.world_mut().spawn(stable).id();
    if dynamic_mode {
        let world = app.world_mut();
        for (type_id, current_id, max_id, current, max) in [
            (HEALTH_TYPE_ID, HEALTH_CURRENT_ID, HEALTH_MAX_ID, 5, 10),
            (HUNGER_TYPE_ID, HUNGER_CURRENT_ID, HUNGER_MAX_ID, 7, 10),
        ] {
            assert!(dynamic.add_component(world, entity, type_id).unwrap());
            dynamic
                .write_field(world, entity, type_id, current_id, FieldValue::I32(current))
                .unwrap();
            dynamic
                .write_field(world, entity, type_id, max_id, FieldValue::I32(max))
                .unwrap();
        }
    } else {
        app.world_mut().entity_mut(entity).insert((
            ExactHealth {
                current: 5,
                max: 10,
            },
            Hunger::new(7, 10).unwrap(),
        ));
    }
    let observer = ObserverId::new(1);
    app.add_plugins(LocalProjectionPlugin::new(
        compiled,
        dynamic.clone(),
        observer,
    ));
    app.finish();
    app.cleanup();
    {
        let mut local = app.world_mut().resource_mut::<LocalProjection>();
        assert!(local.subscribe(stable));
        assert!(local.own(stable));
    }
    app.world_mut().run_schedule(PostUpdate);
    app.world_mut().run_schedule(FixedUpdate);
    app.world_mut().run_schedule(FixedPostUpdate);
    let (catalog, samples, components) = {
        let mut local = app.world_mut().resource_mut::<LocalProjection>();
        let catalog_entries = local.catalog().entries().to_vec();
        let entries = catalog_entries
            .iter()
            .map(|entry| {
                (
                    entry.component.clone(),
                    entry.alias.clone(),
                    entry.audience,
                    entry.sample,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(entries.len(), 2);
        let components = local
            .state()
            .entity(stable)
            .expect("所有者可见投影实体")
            .components
            .iter()
            .map(|component| component.component.clone())
            .collect::<Vec<_>>();
        let batch = local.sample_at(1.0).unwrap();
        let samples = catalog_entries
            .iter()
            .map(|entry| {
                (
                    entry.alias.clone(),
                    batch
                        .samples
                        .iter()
                        .find(|sample| sample.field == entry.short_id)
                        .map(|sample| sample.value),
                )
            })
            .collect::<Vec<_>>();
        (entries, samples, components)
    };
    {
        let mut local = app.world_mut().resource_mut::<LocalProjection>();
        assert!(local.revoke_owner(stable, observer));
    }
    app.world_mut().run_schedule(PostUpdate);
    let (after_revoke_catalog_empty, after_revoke_history_empty, after_revoke_components_empty) = {
        let mut local = app.world_mut().resource_mut::<LocalProjection>();
        let catalog_empty = local.catalog().is_empty();
        let components_empty = local
            .state()
            .entity(stable)
            .is_none_or(|entity| entity.components.is_empty());
        let batch = local.sample_at(1.0).unwrap();
        (
            catalog_empty,
            batch.samples.is_empty() && batch.expired.is_empty(),
            components_empty,
        )
    };
    LocalSurvivalComparison {
        catalog,
        samples,
        components,
        after_revoke_catalog_empty,
        after_revoke_history_empty,
        after_revoke_components_empty,
    }
}

#[test]
fn local_projection_single_player_native_and_dynamic_owner_hunger_match() {
    let native = local_survival_projection(false);
    let dynamic = local_survival_projection(true);
    assert_eq!(native, dynamic, "原生与动态单机投影必须一致");
    // 公共目录仅包含已授权字段，不披露服务端使用的 owner 策略。
    assert_eq!(
        native.catalog,
        vec![
            (
                HUNGER_COMPONENT.to_string(),
                "hunger_current".to_string(),
                Audience::Subscribers,
                SampleMethod::Step,
            ),
            (
                HUNGER_COMPONENT.to_string(),
                "hunger_max".to_string(),
                Audience::Subscribers,
                SampleMethod::Step,
            ),
        ]
    );
    assert_eq!(
        native.samples,
        vec![
            ("hunger_current".to_string(), Some(7.0)),
            ("hunger_max".to_string(), Some(10.0)),
        ]
    );
    assert_eq!(native.components, vec![HUNGER_COMPONENT.to_string()]);
    assert!(native.after_revoke_catalog_empty);
    assert!(native.after_revoke_history_empty);
    assert!(native.after_revoke_components_empty);
}

#[derive(Debug, PartialEq)]
struct WireSurvivalComparison {
    owner_catalog: Vec<PublicFieldDescriptor>,
    replication: Vec<(String, ProjectedValue)>,
    presentation: Vec<(String, f32, SampleMethod)>,
    non_owner_catalog_empty: bool,
    old_owner_catalog_empty: bool,
    old_owner_components_empty: bool,
    new_owner_catalog_matches: bool,
    new_owner_replication: Vec<(String, ProjectedValue)>,
    new_owner_presentation: Vec<(String, f32, SampleMethod)>,
    revoked_catalog_empty: bool,
    revoked_components_empty: bool,
}

type WireHungerSnapshot = (
    Vec<(String, ProjectedValue)>,
    Vec<(String, f32, SampleMethod)>,
);

fn wire_hunger_snapshot(receiver: &WireReceiver, stable: StableEntityId) -> WireHungerSnapshot {
    let entity = receiver
        .state()
        .entity(stable)
        .expect("已握手观察者应收到实体");
    let component = entity
        .components
        .iter()
        .find(|component| component.component == HUNGER_COMPONENT)
        .expect("实体应带 core:hunger 投影组件");
    let mut replication = component
        .replication
        .iter()
        .map(|field| (field.name.clone(), field.value))
        .collect::<Vec<_>>();
    replication.sort_by(|left, right| left.0.cmp(&right.0));
    let mut presentation = component
        .presentation
        .iter()
        .map(|field| (field.alias.clone(), field.value, field.sample))
        .collect::<Vec<_>>();
    presentation.sort_by(|left, right| left.0.cmp(&right.0));
    (replication, presentation)
}

fn wire_survival_projection(dynamic_mode: bool) -> WireSurvivalComparison {
    let host = if dynamic_mode {
        CompiledSurvivalHost::dynamic_builtin().unwrap()
    } else {
        CompiledSurvivalHost::builtin().unwrap()
    };
    let compiled = host.simulation().clone();
    let mut world = World::new();
    let dynamic = DynamicWorld::bind_compiled(&mut world, &compiled).unwrap();
    let stable = StableEntityId(7);
    let entity = world.spawn(stable).id();
    if dynamic_mode {
        for (type_id, current_id, max_id, current, max) in [
            (HEALTH_TYPE_ID, HEALTH_CURRENT_ID, HEALTH_MAX_ID, 5, 10),
            (HUNGER_TYPE_ID, HUNGER_CURRENT_ID, HUNGER_MAX_ID, 7, 10),
        ] {
            assert!(dynamic.add_component(&mut world, entity, type_id).unwrap());
            dynamic
                .write_field(
                    &mut world,
                    entity,
                    type_id,
                    current_id,
                    FieldValue::I32(current),
                )
                .unwrap();
            dynamic
                .write_field(&mut world, entity, type_id, max_id, FieldValue::I32(max))
                .unwrap();
        }
    } else {
        world.entity_mut(entity).insert((
            ExactHealth {
                current: 5,
                max: 10,
            },
            Hunger::new(7, 10).unwrap(),
        ));
    }
    let mut projection = Projection::from_compiled(&mut world, &compiled, &dynamic).unwrap();
    let alice = ObserverId::new(1);
    let bob = ObserverId::new(2);
    let alice_session = projection.connect(alice).unwrap();
    let bob_session = projection.connect(bob).unwrap();
    assert!(projection.subscribe(alice, stable));
    assert!(projection.subscribe(bob, stable));
    assert!(projection.set_owner(stable, Some(alice)));

    let mut alice_receiver = WireReceiver::new(alice, MAX_WIRE_BYTES);
    let handshake = projection.encode_handshake(alice, MAX_WIRE_BYTES).unwrap();
    assert!(matches!(
        alice_receiver.receive(&handshake).unwrap(),
        WireReceive::Handshake { .. }
    ));
    let owner_catalog = alice_receiver.catalog().unwrap().fields.clone();
    assert_eq!(owner_catalog.len(), 2);
    for (field_id, name, alias) in [
        (HUNGER_CURRENT_ID, "current", "hunger_current"),
        (HUNGER_MAX_ID, "max", "hunger_max"),
    ] {
        let field = owner_catalog
            .iter()
            .find(|field| field.component == HUNGER_COMPONENT && field.field_id == field_id)
            .expect("目录应包含 owner 饥饿字段");
        assert_eq!(field.value_type, WireValueType::I32);
        assert_eq!(field.replication.as_deref(), Some(name));
        let presentation = field.presentation.as_ref().expect("目录应含展示描述");
        assert_eq!(presentation.alias, alias);
        assert_eq!(presentation.scale_bits, 1.0_f64.to_bits());
        assert_eq!(presentation.sample, SampleMethod::Step);
    }
    assert!(owner_catalog
        .iter()
        .all(|field| field.component == HUNGER_COMPONENT));

    let frame = projection.refresh_observer(&world, alice).unwrap();
    let bytes = projection
        .encode_frame_bytes(alice, &frame, MAX_WIRE_BYTES)
        .unwrap();
    assert!(matches!(
        alice_receiver.receive(&bytes).unwrap(),
        WireReceive::Frame { .. }
    ));
    projection
        .acknowledge(alice, alice_session, frame.sequence)
        .unwrap();
    let (replication, presentation) = wire_hunger_snapshot(&alice_receiver, stable);

    let non_owner_catalog = projection.refresh_public_catalog(bob).unwrap();
    let non_owner_catalog_empty = non_owner_catalog.fields.is_empty();

    assert!(projection.set_owner(stable, Some(bob)));
    let old_owner_catalog = projection.refresh_public_catalog(alice).unwrap();
    let alice_handshake = projection.encode_handshake(alice, MAX_WIRE_BYTES).unwrap();
    assert!(matches!(
        alice_receiver.receive(&alice_handshake).unwrap(),
        WireReceive::Handshake { .. }
    ));
    let old_owner_catalog_empty = old_owner_catalog.fields.is_empty()
        && alice_receiver
            .catalog()
            .is_some_and(|catalog| catalog.fields.is_empty());
    let old_frame = projection.refresh_observer(&world, alice).unwrap();
    let old_bytes = projection
        .encode_frame_bytes(alice, &old_frame, MAX_WIRE_BYTES)
        .unwrap();
    assert!(matches!(
        alice_receiver.receive(&old_bytes).unwrap(),
        WireReceive::Frame { .. }
    ));
    projection
        .acknowledge(alice, alice_session, old_frame.sequence)
        .unwrap();
    let old_owner_components_empty = alice_receiver
        .state()
        .entity(stable)
        .is_none_or(|entity| entity.components.is_empty());

    let new_owner_catalog = projection.refresh_public_catalog(bob).unwrap();
    let new_owner_catalog_matches = new_owner_catalog.fields == owner_catalog;
    let mut bob_receiver = WireReceiver::new(bob, MAX_WIRE_BYTES);
    let bob_handshake = projection.encode_handshake(bob, MAX_WIRE_BYTES).unwrap();
    assert!(matches!(
        bob_receiver.receive(&bob_handshake).unwrap(),
        WireReceive::Handshake { .. }
    ));
    let bob_frame = projection.refresh_observer(&world, bob).unwrap();
    let bob_bytes = projection
        .encode_frame_bytes(bob, &bob_frame, MAX_WIRE_BYTES)
        .unwrap();
    assert!(matches!(
        bob_receiver.receive(&bob_bytes).unwrap(),
        WireReceive::Frame { .. }
    ));
    projection
        .acknowledge(bob, bob_session, bob_frame.sequence)
        .unwrap();
    let (new_owner_replication, new_owner_presentation) =
        wire_hunger_snapshot(&bob_receiver, stable);

    assert!(projection.revoke_owner(stable, bob));
    let revoked_catalog = projection.refresh_public_catalog(bob).unwrap();
    let bob_revoke_handshake = projection.encode_handshake(bob, MAX_WIRE_BYTES).unwrap();
    assert!(matches!(
        bob_receiver.receive(&bob_revoke_handshake).unwrap(),
        WireReceive::Handshake { .. }
    ));
    let revoked_frame = projection.refresh_observer(&world, bob).unwrap();
    let revoked_bytes = projection
        .encode_frame_bytes(bob, &revoked_frame, MAX_WIRE_BYTES)
        .unwrap();
    assert!(matches!(
        bob_receiver.receive(&revoked_bytes).unwrap(),
        WireReceive::Frame { .. }
    ));
    projection
        .acknowledge(bob, bob_session, revoked_frame.sequence)
        .unwrap();
    let revoked_catalog_empty = revoked_catalog.fields.is_empty()
        && bob_receiver
            .catalog()
            .is_some_and(|catalog| catalog.fields.is_empty());
    let revoked_components_empty = bob_receiver
        .state()
        .entity(stable)
        .is_none_or(|entity| entity.components.is_empty());

    WireSurvivalComparison {
        owner_catalog,
        replication,
        presentation,
        non_owner_catalog_empty,
        old_owner_catalog_empty,
        old_owner_components_empty,
        new_owner_catalog_matches,
        new_owner_replication,
        new_owner_presentation,
        revoked_catalog_empty,
        revoked_components_empty,
    }
}

#[test]
fn wire_projection_owner_transfer_revoke_catalog_and_presentation_match_native_dynamic() {
    let native = wire_survival_projection(false);
    let dynamic = wire_survival_projection(true);
    assert_eq!(native, dynamic, "原生与动态 wire 目录/展示必须一致");
    assert_eq!(
        native.replication,
        vec![
            ("current".to_string(), ProjectedValue::I32(7)),
            ("max".to_string(), ProjectedValue::I32(10)),
        ]
    );
    assert_eq!(
        native.presentation,
        vec![
            ("hunger_current".to_string(), 7.0, SampleMethod::Step),
            ("hunger_max".to_string(), 10.0, SampleMethod::Step),
        ]
    );
    assert!(native.non_owner_catalog_empty);
    assert!(native.old_owner_catalog_empty);
    assert!(native.old_owner_components_empty);
    assert!(native.new_owner_catalog_matches);
    assert_eq!(native.new_owner_replication, native.replication);
    assert_eq!(native.new_owner_presentation, native.presentation);
    assert!(native.revoked_catalog_empty);
    assert!(native.revoked_components_empty);
}
