//! §5.3 schema 2 原样规则夹具与规则编译反例。

use super::{
    compile_rules, ActionPlan, CompiledRules, ConditionPlan, ConstValue, HostCapabilityError,
    HostRequestArgument, HostRequestCapability, HostRequestShape, RuleCapabilities, RuleOp,
    RulePhase, RulePlan, TriggerPlan, ValueExpr,
};
use crate::definition::{
    compile, Access, DeclarationFile, Diagnostic, FieldId, FieldValue, FrozenDefinition,
    HostAuthorization, NativeComponentSpec, NativeFieldSpec, StableTypeId, ValueType,
};
use crate::modding::{preflight_api4, Api4Preflight, ManifestInput};
use crate::rules::MAX_WATCHERS;
use crate::simulation::eval::{evaluate, FieldKey};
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

const HEAT_JSON: &str = r#"{
  "schema": 2,
  "definitions": [
    {
      "id": "lab:heat",
      "phase": "engine:simulate",
      "priority": 0,
      "query": { "all": ["lab:thermal", "lab:heater"] },
      "when": {
        "all": [
          { "op": "core:eq", "left": { "field": "lab:heater.enabled" }, "right": true },
          {
            "op": "core:lt",
            "left":  { "field": "lab:thermal.current_mc" },
            "right": { "field": "lab:thermal.target_mc" }
          }
        ]
      },
      "trigger": { "kind": "interval", "ticks": 5 },
      "actions": [
        {
          "op": "core:step_toward_i32",
          "write": "lab:thermal.current_mc",
          "target": { "field": "lab:thermal.target_mc" },
          "step": { "field": "lab:heater.step_mc" }
        }
      ]
    }
  ],
  "overrides": []
}"#;

const ENGINE_MANIFEST: &str = r#"{"id":"engine","version":1,"engine_api":4}"#;
const LAB_MANIFEST: &str = r#"{
  "id": "lab",
  "version": 1,
  "engine_api": 4,
  "declarations": ["data/components.jsonc", "data/prototypes.jsonc"],
  "rules": ["rules/heat.jsonc"],
  "views": ["views/thermal.jsonc"]
}"#;

fn base_preflight() -> Api4Preflight {
    preflight_api4(&[
        ManifestInput::trusted_engine("base/engine/mod.json", ENGINE_MANIFEST),
        ManifestInput::new("mods/lab/mod.json", LAB_MANIFEST),
    ])
    .expect("§5.1 清单预检必须成功")
}

fn catalog() -> FrozenDefinition {
    compile(
        &[
            DeclarationFile::new("engine", "data/identity.jsonc", IDENTITY_JSON),
            DeclarationFile::new("lab", "data/components.jsonc", COMPONENTS_JSON),
        ],
        &HostAuthorization::with_stable_entity_id(),
    )
    .expect("§5.1-5.2 声明夹具必须成功")
}

fn rule_file(source: &str) -> DeclarationFile {
    DeclarationFile::new("lab", "rules/heat.jsonc", source)
}

fn compile_heat(source: &str) -> Result<CompiledRules, Diagnostic> {
    compile_rules(
        &base_preflight(),
        &catalog(),
        &[rule_file(source)],
        &RuleCapabilities::with_core_ops(),
    )
}

fn compile_version(
    source: &str,
    capabilities: &RuleCapabilities,
) -> Result<CompiledRules, Diagnostic> {
    compile_rules(
        &base_preflight(),
        &catalog(),
        &[rule_file(source)],
        capabilities,
    )
}

