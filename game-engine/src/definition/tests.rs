//! §5.1-5.2 原样声明夹具与声明编译反例。

use super::{
    compile, compile_with_dependencies, Access, Audience, DeclarationFile, FieldId, FieldValue,
    HostAuthorization, NativeComponentSpec, NativeFieldSpec, Residence, RuleCapabilities,
    StableTypeId, ValueType, ENGINE_IDENTITY, ENGINE_IDENTITY_TYPE_ID, STABLE_ENTITY_ID_BINDING,
};
use crate::dynamic::{DynamicValue, DynamicWorld};
use crate::ids::{mod_hash_id, IdPartition, HASH_ID_MIN};
use crate::modding::{preflight_api4, ManifestInput};
use bevy::ecs::component::Component;
use bevy::ecs::world::World;
use std::collections::BTreeMap;

const IDENTITY_JSON: &str = r#"{
  "components": [
    {
      "id": "engine:identity",
      "bind": "engine:stable_entity_id",
      "expose": ["value"],
      "access": "read_only"
    }
  ]
}"#;

const COMPONENTS_JSON: &str = r#"{
  "components": [
    {
      "id": "lab:thermal",
      "type_id": 7001,
      "version": 1,
      "persist": true,
      "fields": {
        "current_mc": {
          "id": 1, "type": "i32", "default": 20000,
          "unit": "milli_celsius", "audience": "subscribers"
        },
        "target_mc": {
          "id": 2, "type": "i32", "default": 20500,
          "unit": "milli_celsius", "audience": "owner"
        }
      }
    },
    {
      "id": "lab:heater",
      "type_id": 7002,
      "version": 1,
      "persist": true,
      "fields": {
        "enabled": { "id": 1, "type": "bool", "default": true },
        "step_mc": {
          "id": 2, "type": "i32", "default": 250,
          "min": 1, "unit": "milli_celsius"
        }
      }
    }
  ]
}"#;

const PROTOTYPES_JSON: &str = r#"{
  "prototypes": [
    {
      "id": "lab:incubator",
      "residence": "global",
      "components": {
        "engine:identity": {},
        "lab:thermal": {},
        "lab:heater": {}
      }
    }
  ]
}"#;

fn identity_file() -> DeclarationFile {
    DeclarationFile::new("engine", "data/identity.jsonc", IDENTITY_JSON)
}

fn components_file(source: &str) -> DeclarationFile {
    DeclarationFile::new("lab", "data/components.jsonc", source)
}

fn prototypes_file(source: &str) -> DeclarationFile {
    DeclarationFile::new("lab", "data/prototypes.jsonc", source)
}

fn base_files() -> Vec<DeclarationFile> {
    vec![
        identity_file(),
        components_file(COMPONENTS_JSON),
        prototypes_file(PROTOTYPES_JSON),
    ]
}

fn compile_fixture() -> super::FrozenDefinition {
    compile(&base_files(), &HostAuthorization::with_stable_entity_id())
        .expect("§5 声明夹具必须编译成功")
}

fn assert_diag(error: super::Diagnostic, file: &str, field: &str, needle: &str) {
    assert_eq!(error.file, file, "诊断应定位文件：{error}");
    assert_eq!(error.field, field, "诊断应定位字段：{error}");
    assert!(
        error.message.contains(needle),
        "诊断消息 `{}` 应包含 `{needle}`",
        error.message
    );
    let rendered = error.to_string();
    assert!(rendered.contains(file), "{rendered}");
    assert!(rendered.contains(field), "{rendered}");
}

#[test]
fn section_5_declarations_compile_to_frozen_definition() {
    let definition = compile_fixture();
    assert_eq!(definition.components().count(), 3);
    assert_eq!(definition.prototypes().count(), 1);

    let identity = definition.component(ENGINE_IDENTITY).unwrap();
    assert_eq!(identity.type_id, ENGINE_IDENTITY_TYPE_ID);
    assert_eq!(
        identity.type_id.get(),
        2,
        "原生身份使用明确的核心保留号 2，避开 Persist 的 1"
    );
    assert_eq!(identity.type_id.partition(), IdPartition::Core);
    assert_eq!(identity.access, Access::ReadOnly);
    assert!(!identity.persist);
    assert_eq!(
        identity.binding.as_ref().map(|bind| bind.name.as_str()),
        Some(STABLE_ENTITY_ID_BINDING)
    );
    let value = identity.field("value").unwrap();
    assert_eq!(value.id, FieldId::new(1));
    assert_eq!(value.value_type, ValueType::StableEntityId);
    assert_eq!(value.default, None);
    assert_eq!(value.audience, Audience::ServerOnly);

    let thermal = definition.component("lab:thermal").unwrap();
    assert_eq!(thermal.type_id.get(), 7001);
    assert_eq!(thermal.type_id.partition(), IdPartition::Mod);
    assert_eq!(thermal.version, 1);
    assert!(thermal.persist);
    assert_eq!(thermal.access, Access::ReadWrite);
    assert!(thermal.binding.is_none());
    assert_eq!(thermal.fields.len(), 2);
    let current = thermal.field("current_mc").unwrap();
    assert_eq!(current.id, FieldId::new(1));
    assert_eq!(current.value_type, ValueType::I32);
    assert_eq!(current.default, Some(FieldValue::I32(20000)));
    assert_eq!(current.unit.as_deref(), Some("milli_celsius"));
    assert_eq!(current.audience, Audience::Subscribers);
    let target = thermal.field("target_mc").unwrap();
    assert_eq!(target.id, FieldId::new(2));
    assert_eq!(target.default, Some(FieldValue::I32(20500)));
    assert_eq!(target.audience, Audience::Owner);

    let heater = definition.component("lab:heater").unwrap();
    assert_eq!(heater.type_id.get(), 7002);
    let enabled = heater.field("enabled").unwrap();
    assert_eq!(enabled.id, FieldId::new(1));
    assert_eq!(enabled.value_type, ValueType::Bool);
    assert_eq!(enabled.default, Some(FieldValue::Bool(true)));
    assert_eq!(enabled.audience, Audience::ServerOnly);
    let step = heater.field("step_mc").unwrap();
    assert_eq!(step.id, FieldId::new(2));
    assert_eq!(step.default, Some(FieldValue::I32(250)));
    assert_eq!(step.min, Some(1));
    assert_eq!(step.max, None);
    assert_eq!(step.audience, Audience::ServerOnly);

    let prototype = definition.prototype("lab:incubator").unwrap();
    assert_eq!(prototype.residence, Residence::Global);
    assert_eq!(prototype.components.len(), 3);
    for name in [ENGINE_IDENTITY, "lab:thermal", "lab:heater"] {
        assert!(prototype.components[name].values.is_empty());
    }
}

#[test]
fn prototypes_resolve_across_files_in_any_order() {
    let expected = compile_fixture();
    let files = vec![
        prototypes_file(PROTOTYPES_JSON),
        components_file(COMPONENTS_JSON),
        identity_file(),
    ];
    let mut reversed = compile(&files, &HostAuthorization::with_stable_entity_id()).unwrap();
    assert_eq!(reversed, expected);
    reversed = compile(
        &[
            identity_file(),
            prototypes_file(PROTOTYPES_JSON),
            components_file(COMPONENTS_JSON),
        ],
        &HostAuthorization::with_stable_entity_id(),
    )
    .unwrap();
    assert_eq!(reversed, expected);
}

#[test]
fn strict_jsonc_rejects_token_joining_unclosed_comments_and_empty_commas() {
    let joined_digit =
        COMPONENTS_JSON.replacen("\"default\": 20000", "\"default\": 20/* comment */000", 1);
    let error = compile(
        &[identity_file(), components_file(&joined_digit)],
        &HostAuthorization::with_stable_entity_id(),
    )
    .unwrap_err();
    assert_eq!(error.file, "data/components.jsonc");
    assert_eq!(error.field, "$");
    assert!(error.message.contains("line 10"), "{error}");

    let joined_keyword =
        COMPONENTS_JSON.replacen("\"default\": true", "\"default\": tr/* comment */ue", 1);
    let error = compile(
        &[identity_file(), components_file(&joined_keyword)],
        &HostAuthorization::with_stable_entity_id(),
    )
    .unwrap_err();
    assert_eq!(error.file, "data/components.jsonc");
    assert_eq!(error.field, "$");

    let unclosed = DeclarationFile::new("lab", "data/unclosed.jsonc", "{\n  /* 未闭合");
    let error = compile(&[unclosed], &HostAuthorization::with_stable_entity_id()).unwrap_err();
    assert_eq!(error.field, "$");
    assert!(error.message.contains("line 2"), "{error}");
    assert!(error.message.contains("块注释未闭合"), "{error}");

    for (source, line) in [
        ("{\n  /* 1\n2 */\n  \"components\": [,]\n}", "line 4"),
        ("{,}", "line 1"),
    ] {
        let file = DeclarationFile::new("lab", "data/comma.jsonc", source);
        let error = compile(&[file], &HostAuthorization::with_stable_entity_id()).unwrap_err();
        assert_eq!(error.field, "$");
        assert!(error.message.contains(line), "{error}");
        assert!(error.message.contains("逗号前缺少元素"), "{error}");
    }
}

#[test]
fn strict_jsonc_rejects_nested_and_escape_equivalent_duplicate_keys() {
    let escaped = COMPONENTS_JSON.replacen("\"target_mc\":", "\"\\u0063urrent_mc\":", 1);
    let error = compile(
        &[identity_file(), components_file(&escaped)],
        &HostAuthorization::with_stable_entity_id(),
    )
    .unwrap_err();
    assert_eq!(error.file, "data/components.jsonc");
    assert_eq!(error.field, "$");
    assert!(error.message.contains("重复对象键"), "{error}");
    assert!(error.message.contains("current_mc"), "{error}");
    assert!(error.message.contains("line"), "{error}");

    let nested = COMPONENTS_JSON.replacen(
        "\"unit\": \"milli_celsius\", \"audience\": \"subscribers\"",
        "\"unit\": \"milli_celsius\", \"unit\": \"other\", \"audience\": \"subscribers\"",
        1,
    );
    let error = compile(
        &[identity_file(), components_file(&nested)],
        &HostAuthorization::with_stable_entity_id(),
    )
    .unwrap_err();
    assert_eq!(error.field, "$");
    assert!(error.message.contains("重复对象键 \"unit\""), "{error}");
}