fn assert_diag(error: Diagnostic, file: &str, field: &str, needle: &str) {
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

fn compile_units_rule(op: &str) -> Result<CompiledRules, Diagnostic> {
    let unit_components = DeclarationFile::new(
        "lab",
        "data/components.jsonc",
        r#"{"components":[{"id":"lab:units","type_id":7003,"version":1,"persist":false,"fields":{"a":{"id":1,"type":"i32","default":1,"unit":"metre"},"b":{"id":2,"type":"i32","default":1,"unit":"second"}}}]}"#,
    );
    let unit_catalog = compile(
        &[unit_components],
        &HostAuthorization::with_stable_entity_id(),
    )
    .expect("单位夹具应编译成功");
    let unit_preflight = preflight_api4(&[ManifestInput::new(
        "mods/lab/mod.json",
        r#"{"id":"lab","version":1,"engine_api":4,"rules":["rules/units.jsonc"]}"#,
    )])
    .expect("单位规则清单应预检成功");
    let source = format!(
        r#"{{"schema":2,"definitions":[{{"id":"lab:units_rule","phase":"engine:simulate","priority":0,"query":{{"all":["lab:units"]}},"when":{{"all":[{{"op":"{op}","left":{{"field":"lab:units.a"}},"right":{{"field":"lab:units.b"}}}}]}},"trigger":{{"kind":"interval","ticks":1}},"actions":[{{"op":"core:step_toward_i32","write":"lab:units.a","target":2,"step":1}}]}}],"overrides":[]}}"#
    );
    let unit_rule = DeclarationFile::new("lab", "rules/units.jsonc", source);
    compile_rules(
        &unit_preflight,
        &unit_catalog,
        &[unit_rule],
        &RuleCapabilities::with_core_ops(),
    )
}

fn lte_matches(plan: &RulePlan, current: i32, target: i32) -> bool {
    let mut fields = BTreeMap::new();
    fields.insert(
        FieldKey {
            component_id: StableTypeId::new(7002),
            field_id: FieldId::new(1),
        },
        FieldValue::Bool(true),
    );
    fields.insert(
        FieldKey {
            component_id: StableTypeId::new(7001),
            field_id: FieldId::new(1),
        },
        FieldValue::I32(current),
    );
    fields.insert(
        FieldKey {
            component_id: StableTypeId::new(7001),
            field_id: FieldId::new(2),
        },
        FieldValue::I32(target),
    );
    evaluate(plan, 1, None, |address| {
        fields.get(&FieldKey::from_address(address)).copied()
    })
    .expect("lte 规则求值应成功")
    .next_due
        == Some(6)
}

#[test]
fn section_5_3_compiles_to_typed_plan_resolved_by_stable_ids() {
    let compiled = compile_heat(HEAT_JSON).unwrap();
    assert_eq!(compiled.len(), 1);
    let rule = compiled.rule("lab:heat").unwrap();
    assert_eq!(rule.phase, RulePhase::EngineSimulate);
    assert_eq!(rule.priority, 0);
    assert_eq!(rule.query.all.len(), 2);
    assert_eq!(rule.query.all[0].id, "lab:thermal");
    assert_eq!(rule.query.all[0].type_id.get(), 7001);
    assert_eq!(rule.query.all[1].id, "lab:heater");
    assert_eq!(rule.query.all[1].type_id.get(), 7002);

    assert_eq!(rule.when.len(), 2);
    let ConditionPlan::Eq { left, right } = &rule.when[0] else {
        panic!("第一条条件必须是 eq");
    };
    let ValueExpr::Field(enabled) = left else {
        panic!("enabled 必须解析成字段");
    };
    assert_eq!(enabled.component, "lab:heater");
    assert_eq!(enabled.component_id.get(), 7002);
    assert_eq!(enabled.field, "enabled");
    assert_eq!(enabled.field_id, FieldId::new(1));
    assert_eq!(enabled.value_type, ValueType::Bool);
    assert_eq!(enabled.unit, None);
    assert_eq!(enabled.access, Access::ReadWrite);
    assert_eq!(right, &ValueExpr::Const(ConstValue::Bool(true)));

    let ConditionPlan::Lt { left, right } = &rule.when[1] else {
        panic!("第二条条件必须是 lt");
    };
    let ValueExpr::Field(current) = left else {
        panic!("current_mc 必须解析成字段");
    };
    let ValueExpr::Field(target) = right else {
        panic!("target_mc 必须解析成字段");
    };
    assert_eq!(current.component_id.get(), 7001);
    assert_eq!(current.field_id, FieldId::new(1));
    assert_eq!(current.value_type, ValueType::I32);
    assert_eq!(current.unit.as_deref(), Some("milli_celsius"));
    assert_eq!(target.field_id, FieldId::new(2));
    assert_eq!(target.unit.as_deref(), Some("milli_celsius"));

    assert_eq!(rule.trigger, TriggerPlan::Interval { ticks: 5 });
    assert_eq!(rule.actions.len(), 1);
    let ActionPlan::StepTowardI32 {
        write,
        target,
        step,
    } = &rule.actions[0]
    else {
        panic!("§5.3 第一个动作必须是 step_toward_i32");
    };
    assert_eq!(write.component, "lab:thermal");
    assert_eq!(write.component_id.get(), 7001);
    assert_eq!(write.field, "current_mc");
    assert_eq!(write.field_id, FieldId::new(1));
    assert_eq!(write.access, Access::ReadWrite);
    let ValueExpr::Field(target_field) = target else {
        panic!("target 必须解析成字段");
    };
    assert_eq!(target_field.field_id, FieldId::new(2));
    let ValueExpr::Field(step_field) = step else {
        panic!("step 必须解析成字段");
    };
    assert_eq!(step_field.component, "lab:heater");
    assert_eq!(step_field.component_id.get(), 7002);
    assert_eq!(step_field.field_id, FieldId::new(2));
    assert_eq!(step_field.min, Some(1));
}

#[test]
fn action_order_is_preserved() {
    let source = r#"{
      "schema": 2,
      "definitions": [{
        "id": "lab:two",
        "phase": "engine:simulate",
        "priority": 0,
        "query": { "all": ["lab:heater", "lab:thermal"] },
        "when": {
          "all": [
            {
              "op": "core:lt",
              "left": { "field": "lab:thermal.current_mc" },
              "right": { "field": "lab:thermal.target_mc" }
            },
            {
              "op": "core:eq",
              "left": { "field": "lab:heater.enabled" },
              "right": true
            }
          ]
        },
        "trigger": { "kind": "interval", "ticks": 1 },
        "actions": [
          {
            "op": "core:step_toward_i32",
            "write": "lab:thermal.current_mc",
            "target": { "field": "lab:thermal.target_mc" },
            "step": { "field": "lab:heater.step_mc" }
          },
          {
            "op": "core:step_toward_i32",
            "write": "lab:thermal.target_mc",
            "target": 21000,
            "step": 250
          }
        ]
      }],
      "overrides": []
    }"#;
    let compiled = compile_heat(source).unwrap();
    let rule = compiled.rule("lab:two").unwrap();
    assert_eq!(rule.query.all[0].id, "lab:thermal");
    assert_eq!(rule.query.all[1].id, "lab:heater");
    assert!(matches!(rule.when[0], ConditionPlan::Lt { .. }));
    assert!(matches!(rule.when[1], ConditionPlan::Eq { .. }));
    assert_eq!(rule.actions.len(), 2);
    let ActionPlan::StepTowardI32 { write: first, .. } = &rule.actions[0] else {
        panic!();
    };
    let ActionPlan::StepTowardI32 { write: second, .. } = &rule.actions[1] else {
        panic!();
    };
    assert_eq!(first.field, "current_mc");
    assert_eq!(second.field, "target_mc");
}

#[test]
fn rule_files_match_preflight_one_to_one() {
    let preflight = preflight_api4(&[
        ManifestInput::trusted_engine("base/engine/mod.json", ENGINE_MANIFEST),
        ManifestInput::new(
            "mods/lab/mod.json",
            r#"{"id":"lab","version":1,"engine_api":4,"rules":["rules/heat.jsonc","rules/extra.jsonc"]}"#,
        ),
    ])
    .unwrap();
    let error = compile_rules(
        &preflight,
        &catalog(),
        &[rule_file(HEAT_JSON)],
        &RuleCapabilities::with_core_ops(),
    )
    .unwrap_err();
    assert_diag(error, "rules/extra.jsonc", "rules", "缺少清单");

    let error = compile_rules(
        &base_preflight(),
        &catalog(),
        &[rule_file(HEAT_JSON), rule_file(HEAT_JSON)],
        &RuleCapabilities::with_core_ops(),
    )
    .unwrap_err();
    assert_diag(error, "rules/heat.jsonc", "file", "重复");

    let extra = DeclarationFile::new("lab", "rules/other.jsonc", HEAT_JSON);
    let error = compile_rules(
        &base_preflight(),
        &catalog(),
        &[extra],
        &RuleCapabilities::with_core_ops(),
    )
    .unwrap_err();
    assert_diag(error, "rules/other.jsonc", "file", "未在清单 rules");

    let foreign = DeclarationFile::new("other", "rules/heat.jsonc", HEAT_JSON);
    let error = compile_rules(
        &base_preflight(),
        &catalog(),
        &[foreign],
        &RuleCapabilities::with_core_ops(),
    )
    .unwrap_err();
    assert_diag(error, "rules/heat.jsonc", "package", "未在 API4 清单");

    let untrusted =
        preflight_api4(&[ManifestInput::new("mods/lab/mod.json", LAB_MANIFEST)]).unwrap();
    let untrusted_engine = DeclarationFile::new("engine", "rules/base.jsonc", HEAT_JSON);
    let error = compile_rules(
        &untrusted,
        &catalog(),
        &[untrusted_engine],
        &RuleCapabilities::with_core_ops(),
    )
    .unwrap_err();
    assert_diag(error, "rules/base.jsonc", "package", "宿主可信清单授权");
}