#[test]
fn jsonc_comments_and_trailing_commas_are_accepted() {
    let source = r#"{
      // 行注释
      "components": [{
        "id": "lab:counter", "type_id": 7100, "version": 1, "persist": false,
        "fields": { "value": { "id": 1, "type": "i32", "default": 7, }, },
      },],
    }"#;
    let definition = compile(
        &[components_file(source)],
        &HostAuthorization::with_stable_entity_id(),
    )
    .unwrap();
    let counter = definition.component("lab:counter").unwrap();
    assert_eq!(
        counter.field("value").unwrap().default,
        Some(FieldValue::I32(7))
    );
}

#[test]
fn native_binding_requires_host_authorization() {
    let error = compile(&[identity_file()], &HostAuthorization::new()).unwrap_err();
    assert_diag(
        error,
        "data/identity.jsonc",
        "components[0].bind",
        "未获宿主授权",
    );
}

#[test]
fn package_cannot_impersonate_engine() {
    let forged = COMPONENTS_JSON.replacen("\"lab:thermal\"", "\"engine:identity\"", 1);
    let error = compile(
        &[identity_file(), components_file(&forged)],
        &HostAuthorization::with_stable_entity_id(),
    )
    .unwrap_err();
    assert_diag(
        error,
        "data/components.jsonc",
        "components[0].id",
        "冒充 engine",
    );

    let source = r#"{
      "components": [{
        "id": "lab:fake", "bind": "engine:stable_entity_id",
        "expose": ["value"], "access": "read_only"
      }]
    }"#;
    let error = compile(
        &[identity_file(), components_file(source)],
        &HostAuthorization::with_stable_entity_id(),
    )
    .unwrap_err();
    assert_diag(
        error,
        "data/components.jsonc",
        "components[0].bind",
        "engine:identity",
    );
}

#[test]
fn native_binding_is_read_only() {
    let source = IDENTITY_JSON.replace("\"read_only\"", "\"read_write\"");
    let file = DeclarationFile::new("engine", "data/identity.jsonc", source);
    let error = compile(&[file], &HostAuthorization::with_stable_entity_id()).unwrap_err();
    assert_diag(
        error,
        "data/identity.jsonc",
        "components[0].access",
        "非法写入",
    );
}

#[test]
fn read_only_identity_cannot_be_written_by_prototype() {
    let source = PROTOTYPES_JSON.replace(
        "\"engine:identity\": {}",
        "\"engine:identity\": {\"value\": 1}",
    );
    let error = compile(
        &[
            identity_file(),
            components_file(COMPONENTS_JSON),
            prototypes_file(&source),
        ],
        &HostAuthorization::with_stable_entity_id(),
    )
    .unwrap_err();
    assert_diag(
        error,
        "data/prototypes.jsonc",
        "prototypes[0].components.engine:identity.value",
        "非法写入",
    );
}

#[test]
fn duplicate_ids_are_rejected_across_components_fields_and_prototypes() {
    let duplicate_component = DeclarationFile::new(
        "lab",
        "data/components-2.jsonc",
        COMPONENTS_JSON.replacen("7001", "7003", 1),
    );
    let error = compile(
        &[
            identity_file(),
            components_file(COMPONENTS_JSON),
            duplicate_component,
        ],
        &HostAuthorization::with_stable_entity_id(),
    )
    .unwrap_err();
    assert_diag(
        error,
        "data/components-2.jsonc",
        "components[0].id",
        "重复组件 ID",
    );

    let duplicate_type = COMPONENTS_JSON.replacen("\"type_id\": 7002", "\"type_id\": 7001", 1);
    let error = compile(
        &[identity_file(), components_file(&duplicate_type)],
        &HostAuthorization::with_stable_entity_id(),
    )
    .unwrap_err();
    assert_diag(
        error,
        "data/components.jsonc",
        "components[1].type_id",
        "重复稳定类型 ID 7001",
    );

    let duplicate_field = COMPONENTS_JSON.replacen("\"id\": 2", "\"id\": 1", 1);
    let error = compile(
        &[identity_file(), components_file(&duplicate_field)],
        &HostAuthorization::with_stable_entity_id(),
    )
    .unwrap_err();
    assert_diag(
        error,
        "data/components.jsonc",
        "components[0].fields.target_mc.id",
        "重复字段 ID 1",
    );

    let duplicate_proto = DeclarationFile::new("lab", "data/prototypes-2.jsonc", PROTOTYPES_JSON);
    let error = compile(
        &[
            identity_file(),
            components_file(COMPONENTS_JSON),
            prototypes_file(PROTOTYPES_JSON),
            duplicate_proto,
        ],
        &HostAuthorization::with_stable_entity_id(),
    )
    .unwrap_err();
    assert_diag(
        error,
        "data/prototypes-2.jsonc",
        "prototypes[0].id",
        "重复原型 ID",
    );
}

#[test]
fn unknown_fields_and_bad_references_report_file_and_field() {
    let source = COMPONENTS_JSON.replacen(
        "\"audience\": \"subscribers\"",
        "\"audience\": \"subscribers\", \"extra\": 1",
        1,
    );
    let error = compile(
        &[identity_file(), components_file(&source)],
        &HostAuthorization::with_stable_entity_id(),
    )
    .unwrap_err();
    assert_diag(
        error,
        "data/components.jsonc",
        "components[0].fields.current_mc.extra",
        "未知字段 extra",
    );

    let root = DeclarationFile::new("lab", "data/root.jsonc", r#"{"views": []}"#);
    let error = compile(&[root], &HostAuthorization::with_stable_entity_id()).unwrap_err();
    assert_diag(error, "data/root.jsonc", "views", "未知字段 views");

    let bad_ref = PROTOTYPES_JSON.replace("\"lab:heater\"", "\"lab:missing\"");
    let error = compile(
        &[
            identity_file(),
            components_file(COMPONENTS_JSON),
            prototypes_file(&bad_ref),
        ],
        &HostAuthorization::with_stable_entity_id(),
    )
    .unwrap_err();
    assert_diag(
        error,
        "data/prototypes.jsonc",
        "prototypes[0].components.lab:missing",
        "未声明组件",
    );
}

#[test]
fn field_types_ranges_and_prototype_values_are_validated() {
    let bad_type = COMPONENTS_JSON.replacen("\"type\": \"bool\"", "\"type\": \"f32\"", 1);
    let error = compile(
        &[identity_file(), components_file(&bad_type)],
        &HostAuthorization::with_stable_entity_id(),
    )
    .unwrap_err();
    assert_diag(
        error,
        "data/components.jsonc",
        "components[1].fields.enabled.type",
        "仅允许 i32 / bool",
    );

    let bad_default = COMPONENTS_JSON.replacen(
        "\"default\": 250,\n          \"min\": 1",
        "\"default\": 0,\n          \"min\": 1",
        1,
    );
    let error = compile(
        &[identity_file(), components_file(&bad_default)],
        &HostAuthorization::with_stable_entity_id(),
    )
    .unwrap_err();
    assert_diag(
        error,
        "data/components.jsonc",
        "components[1].fields.step_mc.default",
        "默认值",
    );

    let wrong_json_type = COMPONENTS_JSON.replacen("\"default\": 20000", "\"default\": 20000.5", 1);
    let error = compile(
        &[identity_file(), components_file(&wrong_json_type)],
        &HostAuthorization::with_stable_entity_id(),
    )
    .unwrap_err();
    assert_diag(
        error,
        "data/components.jsonc",
        "components[0].fields.current_mc.default",
        "应为 i32 整数",
    );

    let out_of_range =
        PROTOTYPES_JSON.replace("\"lab:heater\": {}", "\"lab:heater\": {\"step_mc\": 0}");
    let error = compile(
        &[
            identity_file(),
            components_file(COMPONENTS_JSON),
            prototypes_file(&out_of_range),
        ],
        &HostAuthorization::with_stable_entity_id(),
    )
    .unwrap_err();
    assert_diag(
        error,
        "data/prototypes.jsonc",
        "prototypes[0].components.lab:heater.step_mc",
        "超出",
    );

    let wrong_value_type =
        PROTOTYPES_JSON.replace("\"lab:heater\": {}", "\"lab:heater\": {\"enabled\": 1}");
    let error = compile(
        &[
            identity_file(),
            components_file(COMPONENTS_JSON),
            prototypes_file(&wrong_value_type),
        ],
        &HostAuthorization::with_stable_entity_id(),
    )
    .unwrap_err();
    assert_diag(
        error,
        "data/prototypes.jsonc",
        "prototypes[0].components.lab:heater.enabled",
        "应为 bool",
    );
}

#[test]
fn hashed_type_ids_must_match_full_name_hash() {
    let derived = mod_hash_id("lab:counter");
    let wrong = if derived == HASH_ID_MIN {
        HASH_ID_MIN + 1
    } else {
        HASH_ID_MIN
    };
    let mismatched = DeclarationFile::new(
        "lab",
        "data/counter.jsonc",
        format!(
            r#"{{"components":[{{"id":"lab:counter","type_id":{wrong},"version":1,"persist":false,"fields":{{"value":{{"id":1,"type":"i32","default":0}}}}}}]}}"#
        ),
    );
    let error = compile(&[mismatched], &HostAuthorization::with_stable_entity_id()).unwrap_err();
    assert_eq!(error.file, "data/counter.jsonc");
    assert_eq!(error.field, "components[0].type_id");
    assert!(error.message.contains("名称派生"), "{error}");
    assert!(error.message.contains(&derived.to_string()), "{error}");

    let matched = DeclarationFile::new(
        "lab",
        "data/counter.jsonc",
        format!(
            r#"{{"components":[{{"id":"lab:counter","type_id":{derived},"version":1,"persist":false,"fields":{{"value":{{"id":1,"type":"i32","default":0}}}}}}]}}"#
        ),
    );
    let definition = compile(&[matched], &HostAuthorization::with_stable_entity_id()).unwrap();
    let counter = definition.component("lab:counter").unwrap();
    assert_eq!(counter.type_id.get(), derived);
    assert_eq!(counter.type_id.partition(), IdPartition::Hashed);
}

#[test]
fn prototypes_only_see_same_package_and_authorized_engine_by_default() {
    let other = DeclarationFile::new(
        "other",
        "data/sensor.jsonc",
        r#"{"components":[{"id":"other:sensor","type_id":7200,"version":1,"persist":false,"fields":{"value":{"id":1,"type":"i32","default":0}}}]}"#,
    );
    let source = PROTOTYPES_JSON.replace("\"lab:heater\": {}", "\"other:sensor\": {}");
    let files = vec![
        identity_file(),
        components_file(COMPONENTS_JSON),
        other,
        prototypes_file(&source),
    ];
    let error = compile(&files, &HostAuthorization::with_stable_entity_id()).unwrap_err();
    assert_diag(
        error,
        "data/prototypes.jsonc",
        "prototypes[0].components.other:sensor",
        "无权引用跨包组件",
    );

    let definition = compile_with_dependencies(
        &files,
        &HostAuthorization::with_stable_entity_id(),
        &|from, to| from == "lab" && to == "other",
    )
    .unwrap();
    assert!(definition
        .prototype("lab:incubator")
        .unwrap()
        .components
        .contains_key("other:sensor"));
}

#[test]
fn engine_package_cannot_declare_prototypes() {
    let source = r#"{
      "prototypes": [{
        "id": "engine:fake",
        "residence": "global",
        "components": { "engine:identity": {} }
      }]
    }"#;
    let file = DeclarationFile::new("engine", "data/engine-prototypes.jsonc", source);
    let error = compile(
        &[identity_file(), file],
        &HostAuthorization::with_stable_entity_id(),
    )
    .unwrap_err();
    assert_diag(
        error,
        "data/engine-prototypes.jsonc",
        "prototypes[0].id",
        "禁止声明原型",
    );
}