#[test]
fn schema_overrides_unknown_keys_and_duplicate_rule_id_are_rejected() {
    let wrong_schema = HEAT_JSON.replace("\"schema\": 2", "\"schema\": 1");
    let error = compile_heat(&wrong_schema).unwrap_err();
    assert_diag(error, "rules/heat.jsonc", "schema", "仅支持 schema 2");

    let non_empty = HEAT_JSON.replace("\"overrides\": []", "\"overrides\": [{}]");
    let error = compile_heat(&non_empty).unwrap_err();
    assert_diag(error, "rules/heat.jsonc", "overrides", "非空 overrides");

    let root_extra =
        HEAT_JSON.replace("\"overrides\": []", "\"overrides\": [],\n  \"extra\": true");
    let error = compile_heat(&root_extra).unwrap_err();
    assert_diag(error, "rules/heat.jsonc", "extra", "未知字段");

    let rule_extra = HEAT_JSON.replace(
        "\"priority\": 0,",
        "\"priority\": 0,\n      \"enabled\": true,",
    );
    let error = compile_heat(&rule_extra).unwrap_err();
    assert_diag(
        error,
        "rules/heat.jsonc",
        "definitions[0].enabled",
        "未知字段",
    );

    let wrong_phase = HEAT_JSON.replace("\"engine:simulate\"", "\"engine:other\"");
    let error = compile_heat(&wrong_phase).unwrap_err();
    assert_diag(
        error,
        "rules/heat.jsonc",
        "definitions[0].phase",
        "engine:simulate",
    );

    let preflight = preflight_api4(&[
        ManifestInput::trusted_engine("base/engine/mod.json", ENGINE_MANIFEST),
        ManifestInput::new(
            "mods/lab/mod.json",
            r#"{"id":"lab","version":1,"engine_api":4,"rules":["rules/heat.jsonc","rules/heat2.jsonc"]}"#,
        ),
    ])
    .unwrap();
    let second = DeclarationFile::new("lab", "rules/heat2.jsonc", HEAT_JSON);
    let error = compile_rules(
        &preflight,
        &catalog(),
        &[second, rule_file(HEAT_JSON)],
        &RuleCapabilities::with_core_ops(),
    )
    .unwrap_err();
    assert_diag(
        error,
        "rules/heat2.jsonc",
        "definitions[0].id",
        "重复规则 ID",
    );
}

#[test]
fn ids_queries_and_cross_package_permissions_are_checked() {
    let bad_id = HEAT_JSON.replace("\"lab:heat\"", "\"other:heat\"");
    let error = compile_heat(&bad_id).unwrap_err();
    assert_diag(
        error,
        "rules/heat.jsonc",
        "definitions[0].id",
        "不属于声明包",
    );

    let missing_component = HEAT_JSON.replace("\"lab:heater\"]", "\"lab:missing\"]");
    let error = compile_heat(&missing_component).unwrap_err();
    assert_diag(
        error,
        "rules/heat.jsonc",
        "definitions[0].query.all[1]",
        "不存在组件",
    );

    let missing_query = HEAT_JSON.replace(
        "\"query\": { \"all\": [\"lab:thermal\", \"lab:heater\"] }",
        "\"query\": { \"all\": [\"lab:thermal\"] }",
    );
    let error = compile_heat(&missing_query).unwrap_err();
    assert_diag(
        error,
        "rules/heat.jsonc",
        "definitions[0].when.all[0].left.field",
        "query.all",
    );

    let other_component = DeclarationFile::new(
        "other",
        "data/sensor.jsonc",
        r#"{"components":[{"id":"other:sensor","type_id":7200,"version":1,"persist":false,"fields":{"value":{"id":1,"type":"i32","default":0}}}]}"#,
    );
    let cross_catalog = compile(
        &[
            DeclarationFile::new("lab", "data/components.jsonc", COMPONENTS_JSON),
            other_component,
        ],
        &HostAuthorization::with_stable_entity_id(),
    )
    .unwrap();
    let cross_source = HEAT_JSON.replace("\"lab:heater\"]", "\"lab:heater\", \"other:sensor\"]");
    let unauthorized = preflight_api4(&[ManifestInput::new(
        "mods/lab/mod.json",
        r#"{"id":"lab","version":1,"engine_api":4,"rules":["rules/heat.jsonc"]}"#,
    )])
    .unwrap();
    let error = compile_rules(
        &unauthorized,
        &cross_catalog,
        &[rule_file(&cross_source)],
        &RuleCapabilities::with_core_ops(),
    )
    .unwrap_err();
    assert_diag(
        error,
        "rules/heat.jsonc",
        "definitions[0].query.all[2]",
        "硬依赖",
    );

    let authorized = preflight_api4(&[
        ManifestInput::new(
            "mods/lab/mod.json",
            r#"{"id":"lab","version":1,"engine_api":4,"load_after":["other"],"rules":["rules/heat.jsonc"]}"#,
        ),
        ManifestInput::new(
            "mods/other/mod.json",
            r#"{"id":"other","version":1,"engine_api":4}"#,
        ),
    ])
    .unwrap();
    let compiled = compile_rules(
        &authorized,
        &cross_catalog,
        &[rule_file(&cross_source)],
        &RuleCapabilities::with_core_ops(),
    )
    .unwrap();
    let rule = compiled.rule("lab:heat").unwrap();
    assert_eq!(rule.query.all[2].id, "other:sensor");
    assert_eq!(rule.query.all[2].type_id.get(), 7200);
}

#[test]
fn operators_types_units_and_capabilities_are_checked() {
    let unknown_op = HEAT_JSON.replace("\"op\": \"core:eq\"", "\"op\": \"core:gt\"");
    let error = compile_heat(&unknown_op).unwrap_err();
    assert_diag(
        error,
        "rules/heat.jsonc",
        "definitions[0].when.all[0].op",
        "未知操作",
    );

    let mut limited = RuleCapabilities::new();
    limited.register(RuleOp::Eq).register(RuleOp::Lt);
    let error = compile_version(HEAT_JSON, &limited).unwrap_err();
    assert_diag(
        error,
        "rules/heat.jsonc",
        "definitions[0].actions[0].op",
        "能力允许列表",
    );

    let empty = RuleCapabilities::new();
    let error = compile_version(HEAT_JSON, &empty).unwrap_err();
    assert_diag(
        error,
        "rules/heat.jsonc",
        "definitions[0].when.all[0].op",
        "能力允许列表",
    );

    let type_mismatch = HEAT_JSON.replace("\"right\": true", "\"right\": 1");
    let error = compile_heat(&type_mismatch).unwrap_err();
    assert_diag(
        error,
        "rules/heat.jsonc",
        "definitions[0].when.all[0].right",
        "类型不匹配",
    );

    let lt_bool = HEAT_JSON.replacen("\"lab:thermal.current_mc\"", "\"lab:heater.enabled\"", 1);
    let error = compile_heat(&lt_bool).unwrap_err();
    assert_diag(
        error,
        "rules/heat.jsonc",
        "definitions[0].when.all[1].left",
        "要求 i32",
    );

    let error = compile_units_rule("core:lt").unwrap_err();
    assert_diag(
        error,
        "rules/units.jsonc",
        "definitions[0].when.all[0].right",
        "单位不匹配",
    );
}

#[test]
fn on_enter_trigger_compiles_and_rejects_ticks_or_unknown_keys() {
    let source = HEAT_JSON.replace(
        "\"kind\": \"interval\", \"ticks\": 5",
        "\"kind\": \"on_enter\"",
    );
    let compiled = compile_heat(&source).expect("on_enter 应可编译");
    assert_eq!(
        compiled.rule("lab:heat").unwrap().trigger,
        TriggerPlan::OnEnter
    );

    for bad in [
        "\"kind\": \"on_enter\", \"ticks\": 1",
        "\"kind\": \"on_enter\", \"ticks\": null",
    ] {
        let invalid = HEAT_JSON.replace("\"kind\": \"interval\", \"ticks\": 5", bad);
        let error = compile_heat(&invalid).unwrap_err();
        assert_diag(
            error,
            "rules/heat.jsonc",
            "definitions[0].trigger.ticks",
            "ticks",
        );
    }
    let extra = HEAT_JSON.replace(
        "\"kind\": \"interval\", \"ticks\": 5",
        "\"kind\": \"on_enter\", \"extra\": 1",
    );
    let error = compile_heat(&extra).unwrap_err();
    assert_diag(
        error,
        "rules/heat.jsonc",
        "definitions[0].trigger.extra",
        "未知字段",
    );
}

fn host_request_rule(phase: &str, action: &str) -> String {
    format!(
        r#"{{"schema":2,"definitions":[{{"id":"lab:heat","phase":"{phase}","priority":0,"query":{{"all":["lab:thermal"]}},"when":{{"all":[{{"op":"core:eq","left":{{"field":"lab:thermal.current_mc"}},"right":{{"field":"lab:thermal.current_mc"}}}}]}},"trigger":{{"kind":"on_enter"}},"actions":[{action}]}}],"overrides":[]}}"#
    )
}

fn compile_host_rule(
    source: &str,
    capabilities: &RuleCapabilities,
) -> Result<CompiledRules, Diagnostic> {
    compile_rules(
        &base_preflight(),
        &catalog(),
        &[rule_file(source)],
        capabilities,
    )
}

#[test]
fn host_request_registration_rejects_builtins_reserved_and_duplicates() {
    let mut caps = RuleCapabilities::with_core_ops();
    let builtin = caps
        .register_host_request(HostRequestCapability::new(
            "core:step_toward_i32",
            1,
            "lab:heat",
            [RulePhase::EngineSimulate],
            HostRequestShape::NoArgs,
        ))
        .unwrap_err();
    assert_eq!(
        builtin,
        HostCapabilityError::BuiltinOperation("core:step_toward_i32".into())
    );

    let reserved = caps
        .register_host_request(HostRequestCapability::new(
            "engine:vent",
            1,
            "lab:heat",
            [RulePhase::EngineSimulate],
            HostRequestShape::NoArgs,
        ))
        .unwrap_err();
    assert_eq!(
        reserved,
        HostCapabilityError::ReservedNamespace("engine:vent".into())
    );

    let invalid_rule = caps
        .register_host_request(HostRequestCapability::new(
            "lab:vent",
            1,
            "not_namespaced",
            [RulePhase::EngineSimulate],
            HostRequestShape::NoArgs,
        ))
        .unwrap_err();
    assert_eq!(
        invalid_rule,
        HostCapabilityError::InvalidRuleId("not_namespaced".into())
    );

    let engine_rule = caps
        .register_host_request(HostRequestCapability::new(
            "lab:vent",
            1,
            "engine:identity",
            [RulePhase::EngineSimulate],
            HostRequestShape::NoArgs,
        ))
        .unwrap_err();
    assert_eq!(
        engine_rule,
        HostCapabilityError::ReservedNamespace("engine:identity".into())
    );

    let core_op = caps
        .register_host_request(HostRequestCapability::new(
            "core:damage",
            1,
            "core:space",
            [RulePhase::EngineSimulate],
            HostRequestShape::NoArgs,
        ))
        .unwrap_err();
    assert_eq!(
        core_op,
        HostCapabilityError::ReservedNamespace("core:damage".into())
    );

    let mut core_rule = RuleCapabilities::with_core_ops();
    core_rule
        .register_host_request(HostRequestCapability::new(
            "lab:vent",
            1,
            "core:space",
            [RulePhase::EngineSimulate],
            HostRequestShape::NoArgs,
        ))
        .expect("宿主显式签名应允许授权可信 core: 规则");
    assert_eq!(
        core_rule.host_request("lab:vent").unwrap().rule_id,
        "core:space"
    );

    let invalid_version = caps
        .register_host_request(HostRequestCapability::new(
            "lab:vent",
            0,
            "lab:heat",
            [RulePhase::EngineSimulate],
            HostRequestShape::NoArgs,
        ))
        .unwrap_err();
    assert_eq!(invalid_version, HostCapabilityError::InvalidVersion);

    let no_phases = caps
        .register_host_request(HostRequestCapability::new(
            "lab:vent",
            1,
            "lab:heat",
            [],
            HostRequestShape::NoArgs,
        ))
        .unwrap_err();
    assert_eq!(no_phases, HostCapabilityError::EmptyPhases);

    caps.register_host_request(HostRequestCapability::new(
        "lab:vent",
        1,
        "lab:heat",
        [RulePhase::EngineSimulate],
        HostRequestShape::NoArgs,
    ))
    .unwrap();
    let duplicate = caps
        .register_host_request(HostRequestCapability::new(
            "lab:vent",
            2,
            "lab:heat",
            [RulePhase::EngineSimulate],
            HostRequestShape::NoArgs,
        ))
        .unwrap_err();
    assert_eq!(
        duplicate,
        HostCapabilityError::DuplicateOperation("lab:vent".into())
    );
}