#[test]
fn api4_preflight_compiles_in_manifest_order_and_enforces_hard_dependencies() {
    let base_file = DeclarationFile::new(
        "base",
        "data/sensor.jsonc",
        r#"{"components":[{"id":"base:sensor","type_id":7300,"version":1,"persist":false,"fields":{"value":{"id":1,"type":"i32","default":0}}}]}"#,
    );
    let lab_proto = DeclarationFile::new(
        "lab",
        "data/prototypes.jsonc",
        r#"{"prototypes":[{"id":"lab:reader","residence":"global","components":{"base:sensor":{}}}]}"#,
    );
    let preflight = preflight_api4(&[
        ManifestInput::new(
            "lab/mod.json",
            r#"{"id":"lab","version":1,"engine_api":4,"load_after":["base"],"declarations":["data/prototypes.jsonc"]}"#,
        ),
        ManifestInput::new(
            "base/mod.json",
            r#"{"id":"base","version":1,"engine_api":4,"declarations":["data/sensor.jsonc"]}"#,
        ),
    ])
    .unwrap();
    assert_eq!(preflight.order(), ["base", "lab"]);

    let definition = preflight
        .compile_declarations(
            &[lab_proto.clone(), base_file.clone()],
            &HostAuthorization::new(),
        )
        .unwrap();
    assert!(definition
        .prototype("lab:reader")
        .unwrap()
        .components
        .contains_key("base:sensor"));
    let reversed = preflight
        .compile_declarations(&[base_file, lab_proto], &HostAuthorization::new())
        .unwrap();
    assert_eq!(definition, reversed);
}

#[test]
fn api4_preflight_optional_dependency_does_not_authorize_declarations() {
    let opt_file = DeclarationFile::new(
        "opt",
        "data/sensor.jsonc",
        r#"{"components":[{"id":"opt:sensor","type_id":7301,"version":1,"persist":false,"fields":{"value":{"id":1,"type":"i32","default":0}}}]}"#,
    );
    let lab_proto = DeclarationFile::new(
        "lab",
        "data/prototypes.jsonc",
        r#"{"prototypes":[{"id":"lab:reader","residence":"global","components":{"opt:sensor":{}}}]}"#,
    );
    let preflight = preflight_api4(&[
        ManifestInput::new(
            "lab/mod.json",
            r#"{"id":"lab","version":1,"engine_api":4,"load_after_optional":["opt"],"declarations":["data/prototypes.jsonc"]}"#,
        ),
        ManifestInput::new(
            "opt/mod.json",
            r#"{"id":"opt","version":1,"engine_api":4,"declarations":["data/sensor.jsonc"]}"#,
        ),
    ])
    .unwrap();
    let error = preflight
        .compile_declarations(&[opt_file, lab_proto], &HostAuthorization::new())
        .unwrap_err();
    assert_eq!(error.file, "data/prototypes.jsonc");
    assert_eq!(error.field, "prototypes[0].components.opt:sensor");
    assert!(error.message.contains("无权引用跨包组件"), "{error}");
}