#[test]
fn host_request_actions_validate_authorization_and_phase() {
    let source = host_request_rule("engine:simulate", r#"{"op":"lab:vent"}"#);
    let denied = compile_host_rule(&source, &RuleCapabilities::with_core_ops()).unwrap_err();
    assert_diag(
        denied,
        "rules/heat.jsonc",
        "definitions[0].actions[0].op",
        "未知操作",
    );

    let mut wrong_rule = RuleCapabilities::with_core_ops();
    wrong_rule
        .register_host_request(HostRequestCapability::new(
            "lab:vent",
            1,
            "lab:other",
            [RulePhase::EngineSimulate],
            HostRequestShape::NoArgs,
        ))
        .unwrap();
    let error = compile_host_rule(&source, &wrong_rule).unwrap_err();
    assert_diag(
        error,
        "rules/heat.jsonc",
        "definitions[0].actions[0].op",
        "未授权给规则",
    );

    let mut caps = RuleCapabilities::with_core_ops();
    caps.register_host_request(HostRequestCapability::new(
        "lab:vent",
        2,
        "lab:heat",
        [RulePhase::EngineSimulate],
        HostRequestShape::NoArgs,
    ))
    .unwrap();
    let compiled = compile_host_rule(&source, &caps).unwrap();
    assert_eq!(
        compiled.rule("lab:heat").unwrap().actions,
        vec![ActionPlan::HostRequest {
            op: "lab:vent".into(),
            version: 2,
            rule_id: "lab:heat".into(),
            phase: RulePhase::EngineSimulate,
            argument: HostRequestArgument::None,
        }]
    );
    let extra_arg = host_request_rule("engine:simulate", r#"{"op":"lab:vent","amount":1}"#);
    let error = compile_host_rule(&extra_arg, &caps).unwrap_err();
    assert_diag(
        error,
        "rules/heat.jsonc",
        "definitions[0].actions[0].amount",
        "未知字段",
    );

    let reaction = host_request_rule("engine:reaction", r#"{"op":"lab:react"}"#);
    let mut reaction_caps = RuleCapabilities::with_core_ops();
    reaction_caps
        .register_host_request(HostRequestCapability::new(
            "lab:react",
            1,
            "lab:heat",
            [RulePhase::EngineReaction],
            HostRequestShape::NoArgs,
        ))
        .unwrap();
    let error = compile_host_rule(&reaction, &reaction_caps).unwrap_err();
    assert_diag(
        error,
        "rules/heat.jsonc",
        "definitions[0].phase",
        "未显式启用",
    );
    let mut wrong_phase = reaction_caps.clone();
    wrong_phase.enable_reaction();
    let mut phase_mismatch = RuleCapabilities::with_core_ops();
    phase_mismatch.enable_reaction();
    phase_mismatch
        .register_host_request(HostRequestCapability::new(
            "lab:react",
            1,
            "lab:heat",
            [RulePhase::EngineSimulate],
            HostRequestShape::NoArgs,
        ))
        .unwrap();
    let error = compile_host_rule(&reaction, &phase_mismatch).unwrap_err();
    assert_diag(
        error,
        "rules/heat.jsonc",
        "definitions[0].actions[0].op",
        "不允许用于阶段",
    );
    let compiled = compile_host_rule(&reaction, &wrong_phase).unwrap();
    assert!(matches!(
        &compiled.rule("lab:heat").unwrap().actions[0],
        ActionPlan::HostRequest {
            phase: RulePhase::EngineReaction,
            ..
        }
    ));
}

#[test]
fn host_request_actions_validate_argument_shape() {
    let boost = host_request_rule("engine:simulate", r#"{"op":"lab:boost","amount":7}"#);
    let mut boost_caps = RuleCapabilities::with_core_ops();
    boost_caps
        .register_host_request(HostRequestCapability::new(
            "lab:boost",
            3,
            "lab:heat",
            [RulePhase::EngineSimulate],
            HostRequestShape::PositiveI32Amount,
        ))
        .unwrap();
    let compiled = compile_host_rule(&boost, &boost_caps).unwrap();
    assert_eq!(
        compiled.rule("lab:heat").unwrap().actions,
        vec![ActionPlan::HostRequest {
            op: "lab:boost".into(),
            version: 3,
            rule_id: "lab:heat".into(),
            phase: RulePhase::EngineSimulate,
            argument: HostRequestArgument::PositiveI32(7),
        }]
    );
    let zero = host_request_rule("engine:simulate", r#"{"op":"lab:boost","amount":0}"#);
    let error = compile_host_rule(&zero, &boost_caps).unwrap_err();
    assert_diag(
        error,
        "rules/heat.jsonc",
        "definitions[0].actions[0].amount",
        "必须为正",
    );
    let missing = host_request_rule("engine:simulate", r#"{"op":"lab:boost"}"#);
    let error = compile_host_rule(&missing, &boost_caps).unwrap_err();
    assert_diag(
        error,
        "rules/heat.jsonc",
        "definitions[0].actions[0].amount",
        "缺少必填字段",
    );
}

#[derive(bevy::ecs::component::Component)]
struct RuleGauge {
    current: i32,
    max: i32,
}

fn read_rule_gauge(gauge: &RuleGauge, field: FieldId) -> Option<FieldValue> {
    match field.get() {
        1 => Some(FieldValue::I32(gauge.current)),
        2 => Some(FieldValue::I32(gauge.max)),
        _ => None,
    }
}

fn restore_rule_gauge(fields: &BTreeMap<FieldId, FieldValue>) -> Result<RuleGauge, String> {
    let current = match fields.get(&FieldId::new(1)) {
        Some(FieldValue::I32(value)) => *value,
        _ => return Err("缺少 current".to_string()),
    };
    let max = match fields.get(&FieldId::new(2)) {
        Some(FieldValue::I32(value)) => *value,
        _ => return Err("缺少 max".to_string()),
    };
    Ok(RuleGauge { current, max })
}

fn core_dynamic_rule_catalog() -> (Api4Preflight, FrozenDefinition, HostAuthorization) {
    let core_manifest =
        r#"{"id":"core","version":1,"engine_api":4,"declarations":["data/core.jsonc"]}"#;
    let lab_manifest = r#"{"id":"lab","version":1,"engine_api":4,"load_after":["core"],"declarations":["data/components.jsonc"],"rules":["rules/heat.jsonc"]}"#;
    let preflight = preflight_api4(&[
        ManifestInput::trusted_core("base/core/mod.json", core_manifest),
        ManifestInput::new("mods/lab/mod.json", lab_manifest),
    ])
    .unwrap();
    let mut host = HostAuthorization::new();
    let spec = NativeComponentSpec::new("core:gauge", "core:gauge", StableTypeId::new(17), 1)
        .with_fields([
            NativeFieldSpec::i32("current", FieldId::new(1))
                .with_audience(crate::definition::Audience::Subscribers),
            NativeFieldSpec::i32("max", FieldId::new(2))
                .with_audience(crate::definition::Audience::Subscribers),
        ]);
    host.register_persistent_native_component::<RuleGauge>(
        spec,
        read_rule_gauge,
        restore_rule_gauge,
    )
    .unwrap();
    let core_declaration = DeclarationFile::new(
        "core",
        "data/core.jsonc",
        r#"{"components":[{"id":"core:gauge","type_id":17,"version":1,"persist":true,"fields":{"current":{"id":1,"type":"i32","default":10,"audience":"subscribers"},"max":{"id":2,"type":"i32","default":10,"audience":"subscribers"}}}]}"#,
    );
    let lab_declaration = DeclarationFile::new("lab", "data/components.jsonc", COMPONENTS_JSON);
    let catalog = preflight
        .compile_declarations(&[lab_declaration, core_declaration], &host)
        .unwrap();
    (preflight, catalog, host)
}

#[test]
fn core_reserved_dynamic_components_reject_rule_writes_but_allow_reads_and_thermal_control() {
    let (preflight, catalog, _host) = core_dynamic_rule_catalog();
    let write_core = r#"{
      "schema": 2,
      "definitions": [{
        "id": "lab:heat",
        "phase": "engine:simulate",
        "priority": 0,
        "query": { "all": ["core:gauge", "lab:thermal", "lab:heater"] },
        "when": { "all": [
          { "op": "core:eq", "left": { "field": "lab:heater.enabled" }, "right": true }
        ] },
        "trigger": { "kind": "interval", "ticks": 5 },
        "actions": [{
          "op": "core:step_toward_i32",
          "write": "core:gauge.current",
          "target": { "field": "core:gauge.max" },
          "step": 1
        }]
      }],
      "overrides": []
    }"#;
    let error = compile_rules(
        &preflight,
        &catalog,
        &[DeclarationFile::new("lab", "rules/heat.jsonc", write_core)],
        &RuleCapabilities::with_core_ops(),
    )
    .unwrap_err();
    assert_eq!(error.field, "definitions[0].actions[0].write");
    assert!(error.message.contains("core 保留组件"), "{error}");

    let read_core_write_thermal = r#"{
      "schema": 2,
      "definitions": [{
        "id": "lab:heat",
        "phase": "engine:simulate",
        "priority": 0,
        "query": { "all": ["core:gauge", "lab:thermal", "lab:heater"] },
        "when": { "all": [
          { "op": "core:eq", "left": { "field": "lab:heater.enabled" }, "right": true },
          { "op": "core:lt", "left": { "field": "core:gauge.current" }, "right": { "field": "core:gauge.max" } }
        ] },
        "trigger": { "kind": "interval", "ticks": 5 },
        "actions": [{
          "op": "core:step_toward_i32",
          "write": "lab:thermal.current_mc",
          "target": { "field": "lab:thermal.target_mc" },
          "step": { "field": "lab:heater.step_mc" }
        }]
      }],
      "overrides": []
    }"#;
    let compiled = compile_rules(
        &preflight,
        &catalog,
        &[DeclarationFile::new(
            "lab",
            "rules/heat.jsonc",
            read_core_write_thermal,
        )],
        &RuleCapabilities::with_core_ops(),
    )
    .unwrap();
    let rule = compiled.rule("lab:heat").unwrap();
    assert!(matches!(rule.actions[0], ActionPlan::StepTowardI32 { .. }));

    let thermal = compile_heat(HEAT_JSON).expect("普通温控动态规则必须保持可编译");
    let thermal_rule = thermal.rule("lab:heat").unwrap();
    let ActionPlan::StepTowardI32 { write, .. } = &thermal_rule.actions[0] else {
        panic!("温控规则仍应为 step_toward_i32");
    };
    assert_eq!(write.component, "lab:thermal");
    assert_eq!(write.component_id, StableTypeId::new(7001));
}

#[test]
fn trusted_core_rules_compile_with_core_rule_ids_but_ordinary_packages_cannot_impersonate() {
    let core_manifest = r#"{
      "id": "core",
      "version": 1,
      "engine_api": 4,
      "load_after": ["lab"],
      "rules": ["rules/core.jsonc"]
    }"#;
    let lab_manifest = r#"{"id":"lab","version":1,"engine_api":4}"#;
    let preflight = preflight_api4(&[
        ManifestInput::trusted_core("base/core/mod.json", core_manifest),
        ManifestInput::new("mods/lab/mod.json", lab_manifest),
    ])
    .unwrap();
    let source = r#"{
      "schema": 2,
      "definitions": [{
        "id": "core:starvation",
        "phase": "engine:simulate",
        "priority": 0,
        "query": { "all": ["lab:thermal"] },
        "when": { "all": [{
          "op": "core:lte",
          "left": { "field": "lab:thermal.current_mc" },
          "right": 20500
        }] },
        "trigger": { "kind": "on_enter" },
        "actions": [{ "op": "gameplay:damage", "amount": 1 }]
      }],
      "overrides": []
    }"#;
    let mut capabilities = RuleCapabilities::with_core_ops();
    capabilities
        .register_host_request(HostRequestCapability::new(
            "gameplay:damage",
            1,
            "core:starvation",
            [RulePhase::EngineSimulate],
            HostRequestShape::PositiveI32Amount,
        ))
        .unwrap();
    let compiled = compile_rules(
        &preflight,
        &catalog(),
        &[DeclarationFile::new("core", "rules/core.jsonc", source)],
        &capabilities,
    )
    .unwrap();
    assert_eq!(
        compiled.rule("core:starvation").unwrap().actions,
        vec![ActionPlan::HostRequest {
            op: "gameplay:damage".into(),
            version: 1,
            rule_id: "core:starvation".into(),
            phase: RulePhase::EngineSimulate,
            argument: HostRequestArgument::PositiveI32(1),
        }]
    );

    let forged_preflight = preflight_api4(&[ManifestInput::new(
        "mods/lab/mod.json",
        r#"{"id":"lab","version":1,"engine_api":4,"rules":["rules/core.jsonc"]}"#,
    )])
    .unwrap();
    let forged = compile_rules(
        &forged_preflight,
        &catalog(),
        &[DeclarationFile::new("lab", "rules/core.jsonc", source)],
        &capabilities,
    )
    .unwrap_err();
    assert_eq!(forged.field, "definitions[0].id");
    assert!(forged.message.contains("不属于声明包"), "{forged}");

    let forged_manifest = preflight_api4(&[ManifestInput::new(
        "mods/core/mod.json",
        r#"{"id":"core","version":1,"engine_api":4,"rules":["rules/core.jsonc"]}"#,
    )])
    .unwrap_err();
    assert_eq!(forged_manifest.field, "id");
    assert!(
        forged_manifest.message.contains("宿主"),
        "{forged_manifest}"
    );
}

#[test]
fn lte_compiles_and_evaluates_i32_boundaries() {
    let source = HEAT_JSON.replace("\"op\": \"core:lt\"", "\"op\": \"core:lte\"");
    let compiled = compile_heat(&source).expect("core:lte 应可编译");
    let rule = compiled.rule("lab:heat").unwrap();
    assert!(matches!(rule.when[1], ConditionPlan::Lte { .. }));
    assert!(RuleCapabilities::with_core_ops().allows(RuleOp::Lte));

    for (left, right, expected) in [
        (i32::MIN, i32::MIN, true),
        (i32::MIN, i32::MIN + 1, true),
        (i32::MIN + 1, i32::MIN, false),
        (0, 0, true),
        (1, 0, false),
        (i32::MAX, i32::MAX, true),
        (i32::MAX, i32::MAX - 1, false),
    ] {
        assert_eq!(
            lte_matches(rule, left, right),
            expected,
            "core:lte {left} <= {right}"
        );
    }
}

#[test]
fn lte_rejects_disabled_capability_type_and_units() {
    let source = HEAT_JSON.replace("\"op\": \"core:lt\"", "\"op\": \"core:lte\"");
    let mut disabled = RuleCapabilities::new();
    disabled
        .register(RuleOp::Eq)
        .register(RuleOp::Lt)
        .register(RuleOp::StepTowardI32);
    let error = compile_version(&source, &disabled).unwrap_err();
    assert_diag(
        error,
        "rules/heat.jsonc",
        "definitions[0].when.all[1].op",
        "能力允许列表",
    );

    let bool_left = source.replacen("\"lab:thermal.current_mc\"", "\"lab:heater.enabled\"", 1);
    let error = compile_heat(&bool_left).unwrap_err();
    assert_diag(
        error,
        "rules/heat.jsonc",
        "definitions[0].when.all[1].left",
        "core:lte 左值要求 i32",
    );

    let bool_right = source.replacen("\"lab:thermal.target_mc\"", "\"lab:heater.enabled\"", 1);
    let error = compile_heat(&bool_right).unwrap_err();
    assert_diag(
        error,
        "rules/heat.jsonc",
        "definitions[0].when.all[1].right",
        "core:lte 右值要求 i32",
    );

    let error = compile_units_rule("core:lte").unwrap_err();
    assert_diag(
        error,
        "rules/units.jsonc",
        "definitions[0].when.all[0].right",
        "单位不匹配",
    );
}

#[test]
fn query_all_is_sorted_by_stable_id_and_collections_are_bounded() {
    let repeated = vec!["\"lab:thermal\""; MAX_WATCHERS + 1].join(", ");
    let oversized_query = HEAT_JSON.replace(
        "\"all\": [\"lab:thermal\", \"lab:heater\"]",
        &format!("\"all\": [{repeated}]"),
    );
    let error = compile_heat(&oversized_query).unwrap_err();
    assert_diag(
        error,
        "rules/heat.jsonc",
        "definitions[0].query.all",
        "超过上限",
    );

    let conditions =
        vec![r#"{"op":"core:eq","left":true,"right":true}"#; MAX_WATCHERS + 1].join(",");
    let oversized_when = format!(
        r#"{{
          "schema": 2,
          "definitions": [{{
            "id": "lab:many",
            "phase": "engine:simulate",
            "priority": 0,
            "query": {{ "all": ["lab:thermal"] }},
            "when": {{ "all": [{conditions}] }},
            "trigger": {{ "kind": "interval", "ticks": 1 }},
            "actions": [{{
              "op": "core:step_toward_i32",
              "write": "lab:thermal.target_mc",
              "target": 1,
              "step": 1
            }}]
          }}],
          "overrides": []
        }}"#
    );
    let error = compile_heat(&oversized_when).unwrap_err();
    assert_diag(
        error,
        "rules/heat.jsonc",
        "definitions[0].when.all",
        "超过上限",
    );
}

#[test]
fn steps_writes_triggers_and_action_keys_are_checked() {
    let unbounded_step = HEAT_JSON.replace("\"lab:heater.step_mc\"", "\"lab:thermal.current_mc\"");
    let error = compile_heat(&unbounded_step).unwrap_err();
    assert_diag(
        error,
        "rules/heat.jsonc",
        "definitions[0].actions[0].step",
        "min >= 1",
    );

    let zero_step = HEAT_JSON.replace(
        "\"step\": { \"field\": \"lab:heater.step_mc\" }",
        "\"step\": 0",
    );
    let error = compile_heat(&zero_step).unwrap_err();
    assert_diag(
        error,
        "rules/heat.jsonc",
        "definitions[0].actions[0].step",
        "正整数",
    );

    let read_only = HEAT_JSON
        .replace(
            "\"query\": { \"all\": [\"lab:thermal\", \"lab:heater\"] }",
            "\"query\": { \"all\": [\"engine:identity\", \"lab:thermal\", \"lab:heater\"] }",
        )
        .replace(
            "\"write\": \"lab:thermal.current_mc\"",
            "\"write\": \"engine:identity.value\"",
        );
    let error = compile_heat(&read_only).unwrap_err();
    assert_diag(
        error,
        "rules/heat.jsonc",
        "definitions[0].actions[0].write",
        "禁止写只读字段",
    );

    let bool_write = HEAT_JSON.replace(
        "\"write\": \"lab:thermal.current_mc\"",
        "\"write\": \"lab:heater.enabled\"",
    );
    let error = compile_heat(&bool_write).unwrap_err();
    assert_diag(
        error,
        "rules/heat.jsonc",
        "definitions[0].actions[0].write",
        "必须是 i32",
    );

    let bad_interval = HEAT_JSON.replace("\"ticks\": 5", "\"ticks\": 0");
    let error = compile_heat(&bad_interval).unwrap_err();
    assert_diag(
        error,
        "rules/heat.jsonc",
        "definitions[0].trigger.ticks",
        "1..=",
    );

    let bad_kind = HEAT_JSON.replace("\"kind\": \"interval\"", "\"kind\": \"event\"");
    let error = compile_heat(&bad_kind).unwrap_err();
    assert_diag(
        error,
        "rules/heat.jsonc",
        "definitions[0].trigger.kind",
        "interval",
    );

    let action_extra = HEAT_JSON.replace(
        "\"write\": \"lab:thermal.current_mc\",",
        "\"write\": \"lab:thermal.current_mc\",\n          \"extra\": 1,",
    );
    let error = compile_heat(&action_extra).unwrap_err();
    assert_diag(
        error,
        "rules/heat.jsonc",
        "definitions[0].actions[0].extra",
        "未知字段",
    );
}

const OTHER_SECRET_COMPONENTS_JSON: &str = r#"{
  "components": [
    {
      "id": "other:secret",
      "type_id": 7200,
      "version": 1,
      "persist": false,
      "fields": {
        "current": { "id": 1, "type": "i32", "default": 5, "min": 1 },
        "owned": { "id": 2, "type": "i32", "default": 5, "min": 1, "audience": "owner" },
        "public": { "id": 3, "type": "i32", "default": 5, "min": 1, "audience": "subscribers" }
      }
    }
  ]
}"#;

fn cross_package_preflight_and_catalog() -> (Api4Preflight, FrozenDefinition) {
    let preflight = preflight_api4(&[
        ManifestInput::trusted_engine("base/engine/mod.json", ENGINE_MANIFEST),
        ManifestInput::new(
            "mods/other/mod.json",
            r#"{"id":"other","version":1,"engine_api":4}"#,
        ),
        ManifestInput::new(
            "mods/lab/mod.json",
            r#"{"id":"lab","version":1,"engine_api":4,"load_after":["other"],"rules":["rules/cross.jsonc"]}"#,
        ),
    ])
    .expect("跨包测试清单应预检成功");
    let catalog = compile(
        &[
            DeclarationFile::new("lab", "data/components.jsonc", COMPONENTS_JSON),
            DeclarationFile::new(
                "other",
                "data/components.jsonc",
                OTHER_SECRET_COMPONENTS_JSON,
            ),
        ],
        &HostAuthorization::with_stable_entity_id(),
    )
    .expect("跨包测试声明应编译成功");
    (preflight, catalog)
}

fn compile_cross_package(source: &str) -> Result<CompiledRules, Diagnostic> {
    let (preflight, catalog) = cross_package_preflight_and_catalog();
    compile_rules(
        &preflight,
        &catalog,
        &[DeclarationFile::new("lab", "rules/cross.jsonc", source)],
        &RuleCapabilities::with_core_ops(),
    )
}