#[test]
fn api4_preflight_declarations_match_one_to_one() {
    let preflight = preflight_api4(&[ManifestInput::new(
        "lab/mod.json",
        r#"{"id":"lab","version":1,"engine_api":4,"declarations":["data/prototypes.jsonc"]}"#,
    )])
    .unwrap();
    let declared = DeclarationFile::new("lab", "data/prototypes.jsonc", r#"{"prototypes":[]}"#);

    let error = preflight
        .compile_declarations(&[], &HostAuthorization::new())
        .unwrap_err();
    assert_eq!(error.package, "lab");
    assert_eq!(error.file, "data/prototypes.jsonc");
    assert_eq!(error.field, "declarations");
    assert!(error.message.contains("缺少"), "{error}");

    let error = preflight
        .compile_declarations(
            &[declared.clone(), declared.clone()],
            &HostAuthorization::new(),
        )
        .unwrap_err();
    assert_eq!(error.file, "data/prototypes.jsonc");
    assert_eq!(error.field, "file");
    assert!(error.message.contains("重复"), "{error}");

    let extra = DeclarationFile::new("lab", "data/extra.jsonc", r#"{"prototypes":[]}"#);
    let error = preflight
        .compile_declarations(&[declared.clone(), extra], &HostAuthorization::new())
        .unwrap_err();
    assert_eq!(error.file, "data/extra.jsonc");
    assert_eq!(error.field, "file");
    assert!(error.message.contains("未在清单"), "{error}");

    let foreign = DeclarationFile::new("other", "data/other.jsonc", "{}");
    let error = preflight
        .compile_declarations(&[declared.clone(), foreign], &HostAuthorization::new())
        .unwrap_err();
    assert_eq!(error.package, "other");
    assert_eq!(error.field, "package");
    assert!(error.message.contains("未在 API4 清单"), "{error}");

    let error = preflight
        .compile_declarations(
            &[declared, identity_file()],
            &HostAuthorization::with_stable_entity_id(),
        )
        .unwrap_err();
    assert_eq!(error.package, "engine");
    assert_eq!(error.field, "package");
    assert!(error.message.contains("宿主可信"), "{error}");
}

#[test]
fn api4_preflight_rejects_forged_engine_and_allows_trusted_engine() {
    let forged = ManifestInput::new(
        "mods/engine/mod.json",
        r#"{"id":"engine","version":1,"engine_api":4,"declarations":["data/identity.jsonc"]}"#,
    );
    let error = preflight_api4(&[forged]).unwrap_err();
    assert_eq!(error.package, "engine");
    assert_eq!(error.field, "id");
    assert!(error.message.contains("宿主"), "{error}");

    let preflight = preflight_api4(&[
        ManifestInput::trusted_engine(
            "base/engine/mod.json",
            r#"{"id":"engine","version":1,"engine_api":4,"declarations":["data/identity.jsonc"]}"#,
        ),
        ManifestInput::new(
            "lab/mod.json",
            r#"{"id":"lab","version":1,"engine_api":4,"declarations":["data/prototypes.jsonc"]}"#,
        ),
    ])
    .unwrap();
    let lab_proto = DeclarationFile::new(
        "lab",
        "data/prototypes.jsonc",
        r#"{"prototypes":[{"id":"lab:probe","residence":"global","components":{"engine:identity":{}}}]}"#,
    );
    let definition = preflight
        .compile_declarations(
            &[lab_proto, identity_file()],
            &HostAuthorization::with_stable_entity_id(),
        )
        .unwrap();
    assert!(definition.component(ENGINE_IDENTITY).is_some());
    assert!(definition
        .prototype("lab:probe")
        .unwrap()
        .components
        .contains_key(ENGINE_IDENTITY));
}

#[test]
fn prototype_can_override_dynamic_field_values() {
    let source = PROTOTYPES_JSON.replace(
        "\"lab:thermal\": {}",
        "\"lab:thermal\": {\"current_mc\": 21000}",
    );
    let definition = compile(
        &[
            identity_file(),
            components_file(COMPONENTS_JSON),
            prototypes_file(&source),
        ],
        &HostAuthorization::with_stable_entity_id(),
    )
    .unwrap();
    let prototype = definition.prototype("lab:incubator").unwrap();
    assert_eq!(
        prototype.components["lab:thermal"].values.get("current_mc"),
        Some(&FieldValue::I32(21000))
    );
}

#[derive(Component)]
struct CoreGauge {
    current: i32,
    max: i32,
}

fn read_core_gauge(gauge: &CoreGauge, field: FieldId) -> Option<FieldValue> {
    match field.get() {
        1 => Some(FieldValue::I32(gauge.current)),
        2 => Some(FieldValue::I32(gauge.max)),
        _ => None,
    }
}

fn restore_core_gauge(fields: &BTreeMap<FieldId, FieldValue>) -> Result<CoreGauge, String> {
    let current = match fields.get(&FieldId::new(1)) {
        Some(FieldValue::I32(value)) => *value,
        _ => return Err("缺少 current".to_string()),
    };
    let max = match fields.get(&FieldId::new(2)) {
        Some(FieldValue::I32(value)) => *value,
        _ => return Err("缺少 max".to_string()),
    };
    Ok(CoreGauge { current, max })
}

fn core_gauge_type_id() -> StableTypeId {
    StableTypeId::new(17)
}

fn core_gauge_spec() -> NativeComponentSpec {
    NativeComponentSpec::new("core:gauge", "core:gauge", core_gauge_type_id(), 1).with_fields([
        NativeFieldSpec::i32("current", FieldId::new(1)),
        NativeFieldSpec::i32("max", FieldId::new(2)),
    ])
}

fn authorized_core_host() -> HostAuthorization {
    let mut host = HostAuthorization::new();
    host.register_persistent_native_component::<CoreGauge>(
        core_gauge_spec(),
        read_core_gauge,
        restore_core_gauge,
    )
    .unwrap();
    host
}

const CORE_DYNAMIC_MANIFEST: &str =
    r#"{"id":"core","version":1,"engine_api":4,"declarations":["data/core.jsonc"]}"#;

const CORE_GAUGE_DYNAMIC_JSON: &str = r#"{
  "components": [{
    "id": "core:gauge",
    "type_id": 17,
    "version": 1,
    "persist": true,
    "fields": {
      "current": { "id": 1, "type": "i32", "default": 10, "audience": "server_only" },
      "max": { "id": 2, "type": "i32", "default": 10 }
    }
  }]
}"#;

fn core_dynamic_preflight() -> crate::modding::Api4Preflight {
    preflight_api4(&[ManifestInput::trusted_core(
        "base/core/mod.json",
        CORE_DYNAMIC_MANIFEST,
    )])
    .unwrap()
}

fn compile_core_dynamic(
    declaration: &str,
    host: &HostAuthorization,
) -> Result<super::FrozenDefinition, super::Diagnostic> {
    core_dynamic_preflight().compile_declarations(
        &[DeclarationFile::new("core", "data/core.jsonc", declaration)],
        host,
    )
}

#[test]
fn trusted_core_dynamic_component_requires_exact_host_registration_and_switches_storage() {
    let host = authorized_core_host();
    let preflight = core_dynamic_preflight();
    let declaration = DeclarationFile::new("core", "data/core.jsonc", CORE_GAUGE_DYNAMIC_JSON);

    let definition = preflight
        .compile_declarations(std::slice::from_ref(&declaration), &host)
        .unwrap();
    let gauge = definition.component("core:gauge").unwrap();
    assert_eq!(gauge.type_id, core_gauge_type_id());
    assert_eq!(gauge.version, 1);
    assert!(gauge.persist);
    assert_eq!(gauge.access, Access::ReadWrite);
    assert!(gauge.binding.is_none());
    assert_eq!(
        gauge.field("current").unwrap().default,
        Some(FieldValue::I32(10))
    );
    assert_eq!(
        gauge.field("current").unwrap().audience,
        Audience::ServerOnly
    );

    let simulation = preflight
        .compile_simulation(&[declaration], &[], &[], &host, &RuleCapabilities::new())
        .unwrap();
    assert_eq!(simulation.definition(), &definition);
    let registry = simulation.native_registry();
    assert!(registry.spec_by_component_id("core:gauge").is_none());
    assert!(registry.spec_by_binding("core:gauge").is_none());
    assert!(registry.spec_by_type_id(core_gauge_type_id()).is_none());
    assert_eq!(registry.specs().count(), 0);

    let mut world = World::new();
    let dynamic = DynamicWorld::bind_compiled(&mut world, &simulation).unwrap();
    let entity = world.spawn_empty().id();
    assert!(dynamic
        .add_component(&mut world, entity, core_gauge_type_id())
        .unwrap());
    assert_eq!(
        dynamic
            .read_field(&world, entity, core_gauge_type_id(), FieldId::new(1))
            .unwrap(),
        DynamicValue::I32(10)
    );
    dynamic
        .write_field(
            &mut world,
            entity,
            core_gauge_type_id(),
            FieldId::new(1),
            FieldValue::I32(4),
        )
        .unwrap();
    assert_eq!(
        dynamic
            .read_field(&world, entity, core_gauge_type_id(), FieldId::new(1))
            .unwrap(),
        DynamicValue::I32(4)
    );
    assert!(world.get::<CoreGauge>(entity).is_none());
}

#[test]
fn trusted_core_dynamic_component_rejects_inexact_or_untrusted_authorization() {
    let host = authorized_core_host();
    let base = CORE_GAUGE_DYNAMIC_JSON;

    let missing = compile_core_dynamic(base, &HostAuthorization::new()).unwrap_err();
    assert_eq!(missing.field, "components[0].id");
    assert!(missing.message.contains("未在宿主原生注册表"), "{missing}");

    let wrong_id = compile_core_dynamic(
        &base.replace("\"id\": \"core:gauge\"", "\"id\": \"core:other\""),
        &host,
    )
    .unwrap_err();
    assert_eq!(wrong_id.field, "components[0].id");
    assert!(
        wrong_id.message.contains("未在宿主原生注册表"),
        "{wrong_id}"
    );

    let wrong_type =
        compile_core_dynamic(&base.replace("\"type_id\": 17", "\"type_id\": 18"), &host)
            .unwrap_err();
    assert_eq!(wrong_type.field, "components[0].type_id");
    assert!(wrong_type.message.contains("不一致"), "{wrong_type}");

    for bad_type in [1, 2, 1000, 7001, 0] {
        let source = base.replace("\"type_id\": 17", &format!("\"type_id\": {bad_type}"));
        let error = compile_core_dynamic(&source, &host).unwrap_err();
        assert_eq!(error.field, "components[0].type_id", "{error}");
    }

    let wrong_version =
        compile_core_dynamic(&base.replace("\"version\": 1", "\"version\": 2"), &host).unwrap_err();
    assert_eq!(wrong_version.field, "components[0].version");
    assert!(
        wrong_version.message.contains("宿主授权版本"),
        "{wrong_version}"
    );

    let not_persistent_decl = compile_core_dynamic(
        &base.replace("\"persist\": true", "\"persist\": false"),
        &host,
    )
    .unwrap_err();
    assert_eq!(not_persistent_decl.field, "components[0].persist");
    assert!(
        not_persistent_decl.message.contains("persist: true"),
        "{not_persistent_decl}"
    );

    let mut non_persistent_host = HostAuthorization::new();
    non_persistent_host
        .register_native_component::<CoreGauge>(core_gauge_spec(), read_core_gauge)
        .unwrap();
    let not_persistent_host = compile_core_dynamic(base, &non_persistent_host).unwrap_err();
    assert_eq!(not_persistent_host.field, "components[0].persist");
    assert!(
        not_persistent_host.message.contains("可持久化"),
        "{not_persistent_host}"
    );

    let wrong_field_id = compile_core_dynamic(
        &base.replace(
            "\"current\": { \"id\": 1, \"type\": \"i32\", \"default\": 10, \"audience\": \"server_only\" }",
            "\"current\": { \"id\": 3, \"type\": \"i32\", \"default\": 10, \"audience\": \"server_only\" }",
        ),
        &host,
    )
    .unwrap_err();
    assert_eq!(wrong_field_id.field, "components[0].fields.current.id");
    assert!(
        wrong_field_id.message.contains("宿主授权 1"),
        "{wrong_field_id}"
    );

    let wrong_field_type = compile_core_dynamic(
        &base.replace(
            "\"max\": { \"id\": 2, \"type\": \"i32\", \"default\": 10 }",
            "\"max\": { \"id\": 2, \"type\": \"bool\", \"default\": false }",
        ),
        &host,
    )
    .unwrap_err();
    assert_eq!(wrong_field_type.field, "components[0].fields.max.type");
    assert!(
        wrong_field_type.message.contains("宿主授权不一致"),
        "{wrong_field_type}"
    );

    let missing_field = compile_core_dynamic(
        &base.replace(
            ",\n      \"max\": { \"id\": 2, \"type\": \"i32\", \"default\": 10 }",
            "",
        ),
        &host,
    )
    .unwrap_err();
    assert_eq!(missing_field.field, "components[0].fields");
    assert!(
        missing_field.message.contains("缺少宿主授权字段 max"),
        "{missing_field}"
    );

    let extra_field = compile_core_dynamic(
        &base.replace(
            "\"max\": { \"id\": 2, \"type\": \"i32\", \"default\": 10 }",
            "\"max\": { \"id\": 2, \"type\": \"i32\", \"default\": 10 }, \"extra\": { \"id\": 3, \"type\": \"i32\", \"default\": 0 }",
        ),
        &host,
    )
    .unwrap_err();
    assert_eq!(extra_field.field, "components[0].fields.extra");
    assert!(
        extra_field.message.contains("未获宿主授权"),
        "{extra_field}"
    );

    let expanded_audience = compile_core_dynamic(
        &base.replace("\"audience\": \"server_only\"", "\"audience\": \"owner\""),
        &host,
    )
    .unwrap_err();
    assert_eq!(
        expanded_audience.field,
        "components[0].fields.current.audience"
    );
    assert!(
        expanded_audience.message.contains("受众不得扩大"),
        "{expanded_audience}"
    );

    let low_level = compile(
        &[DeclarationFile::new(
            "core",
            "data/core.jsonc",
            CORE_GAUGE_DYNAMIC_JSON,
        )],
        &host,
    )
    .unwrap_err();
    assert_eq!(low_level.field, "components[0].type_id");
    assert!(low_level.message.contains("宿主可信"), "{low_level}");

    let lab_manifest =
        r#"{"id":"lab","version":1,"engine_api":4,"declarations":["data/lab.jsonc"]}"#;
    let lab_preflight =
        preflight_api4(&[ManifestInput::new("mods/lab/mod.json", lab_manifest)]).unwrap();
    let lab_declaration = DeclarationFile::new(
        "lab",
        "data/lab.jsonc",
        r#"{"components":[{"id":"lab:gauge","type_id":17,"version":1,"persist":true,"fields":{"current":{"id":1,"type":"i32","default":10},"max":{"id":2,"type":"i32","default":10}}}]}"#,
    );
    let ordinary = lab_preflight
        .compile_declarations(&[lab_declaration], &host)
        .unwrap_err();
    assert_eq!(ordinary.field, "components[0].type_id");
    assert!(ordinary.message.contains("核心保留类型 ID"), "{ordinary}");

    let identity_declaration = DeclarationFile::new(
        "core",
        "data/core.jsonc",
        base.replace("\"id\": \"core:gauge\"", "\"id\": \"engine:identity\""),
    );
    let identity = core_dynamic_preflight()
        .compile_declarations(&[identity_declaration], &host)
        .unwrap_err();
    assert_eq!(identity.field, "components[0].id");
    assert!(identity.message.contains("不属于声明包"), "{identity}");
}

#[test]
fn external_prototypes_cannot_assign_core_dynamic_component_fields() {
    let host = authorized_core_host();
    let core_manifest =
        r#"{"id":"core","version":1,"engine_api":4,"declarations":["data/core.jsonc"]}"#;
    let lab_manifest = r#"{"id":"lab","version":1,"engine_api":4,"load_after":["core"],"declarations":["data/prototypes.jsonc"]}"#;
    let preflight = preflight_api4(&[
        ManifestInput::trusted_core("base/core/mod.json", core_manifest),
        ManifestInput::new("mods/lab/mod.json", lab_manifest),
    ])
    .unwrap();
    let core = DeclarationFile::new("core", "data/core.jsonc", CORE_GAUGE_DYNAMIC_JSON);
    let assignment = DeclarationFile::new(
        "lab",
        "data/prototypes.jsonc",
        r#"{"prototypes":[{"id":"lab:probe","residence":"global","components":{"core:gauge":{"current":99}}}]}"#,
    );
    let error = preflight
        .compile_declarations(&[core.clone(), assignment], &host)
        .unwrap_err();
    assert_eq!(error.package, "lab");
    assert_eq!(error.field, "prototypes[0].components.core:gauge.current");
    assert!(error.message.contains("非法写入"), "{error}");

    let selection = DeclarationFile::new(
        "lab",
        "data/prototypes.jsonc",
        r#"{"prototypes":[{"id":"lab:probe","residence":"global","components":{"core:gauge":{}}}]}"#,
    );
    let definition = preflight
        .compile_declarations(&[core, selection], &host)
        .unwrap();
    assert!(definition
        .prototype("lab:probe")
        .unwrap()
        .components
        .contains_key("core:gauge"));
}