fn cross_package_rule(when_left: &str, write: &str, target: &str, step: &str) -> String {
    format!(
        r#"{{"schema":2,"definitions":[{{"id":"lab:cross","phase":"engine:simulate","priority":0,
        "query":{{"all":["lab:thermal","lab:heater","other:secret"]}},
        "when":{{"all":[{{"op":"core:lt","left":{{"field":"{when_left}"}},"right":100000}}]}},
        "trigger":{{"kind":"interval","ticks":5}},
        "actions":[{{"op":"core:step_toward_i32","write":"{write}","target":{target},"step":{step}}}]}}],
        "overrides":[]}}"#
    )
}

#[test]
fn ordinary_rules_cannot_read_other_package_restricted_fields_but_allow_public_and_same_package() {
    // 同包温控合法玩法（owner/server_only 均可）保持可编译。
    compile_heat(HEAT_JSON).expect("同包温控规则应保持合法");

    for (when_left, expected_path, audience) in [
        (
            "other:secret.current",
            "definitions[0].when.all[0].left.field",
            "server_only",
        ),
        (
            "other:secret.owned",
            "definitions[0].when.all[0].left.field",
            "owner",
        ),
    ] {
        let source = cross_package_rule(when_left, "lab:thermal.current_mc", "1", "1");
        let error = compile_cross_package(&source).unwrap_err();
        assert_diag(error, "rules/cross.jsonc", expected_path, audience);
    }

    let right_private = r#"{"schema":2,"definitions":[{"id":"lab:cross","phase":"engine:simulate","priority":0,
      "query":{"all":["lab:thermal","other:secret"]},
      "when":{"all":[{"op":"core:lt","left":{"field":"lab:thermal.current_mc"},"right":{"field":"other:secret.current"}}]},
      "trigger":{"kind":"interval","ticks":5},
      "actions":[{"op":"core:step_toward_i32","write":"lab:thermal.current_mc","target":1,"step":1}]}],
      "overrides":[]}"#;
    let error = compile_cross_package(right_private).unwrap_err();
    assert_diag(
        error,
        "rules/cross.jsonc",
        "definitions[0].when.all[0].right.field",
        "server_only",
    );

    for (label, write, target, step, expected_path) in [
        (
            "restricted action target",
            "lab:thermal.current_mc",
            r#"{"field":"other:secret.current"}"#,
            "1",
            "definitions[0].actions[0].target.field",
        ),
        (
            "owner action step",
            "lab:thermal.current_mc",
            "1",
            r#"{"field":"other:secret.owned"}"#,
            "definitions[0].actions[0].step.field",
        ),
        (
            "implicit read/write restricted external field",
            "other:secret.current",
            "1",
            "1",
            "definitions[0].actions[0].write",
        ),
    ] {
        let source = cross_package_rule("lab:thermal.current_mc", write, target, step);
        let error = compile_cross_package(&source).unwrap_err();
        assert!(
            error.message.contains("未获专门宿主授权"),
            "{label}: {error}"
        );
        assert_diag(error, "rules/cross.jsonc", expected_path, "其他包受限字段");
    }

    // 外部 subscribers 公开字段仍可作为条件、目标与步长。
    let public_source = cross_package_rule(
        "other:secret.public",
        "lab:thermal.current_mc",
        r#"{"field":"other:secret.public"}"#,
        r#"{"field":"other:secret.public"}"#,
    );
    compile_cross_package(&public_source).expect("外部公开字段应仍可引用");

    // 借同包私有中间字段再转发的第一跳必须被拒绝，不能通过多跳放宽可见性。
    let multi_hop = r#"{"schema":2,"definitions":[
      {"id":"lab:hop_one","phase":"engine:simulate","priority":0,
       "query":{"all":["lab:thermal","other:secret"]},
       "when":{"all":[{"op":"core:lt","left":{"field":"other:secret.current"},"right":100000}]},
       "trigger":{"kind":"interval","ticks":5},
       "actions":[{"op":"core:step_toward_i32","write":"lab:thermal.target_mc","target":0,"step":1}]},
      {"id":"lab:hop_two","phase":"engine:simulate","priority":0,
       "query":{"all":["lab:thermal","lab:heater"]},
       "when":{"all":[{"op":"core:lt","left":{"field":"lab:thermal.target_mc"},"right":100000}]},
       "trigger":{"kind":"interval","ticks":5},
       "actions":[{"op":"core:step_toward_i32","write":"lab:thermal.current_mc","target":{"field":"lab:thermal.target_mc"},"step":{"field":"lab:heater.step_mc"}}]}
    ],"overrides":[]}"#;
    let error = compile_cross_package(multi_hop).unwrap_err();
    assert_diag(
        error,
        "rules/cross.jsonc",
        "definitions[0].when.all[0].left.field",
        "server_only",
    );
}

#[test]
fn unauthorized_host_request_diagnostic_still_wins_over_cross_package_field_restriction() {
    let source = r#"{"schema":2,"definitions":[{"id":"lab:cross","phase":"engine:simulate","priority":0,
      "query":{"all":["lab:thermal","other:secret"]},
      "when":{"all":[{"op":"core:lt","left":{"field":"other:secret.current"},"right":100000}]},
      "trigger":{"kind":"interval","ticks":5},
      "actions":[{"op":"lab:vent"}]}],
      "overrides":[]}"#;
    let (preflight, catalog) = cross_package_preflight_and_catalog();
    let mut capabilities = RuleCapabilities::with_core_ops();
    capabilities
        .register_host_request(HostRequestCapability::new(
            "lab:vent",
            1,
            "lab:other_rule",
            [RulePhase::EngineSimulate],
            HostRequestShape::NoArgs,
        ))
        .expect("宿主请求签名应注册成功");
    let error = compile_rules(
        &preflight,
        &catalog,
        &[DeclarationFile::new("lab", "rules/cross.jsonc", source)],
        &capabilities,
    )
    .unwrap_err();
    assert_diag(
        error,
        "rules/cross.jsonc",
        "definitions[0].actions[0].op",
        "未授权给规则 lab:cross",
    );
}

#[test]
fn trusted_core_rules_keep_host_authorized_private_field_access() {
    let core_manifest = r#"{"id":"core","version":1,"engine_api":4,"load_after":["other"],"rules":["rules/inspect.jsonc"]}"#;
    let preflight = preflight_api4(&[
        ManifestInput::trusted_core("base/core/mod.json", core_manifest),
        ManifestInput::new(
            "mods/other/mod.json",
            r#"{"id":"other","version":1,"engine_api":4}"#,
        ),
    ])
    .expect("可信 core 清单应预检成功");
    let catalog = compile(
        &[DeclarationFile::new(
            "other",
            "data/components.jsonc",
            OTHER_SECRET_COMPONENTS_JSON,
        )],
        &HostAuthorization::with_stable_entity_id(),
    )
    .expect("跨包声明应编译成功");
    let source = r#"{"schema":2,"definitions":[{"id":"core:inspect","phase":"engine:simulate","priority":0,
      "query":{"all":["other:secret"]},
      "when":{"all":[{"op":"core:lt","left":{"field":"other:secret.current"},"right":100000}]},
      "trigger":{"kind":"interval","ticks":5},
      "actions":[{"op":"core:step_toward_i32","write":"other:secret.public","target":{"field":"other:secret.owned"},"step":1}]}],
      "overrides":[]}"#;
    let compiled = compile_rules(
        &preflight,
        &catalog,
        &[DeclarationFile::new("core", "rules/inspect.jsonc", source)],
        &RuleCapabilities::with_core_ops(),
    )
    .expect("可信内嵌 core 规则应保留受限字段访问");
    assert_eq!(compiled.rule("core:inspect").unwrap().id, "core:inspect");
}
