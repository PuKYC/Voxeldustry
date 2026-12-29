//! §14.3 内容工具：按实际能力与 API4 可见范围输出规则 Schema、算子签名与字段补全。

use std::collections::BTreeSet;

use serde::Serialize;
use serde_json::{json, Map, Value};

use super::compiler::is_core_reserved_component;
use super::rules::{
    cross_package_field_allowed, package_has_host_field_trust, HostRequestCapability,
    HostRequestShape, RuleCapabilities, RuleOp, RulePhase,
};
use super::{Access, FrozenDefinition, ValueType};
use crate::modding::Api4Preflight;
use crate::rules::{MAX_ACTIONS, MAX_RULES, MAX_TICKS, MAX_WATCHERS};

/// 当前规则文档的 schema 版本。
pub const RULE_SCHEMA_VERSION: u32 = 2;

/// 内容工具只能提供第一轮结构与可见范围提示；语义检查仍由编译器完成。
pub const SECOND_PASS_LIMITATION: &str = "此输出只依据当前 RuleCapabilities 与 API4 预检可见范围提供 Schema、算子签名和字段补全；字段引用是否位于 query.all、类型/单位/步长约束、跨文件依赖、普通规则不得引用其他包 server_only/owner 字段、宿主请求规则与阶段授权、重复 ID 和数量上限等仍由 compile_simulation 的二次语义检查拒绝。";

/// 单个普通包的规则编写辅助文档。
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AuthoringDocument {
    /// 被辅助的普通包命名空间。
    pub package: String,
    /// 规则文件 schema 版本。
    pub schema_version: u32,
    /// schema 2 规则 JSON Schema（已按实际能力和可见范围收紧）。
    pub rule_schema: Value,
    /// 允许运算符及其参数类型。
    pub operator_signatures: Vec<OperatorSignature>,
    /// 字段引用补全；无权限组件与其他包 `server_only`/`owner` 受限字段不会出现，
    /// 只读/原生/core 保留字段标记为不可写。
    pub field_completions: Vec<FieldCompletion>,
    /// 二次语义检查限制说明。
    pub limitations: Vec<String>,
}

/// 一个允许运算符的签名。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct OperatorSignature {
    /// 稳定操作名。
    pub op: String,
    /// `condition`、`action` 或 `host_request`。
    pub kind: String,
    /// 宿主请求语义版本；内置算子为空。
    pub version: Option<u32>,
    /// 宿主请求唯一授权的规则 ID；内置算子为空。
    pub rule_id: Option<String>,
    /// 允许使用的阶段。
    pub allowed_phases: Vec<String>,
    /// 参数或操作数类型。
    pub parameters: Vec<ParameterSignature>,
    /// 语义提示。
    pub description: String,
}

/// 运算符单个参数或操作数的类型签名。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ParameterSignature {
    /// 参数名（内置动作的操作数或宿主请求参数名）。
    pub name: String,
    /// 稳定类型名，例如 `i32`、`bool`、`i32|bool`、`positive i32`。
    pub value_type: String,
    /// 是否必填。
    pub required: bool,
    /// 是否接受字段引用对象。
    pub field_reference: bool,
    /// 是否接受常量。
    pub constant: bool,
    /// 额外约束提示。
    pub constraint: Option<String>,
}

/// 一个字段引用补全。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FieldCompletion {
    /// `组件.字段` 引用文本。
    pub reference: String,
    /// 所属组件 ID。
    pub component: String,
    /// 字段名。
    pub field: String,
    /// 字段稳定类型。
    pub value_type: String,
    /// 是否可作为写入字段提示。
    pub writable: bool,
    /// 组件读写方式。
    pub access: String,
    /// 是否为原生生只读绑定。
    pub native: bool,
    /// 是否属于 core 保留组件。
    pub core_reserved: bool,
    /// 字段下界。
    pub min: Option<i32>,
    /// 字段上界。
    pub max: Option<i32>,
    /// 字段单位。
    pub unit: Option<String>,
}

/// 按当前预检与能力生成某普通包的规则编写辅助文档。
pub fn authoring_document(
    preflight: &Api4Preflight,
    catalog: &FrozenDefinition,
    package: &str,
    capabilities: &RuleCapabilities,
) -> AuthoringDocument {
    let (components, fields) = visible_scope(preflight, catalog, package);
    AuthoringDocument {
        package: package.to_string(),
        schema_version: RULE_SCHEMA_VERSION,
        rule_schema: build_rule_schema(package, &components, &fields, capabilities),
        operator_signatures: scoped_operator_signatures(capabilities, package),
        field_completions: fields,
        limitations: vec![SECOND_PASS_LIMITATION.to_string()],
    }
}

/// 输出某普通包可见且有权限引用的字段补全；跨包仅保留 `subscribers` 公开字段。
pub fn field_completions(
    preflight: &Api4Preflight,
    catalog: &FrozenDefinition,
    package: &str,
) -> Vec<FieldCompletion> {
    visible_scope(preflight, catalog, package).1
}

/// 按实际 `RuleCapabilities` 全局输出允许运算符及参数类型。
///
/// 此接口不按普通包过滤宿主请求，但只提示与全局已启用阶段有交集的可用阶段；
/// 面向单个包的编写文档会再按 `rule_id` 命名空间过滤。
pub fn operator_signatures(capabilities: &RuleCapabilities) -> Vec<OperatorSignature> {
    let phases = enabled_phase_names(capabilities);
    let mut signatures = Vec::new();
    for op in [RuleOp::Eq, RuleOp::Lt, RuleOp::Lte, RuleOp::StepTowardI32] {
        if !capabilities.allows(op) {
            continue;
        }
        signatures.push(builtin_signature(op, &phases));
    }
    for (signature, usable_phases) in usable_host_requests(capabilities, None) {
        let usable = usable_phases
            .iter()
            .map(|phase| phase.name().to_string())
            .collect::<Vec<_>>();
        signatures.push(host_request_signature(signature, &usable));
    }
    signatures
}

fn scoped_operator_signatures(
    capabilities: &RuleCapabilities,
    package: &str,
) -> Vec<OperatorSignature> {
    let phases = enabled_phase_names(capabilities);
    let mut signatures = Vec::new();
    for op in [RuleOp::Eq, RuleOp::Lt, RuleOp::Lte, RuleOp::StepTowardI32] {
        if !capabilities.allows(op) {
            continue;
        }
        signatures.push(builtin_signature(op, &phases));
    }
    for (signature, usable_phases) in usable_host_requests(capabilities, Some(package)) {
        let usable = usable_phases
            .iter()
            .map(|phase| phase.name().to_string())
            .collect::<Vec<_>>();
        signatures.push(host_request_signature(signature, &usable));
    }
    signatures
}

fn usable_host_requests<'a>(
    capabilities: &'a RuleCapabilities,
    package: Option<&str>,
) -> Vec<(&'a HostRequestCapability, Vec<RulePhase>)> {
    capabilities
        .host_requests()
        .filter_map(|signature| {
            if let Some(package) = package {
                let namespace = signature
                    .rule_id
                    .split_once(':')
                    .map(|(namespace, _)| namespace);
                if namespace != Some(package) {
                    return None;
                }
            }
            let phases: Vec<RulePhase> = signature
                .allowed_phases
                .iter()
                .copied()
                .filter(|phase| capabilities.allows_phase(*phase))
                .collect();
            if phases.is_empty() {
                return None;
            }
            Some((signature, phases))
        })
        .collect()
}

fn visible_scope(
    preflight: &Api4Preflight,
    catalog: &FrozenDefinition,
    package: &str,
) -> (BTreeSet<String>, Vec<FieldCompletion>) {
    let mut components = BTreeSet::new();
    let mut fields = Vec::new();
    let host_trusted = package_has_host_field_trust(preflight, package);
    for component in catalog.components() {
        if preflight
            .check_declaration_reference(package, &component.id)
            .is_err()
        {
            continue;
        }
        components.insert(component.id.clone());
        let native = component.binding.is_some();
        let core_reserved = is_core_reserved_component(&component.id, component.type_id);
        let writable =
            component.access != Access::ReadOnly && component.binding.is_none() && !core_reserved;
        for field in component.fields.values() {
            if !host_trusted && !cross_package_field_allowed(package, &component.id, field.audience)
            {
                continue;
            }
            fields.push(FieldCompletion {
                reference: format!("{}.{}", component.id, field.name),
                component: component.id.clone(),
                field: field.name.clone(),
                value_type: value_type_name(field.value_type).to_string(),
                writable,
                access: access_name(component.access).to_string(),
                native,
                core_reserved,
                min: field.min,
                max: field.max,
                unit: field.unit.clone(),
            });
        }
    }
    fields.sort_by(|left, right| left.reference.cmp(&right.reference));
    (components, fields)
}

fn enabled_phase_names(capabilities: &RuleCapabilities) -> Vec<String> {
    [RulePhase::EngineSimulate, RulePhase::EngineReaction]
        .into_iter()
        .filter(|phase| capabilities.allows_phase(*phase))
        .map(|phase| phase.name().to_string())
        .collect()
}

fn builtin_signature(op: RuleOp, phases: &[String]) -> OperatorSignature {
    let (kind, parameters, description) = match op {
        RuleOp::Eq => (
            "condition",
            vec![
                parameter(
                    "left",
                    "i32|bool",
                    true,
                    true,
                    Some("字段引用或常量；与 right 同类型且单位一致，字段须属于 query.all"),
                ),
                parameter(
                    "right",
                    "i32|bool",
                    true,
                    true,
                    Some("字段引用或常量；与 left 同类型且单位一致，字段须属于 query.all"),
                ),
            ],
            "相等比较，仅支持同类型 i32 / bool",
        ),
        RuleOp::Lt => (
            "condition",
            vec![
                parameter(
                    "left",
                    "i32",
                    true,
                    true,
                    Some("字段引用或 i32 常量；字段须属于 query.all 且单位一致"),
                ),
                parameter(
                    "right",
                    "i32",
                    true,
                    true,
                    Some("字段引用或 i32 常量；字段须属于 query.all 且单位一致"),
                ),
            ],
            "严格小于比较，两侧均为 i32",
        ),
        RuleOp::Lte => (
            "condition",
            vec![
                parameter(
                    "left",
                    "i32",
                    true,
                    true,
                    Some("字段引用或 i32 常量；字段须属于 query.all 且单位一致"),
                ),
                parameter(
                    "right",
                    "i32",
                    true,
                    true,
                    Some("字段引用或 i32 常量；字段须属于 query.all 且单位一致"),
                ),
            ],
            "小于等于比较，两侧均为 i32",
        ),
        RuleOp::StepTowardI32 => (
            "action",
            vec![
                parameter_with_const(
                    "write",
                    "i32",
                    true,
                    true,
                    false,
                    Some("仅可写有权限且非只读、非原生、非 core 保留的 i32 字段；字段须属于 query.all"),
                ),
                parameter(
                    "target",
                    "i32",
                    true,
                    true,
                    Some("字段引用或 i32 常量；字段须属于 query.all 且与 write/step 单位一致"),
                ),
                parameter(
                    "step",
                    "positive i32",
                    true,
                    true,
                    Some("正整数常量或 min >= 1 的字段引用；字段须属于 query.all 且单位一致"),
                ),
            ],
            "向目标值按步长推进 i32 字段",
        ),
    };
    OperatorSignature {
        op: op.name().to_string(),
        kind: kind.to_string(),
        version: None,
        rule_id: None,
        allowed_phases: phases.to_vec(),
        parameters,
        description: description.to_string(),
    }
}

fn host_request_signature(
    signature: &HostRequestCapability,
    allowed_phases: &[String],
) -> OperatorSignature {
    let parameters = match signature.shape {
        HostRequestShape::NoArgs => Vec::new(),
        HostRequestShape::PositiveI32Amount => vec![parameter(
            "amount",
            "positive i32",
            true,
            false,
            Some("常量必须为 > 0 的 i32"),
        )],
    };
    OperatorSignature {
        op: signature.op.clone(),
        kind: "host_request".to_string(),
        version: Some(signature.version),
        rule_id: Some(signature.rule_id.clone()),
        allowed_phases: allowed_phases.to_vec(),
        parameters,
        description: format!(
            "宿主请求，仅授权给规则 {}，可用阶段与参数形状由宿主能力定义",
            signature.rule_id
        ),
    }
}

fn parameter(
    name: &str,
    value_type: &str,
    required: bool,
    field_reference: bool,
    extra: Option<&str>,
) -> ParameterSignature {
    parameter_with_const(name, value_type, required, field_reference, true, extra)
}

fn parameter_with_const(
    name: &str,
    value_type: &str,
    required: bool,
    field_reference: bool,
    constant: bool,
    extra: Option<&str>,
) -> ParameterSignature {
    ParameterSignature {
        name: name.to_string(),
        value_type: value_type.to_string(),
        required,
        field_reference,
        constant,
        constraint: extra.map(str::to_string),
    }
}

fn build_rule_schema(
    package: &str,
    components: &BTreeSet<String>,
    fields: &[FieldCompletion],
    capabilities: &RuleCapabilities,
) -> Value {
    let id_pattern = id_pattern(package);
    let phases = enabled_phase_names(capabilities);
    let component_values: Vec<Value> = components.iter().cloned().map(Value::String).collect();
    let i32_refs = field_refs(fields, |field| field.value_type == "i32");
    let bool_refs = field_refs(fields, |field| field.value_type == "bool");
    let writable_i32_refs = field_refs(fields, |field| field.value_type == "i32" && field.writable);
    let step_refs = field_refs(fields, |field| {
        field.value_type == "i32" && field.min.is_some_and(|min| min >= 1)
    });

    let query = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["all"],
        "properties": {
            "all": {
                "type": "array",
                "minItems": 1,
                "maxItems": MAX_WATCHERS,
                "uniqueItems": true,
                "items": {
                    "type": "string",
                    "enum": component_values
                }
            }
        }
    });
    let condition = build_condition_schema(capabilities);
    let when = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["all"],
        "properties": {
            "all": {
                "type": "array",
                "minItems": 1,
                "maxItems": MAX_WATCHERS,
                "items": {"$ref": "#/$defs/condition"}
            }
        }
    });
    let trigger = json!({
        "oneOf": [
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["kind", "ticks"],
                "properties": {
                    "kind": {"const": "interval"},
                    "ticks": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_TICKS
                    }
                }
            },
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["kind"],
                "properties": {
                    "kind": {"const": "on_enter"}
                }
            }
        ]
    });
    let actions = build_actions_schema(capabilities, package);
    let rule = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["id", "phase", "priority", "query", "when", "trigger", "actions"],
        "properties": {
            "id": {
                "type": "string",
                "pattern": id_pattern
            },
            "phase": {
                "type": "string",
                "enum": phases
            },
            "priority": {
                "type": "integer",
                "minimum": i16::MIN,
                "maximum": i16::MAX
            },
            "query": {"$ref": "#/$defs/query"},
            "when": {"$ref": "#/$defs/when"},
            "trigger": {"$ref": "#/$defs/trigger"},
            "actions": {"$ref": "#/$defs/actions"}
        }
    });

    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": format!("Voxeldustry schema {RULE_SCHEMA_VERSION} 规则文件（包 {package}）"),
        "description": "由当前宿主 RuleCapabilities 与 API4 预检可见范围生成；动态字段引用、跨文件依赖与权限仍由编译器二次语义检查。",
        "type": "object",
        "additionalProperties": false,
        "required": ["schema", "definitions", "overrides"],
        "properties": {
            "schema": {"const": RULE_SCHEMA_VERSION},
            "definitions": {
                "type": "array",
                "maxItems": MAX_RULES,
                "items": {"$ref": "#/$defs/rule"}
            },
            "overrides": {
                "type": "array",
                "maxItems": 0
            }
        },
        "$defs": {
            "rule": rule,
            "query": query,
            "when": when,
            "condition": condition,
            "trigger": trigger,
            "actions": actions,
            "i32FieldRef": field_ref_schema(
                i32_refs,
                "可见且有权限的 i32 字段引用（跨包仅允许 subscribers 公开字段）；字段所属组件必须属于本规则 query.all（二次语义检查）"
            ),
            "boolFieldRef": field_ref_schema(
                bool_refs,
                "可见且有权限的 bool 字段引用（跨包仅允许 subscribers 公开字段）；字段所属组件必须属于本规则 query.all（二次语义检查）"
            ),
            "writableI32FieldRef": field_ref_schema(
                writable_i32_refs,
                "可写提示：排除只读、原生绑定与 core 保留组件（跨包仅允许 subscribers 公开字段）；字段所属组件必须属于本规则 query.all（二次语义检查）"
            ),
            "stepFieldRef": field_ref_schema(
                step_refs,
                "min >= 1 的可见 i32 字段引用（跨包仅允许 subscribers 公开字段）；字段所属组件必须属于本规则 query.all（二次语义检查）"
            ),
            "i32Operand": {
                "oneOf": [
                    {
                        "type": "integer",
                        "minimum": i32::MIN,
                        "maximum": i32::MAX
                    },
                    {"$ref": "#/$defs/i32FieldRef"}
                ]
            },
            "boolOperand": {
                "oneOf": [
                    {"type": "boolean"},
                    {"$ref": "#/$defs/boolFieldRef"}
                ]
            },
            "eqOperand": {
                "oneOf": [
                    {"$ref": "#/$defs/i32Operand"},
                    {"$ref": "#/$defs/boolOperand"}
                ]
            },
            "stepOperand": {
                "oneOf": [
                    {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": i32::MAX
                    },
                    {"$ref": "#/$defs/stepFieldRef"}
                ]
            }
        }
    })
}

fn build_condition_schema(capabilities: &RuleCapabilities) -> Value {
    let mut branches = Vec::new();
    if capabilities.allows(RuleOp::Eq) {
        branches.push(json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["op", "left", "right"],
            "properties": {
                "op": {"const": "core:eq"},
                "left": {"$ref": "#/$defs/eqOperand"},
                "right": {"$ref": "#/$defs/eqOperand"}
            },
            "description": "left 与 right 必须同类型（i32 或 bool）且单位一致；字段引用须属于 query.all（二次语义检查）。"
        }));
    }
    for op in [RuleOp::Lt, RuleOp::Lte] {
        if capabilities.allows(op) {
            branches.push(json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["op", "left", "right"],
                "properties": {
                    "op": {"const": op.name()},
                    "left": {"$ref": "#/$defs/i32Operand"},
                    "right": {"$ref": "#/$defs/i32Operand"}
                },
                "description": "两侧均为 i32 且单位一致；字段引用须属于 query.all（二次语义检查）。"
            }));
        }
    }
    one_of_or_never(branches)
}

fn build_actions_schema(capabilities: &RuleCapabilities, package: &str) -> Value {
    let mut branches = Vec::new();
    if capabilities.allows(RuleOp::StepTowardI32) {
        branches.push(json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["op", "write", "target", "step"],
            "properties": {
                "op": {"const": "core:step_toward_i32"},
                "write": {"$ref": "#/$defs/writableI32FieldRef"},
                "target": {"$ref": "#/$defs/i32Operand"},
                "step": {"$ref": "#/$defs/stepOperand"}
            },
            "description": "write 仅提示有权限且非只读、非原生、非 core 保留的 i32 字段；write/target/step 须属于 query.all 且单位一致（二次语义检查）。"
        }));
    }
    for (signature, usable_phases) in usable_host_requests(capabilities, Some(package)) {
        branches.push(host_request_action_schema(signature, &usable_phases));
    }
    json!({
        "type": "array",
        "minItems": 1,
        "maxItems": MAX_ACTIONS,
        "items": one_of_or_never(branches)
    })
}

fn host_request_action_schema(
    signature: &HostRequestCapability,
    usable_phases: &[RulePhase],
) -> Value {
    let mut properties = Map::new();
    properties.insert("op".to_string(), json!({"const": signature.op}));
    let mut required = vec!["op"];
    match signature.shape {
        HostRequestShape::NoArgs => {}
        HostRequestShape::PositiveI32Amount => {
            properties.insert(
                "amount".to_string(),
                json!({
                    "type": "integer",
                    "minimum": 1,
                    "maximum": i32::MAX
                }),
            );
            required.push("amount");
        }
    }
    let phases = usable_phases
        .iter()
        .map(|phase| phase.name())
        .collect::<Vec<_>>()
        .join(", ");
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": required,
        "properties": Value::Object(properties),
        "description": format!(
            "宿主请求 {} v{}，仅授权规则 {}，当前可用阶段：{}；授权与阶段由二次语义检查验证。",
            signature.op, signature.version, signature.rule_id, phases
        )
    })
}

fn one_of_or_never(mut branches: Vec<Value>) -> Value {
    match branches.len() {
        0 => json!({"not": {}}),
        1 => branches.remove(0),
        _ => json!({"oneOf": branches}),
    }
}

fn field_refs(
    fields: &[FieldCompletion],
    predicate: impl Fn(&FieldCompletion) -> bool,
) -> Vec<Value> {
    fields
        .iter()
        .filter(|field| predicate(field))
        .map(|field| Value::String(field.reference.clone()))
        .collect()
}

fn field_ref_schema(references: Vec<Value>, description: &str) -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["field"],
        "description": description,
        "properties": {
            "field": {
                "type": "string",
                "enum": references
            }
        }
    })
}

fn id_pattern(package: &str) -> String {
    let escaped = package.replace('.', "\\.");
    format!("^{escaped}:[a-z][a-z0-9_]{{0,63}}$")
}

fn value_type_name(value_type: ValueType) -> &'static str {
    match value_type {
        ValueType::I32 => "i32",
        ValueType::Bool => "bool",
        ValueType::StableEntityId => "stable_entity_id",
    }
}

fn access_name(access: Access) -> &'static str {
    match access {
        Access::ReadWrite => "read_write",
        Access::ReadOnly => "read_only",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::rules::HostRequestCapability;
    use crate::definition::rules::HostRequestShape;
    use crate::definition::{
        Audience, ComponentDefinition, DeclarationFile, FieldDefinition, FieldId, FrozenDefinition,
        HostAuthorization, NativeBinding, StableTypeId,
    };
    use crate::modding::{preflight_api4, ManifestInput};
    use std::collections::BTreeMap;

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

    fn incubator_preflight() -> Api4Preflight {
        preflight_api4(&[
            ManifestInput::trusted_engine("engine/mod.json", ENGINE_MANIFEST),
            ManifestInput::new("lab/mod.json", LAB_MANIFEST),
        ])
        .expect("温控夹具清单预检必须成功")
    }

    fn incubator_compiled() -> (Api4Preflight, FrozenDefinition) {
        let preflight = incubator_preflight();
        let compiled = preflight
            .compile_simulation(
                &[
                    DeclarationFile::new("engine", "data/identity.jsonc", ENGINE_IDENTITY),
                    DeclarationFile::new("lab", "data/components.jsonc", LAB_COMPONENTS),
                    DeclarationFile::new("lab", "data/prototypes.jsonc", LAB_PROTOTYPES),
                ],
                &[DeclarationFile::new("lab", "rules/heat.jsonc", LAB_RULES)],
                &[DeclarationFile::new(
                    "lab",
                    "views/thermal.jsonc",
                    LAB_VIEWS,
                )],
                &HostAuthorization::with_stable_entity_id(),
                &RuleCapabilities::with_core_ops(),
            )
            .expect("真实温控 fixture 必须通过唯一装配入口");
        (preflight, compiled.definition().clone())
    }

    fn enum_strings(value: &Value) -> Vec<&str> {
        value
            .as_array()
            .expect("enum 应为数组")
            .iter()
            .map(|item| item.as_str().expect("enum 项应为字符串"))
            .collect()
    }

    fn action_ops(schema: &Value) -> Vec<String> {
        let items = &schema["$defs"]["actions"]["items"];
        let branches = items
            .get("oneOf")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(std::slice::from_ref(items));
        branches
            .iter()
            .filter_map(|branch| {
                branch["properties"]["op"]["const"]
                    .as_str()
                    .map(str::to_string)
            })
            .collect()
    }

    fn field(id: u32, name: &str, value_type: ValueType, min: Option<i32>) -> FieldDefinition {
        field_with_audience(id, name, value_type, min, Audience::ServerOnly)
    }

    fn field_with_audience(
        id: u32,
        name: &str,
        value_type: ValueType,
        min: Option<i32>,
        audience: Audience,
    ) -> FieldDefinition {
        FieldDefinition {
            id: FieldId::new(id),
            name: name.to_string(),
            value_type,
            default: None,
            min,
            max: None,
            unit: None,
            audience,
        }
    }

    fn component(
        id: &str,
        type_id: u32,
        access: Access,
        binding: Option<&str>,
        fields: Vec<FieldDefinition>,
    ) -> ComponentDefinition {
        ComponentDefinition {
            id: id.to_string(),
            type_id: StableTypeId::new(type_id),
            version: 1,
            persist: false,
            access,
            binding: binding.map(|name| NativeBinding {
                name: name.to_string(),
            }),
            fields: fields
                .into_iter()
                .map(|field| (field.name.clone(), field))
                .collect(),
        }
    }

    fn scoped_catalog() -> FrozenDefinition {
        let components = vec![
            component(
                "lab:local",
                7010,
                Access::ReadWrite,
                None,
                vec![field(1, "value", ValueType::I32, None)],
            ),
            component(
                "lab:locked",
                7015,
                Access::ReadOnly,
                None,
                vec![field(1, "locked", ValueType::I32, None)],
            ),
            component(
                "dep:gauge",
                7011,
                Access::ReadWrite,
                None,
                vec![field_with_audience(
                    1,
                    "level",
                    ValueType::I32,
                    None,
                    Audience::Owner,
                )],
            ),
            component(
                "base:meter",
                7012,
                Access::ReadWrite,
                None,
                vec![field_with_audience(
                    1,
                    "reading",
                    ValueType::I32,
                    None,
                    Audience::Subscribers,
                )],
            ),
            component(
                "opt:sensor",
                7013,
                Access::ReadWrite,
                None,
                vec![field(1, "active", ValueType::Bool, None)],
            ),
            component(
                "core:health",
                17,
                Access::ReadWrite,
                None,
                vec![field(1, "hp", ValueType::I32, None)],
            ),
            component(
                "engine:clock",
                5,
                Access::ReadOnly,
                Some("engine:clock"),
                vec![field(1, "ticks", ValueType::I32, None)],
            ),
            component(
                "engine:identity",
                2,
                Access::ReadOnly,
                Some("engine:stable_entity_id"),
                vec![field(1, "value", ValueType::StableEntityId, None)],
            ),
            component(
                "other:secret",
                7014,
                Access::ReadWrite,
                None,
                vec![field(1, "hidden", ValueType::I32, None)],
            ),
        ];
        FrozenDefinition::from_parts(
            components
                .into_iter()
                .map(|component| (component.id.clone(), component))
                .collect(),
            BTreeMap::new(),
        )
    }

    #[test]
    fn schema_and_completions_match_real_incubator_fixture() {
        let (preflight, catalog) = incubator_compiled();
        let capabilities = RuleCapabilities::with_core_ops();
        let document = authoring_document(&preflight, &catalog, "lab", &capabilities);

        assert_eq!(document.package, "lab");
        assert_eq!(document.schema_version, RULE_SCHEMA_VERSION);
        assert_eq!(
            document.limitations,
            vec![SECOND_PASS_LIMITATION.to_string()]
        );
        let schema = &document.rule_schema;
        assert_eq!(schema["properties"]["schema"]["const"], json!(2));
        assert_eq!(
            enum_strings(&schema["$defs"]["rule"]["properties"]["phase"]["enum"]),
            vec!["engine:simulate"]
        );
        let query_components =
            enum_strings(&schema["$defs"]["query"]["properties"]["all"]["items"]["enum"]);
        assert!(query_components.contains(&"lab:thermal"));
        assert!(query_components.contains(&"lab:heater"));
        assert!(query_components.contains(&"engine:identity"));
        assert_eq!(
            schema["$defs"]["actions"]["items"]["properties"]["op"]["const"],
            json!("core:step_toward_i32")
        );
        let write_refs =
            enum_strings(&schema["$defs"]["writableI32FieldRef"]["properties"]["field"]["enum"]);
        assert!(write_refs.contains(&"lab:thermal.current_mc"));
        assert!(write_refs.contains(&"lab:heater.step_mc"));
        assert!(!write_refs.contains(&"engine:identity.value"));

        assert!(
            document
                .field_completions
                .iter()
                .all(|field| field.reference != "engine:identity.value"),
            "跨包 server_only 的只读原生字段不应进入补全"
        );
        let step = document
            .field_completions
            .iter()
            .find(|field| field.reference == "lab:heater.step_mc")
            .expect("温控步长字段应出现在补全中");
        assert!(step.writable);
        assert_eq!(step.min, Some(1));
        assert_eq!(step.unit.as_deref(), Some("milli_celsius"));

        let eq = document
            .operator_signatures
            .iter()
            .find(|operator| operator.op == "core:eq")
            .expect("core:eq 应出现在签名中");
        assert_eq!(eq.kind, "condition");
        assert_eq!(eq.parameters[0].value_type, "i32|bool");
        let step_op = document
            .operator_signatures
            .iter()
            .find(|operator| operator.op == "core:step_toward_i32")
            .expect("step 算子应出现在签名中");
        assert_eq!(step_op.parameters[0].name, "write");
        assert!(step_op.parameters[0].field_reference);
        assert!(!step_op.parameters[0].constant);
        assert_eq!(step_op.parameters[2].value_type, "positive i32");
    }

    #[test]
    fn schema_and_signatures_follow_actual_capabilities() {
        let (preflight, catalog) = incubator_compiled();

        let mut capabilities = RuleCapabilities::new();
        assert!(operator_signatures(&capabilities).is_empty());
        let document = authoring_document(&preflight, &catalog, "lab", &capabilities);
        assert_eq!(
            enum_strings(&document.rule_schema["$defs"]["rule"]["properties"]["phase"]["enum"]),
            vec!["engine:simulate"]
        );
        assert_eq!(
            document.rule_schema["$defs"]["condition"],
            json!({"not": {}})
        );
        assert_eq!(
            document.rule_schema["$defs"]["actions"]["items"],
            json!({"not": {}})
        );

        capabilities.enable_reaction();
        capabilities.register(RuleOp::Lt);
        capabilities
            .register_host_request(HostRequestCapability::new(
                "lab:spark",
                2,
                "lab:spark_rule",
                [RulePhase::EngineSimulate],
                HostRequestShape::PositiveI32Amount,
            ))
            .expect("宿主请求签名应注册成功");
        let document = authoring_document(&preflight, &catalog, "lab", &capabilities);
        assert_eq!(
            enum_strings(&document.rule_schema["$defs"]["rule"]["properties"]["phase"]["enum"]),
            vec!["engine:simulate", "engine:reaction"]
        );
        assert_eq!(
            document.rule_schema["$defs"]["condition"]["properties"]["op"]["const"],
            json!("core:lt")
        );
        let action = &document.rule_schema["$defs"]["actions"]["items"];
        assert_eq!(action["properties"]["op"]["const"], json!("lab:spark"));
        assert_eq!(action["required"], json!(["op", "amount"]));
        assert_eq!(action["properties"]["amount"]["minimum"], json!(1));
        assert_eq!(document.operator_signatures.len(), 2);
        let host = document
            .operator_signatures
            .iter()
            .find(|operator| operator.op == "lab:spark")
            .expect("宿主请求签名应输出");
        assert_eq!(host.kind, "host_request");
        assert_eq!(host.version, Some(2));
        assert_eq!(host.rule_id.as_deref(), Some("lab:spark_rule"));
        assert_eq!(host.parameters[0].value_type, "positive i32");
        assert!(!host.parameters[0].field_reference);
        assert!(document
            .operator_signatures
            .iter()
            .all(|operator| operator.op != "core:eq"));
    }

    #[test]
    fn host_requests_are_scoped_to_package_and_enabled_phases() {
        let (preflight, catalog) = incubator_compiled();
        let mut capabilities = RuleCapabilities::new();
        capabilities
            .register_host_request(HostRequestCapability::new(
                "lab:spark",
                1,
                "lab:spark_rule",
                [RulePhase::EngineSimulate],
                HostRequestShape::NoArgs,
            ))
            .expect("本包宿主请求应注册成功");
        capabilities
            .register_host_request(HostRequestCapability::new(
                "lab:future",
                1,
                "lab:future_rule",
                [RulePhase::EngineReaction],
                HostRequestShape::NoArgs,
            ))
            .expect("禁用阶段宿主请求应注册成功");
        capabilities
            .register_host_request(HostRequestCapability::new(
                "other:remote",
                1,
                "other:remote_rule",
                [RulePhase::EngineSimulate],
                HostRequestShape::NoArgs,
            ))
            .expect("跨包宿主请求应注册成功");
        capabilities
            .register_host_request(HostRequestCapability::new(
                "lab:mixed",
                1,
                "lab:mixed_rule",
                [RulePhase::EngineSimulate, RulePhase::EngineReaction],
                HostRequestShape::PositiveI32Amount,
            ))
            .expect("混合阶段宿主请求应注册成功");

        let global = operator_signatures(&capabilities);
        let global_ops: Vec<&str> = global.iter().map(|operator| operator.op.as_str()).collect();
        assert_eq!(
            global_ops,
            vec!["lab:mixed", "lab:spark", "other:remote"],
            "通用接口保留跨包请求但只提示当前可用阶段"
        );
        let global_mixed = global
            .iter()
            .find(|operator| operator.op == "lab:mixed")
            .expect("全局签名应包含混合阶段请求");
        assert_eq!(global_mixed.allowed_phases, vec!["engine:simulate"]);

        let document = authoring_document(&preflight, &catalog, "lab", &capabilities);
        let scoped_ops: Vec<&str> = document
            .operator_signatures
            .iter()
            .map(|operator| operator.op.as_str())
            .collect();
        assert_eq!(scoped_ops, vec!["lab:mixed", "lab:spark"]);
        let mixed = document
            .operator_signatures
            .iter()
            .find(|operator| operator.op == "lab:mixed")
            .expect("混合阶段宿主请求应在签名中");
        assert_eq!(mixed.allowed_phases, vec!["engine:simulate"]);
        assert_eq!(
            action_ops(&document.rule_schema),
            vec!["lab:mixed", "lab:spark"]
        );

        capabilities.enable_reaction();
        let global_ops: Vec<String> = operator_signatures(&capabilities)
            .into_iter()
            .map(|operator| operator.op)
            .collect();
        assert_eq!(
            global_ops,
            vec!["lab:future", "lab:mixed", "lab:spark", "other:remote"]
        );
        let document = authoring_document(&preflight, &catalog, "lab", &capabilities);
        let scoped_ops: Vec<&str> = document
            .operator_signatures
            .iter()
            .map(|operator| operator.op.as_str())
            .collect();
        assert_eq!(scoped_ops, vec!["lab:future", "lab:mixed", "lab:spark"]);
        let future = document
            .operator_signatures
            .iter()
            .find(|operator| operator.op == "lab:future")
            .expect("启用 reaction 后阶段请求应可用");
        assert_eq!(future.allowed_phases, vec!["engine:reaction"]);
        let mixed = document
            .operator_signatures
            .iter()
            .find(|operator| operator.op == "lab:mixed")
            .expect("混合阶段宿主请求应在签名中");
        assert_eq!(
            mixed.allowed_phases,
            vec!["engine:simulate", "engine:reaction"]
        );
        assert_eq!(
            action_ops(&document.rule_schema),
            vec!["lab:future", "lab:mixed", "lab:spark"]
        );
    }

    #[test]
    fn authorization_scope_excludes_unpermitted_and_rejects_native_core_write_hints() {
        let base_manifests = [
            ManifestInput::trusted_engine(
                "engine/mod.json",
                r#"{"id":"engine","version":1,"engine_api":4}"#,
            ),
            ManifestInput::trusted_core(
                "core/mod.json",
                r#"{"id":"core","version":1,"engine_api":4}"#,
            ),
            ManifestInput::new(
                "base/mod.json",
                r#"{"id":"base","version":1,"engine_api":4}"#,
            ),
            ManifestInput::new(
                "dep/mod.json",
                r#"{"id":"dep","version":1,"engine_api":4,"load_after":["base"]}"#,
            ),
            ManifestInput::new(
                "opt/mod.json",
                r#"{"id":"opt","version":1,"engine_api":4,"load_after_optional":["base"]}"#,
            ),
            ManifestInput::new(
                "lab/mod.json",
                r#"{"id":"lab","version":1,"engine_api":4,"load_after":["dep","core"]}"#,
            ),
        ];
        let preflight = preflight_api4(&base_manifests).expect("授权差异清单应预检成功");
        let catalog = scoped_catalog();
        let capabilities = RuleCapabilities::with_core_ops();
        let document = authoring_document(&preflight, &catalog, "lab", &capabilities);

        let refs: Vec<&str> = document
            .field_completions
            .iter()
            .map(|field| field.reference.as_str())
            .collect();
        assert!(refs.contains(&"lab:local.value"));
        assert!(refs.contains(&"lab:locked.locked"));
        assert!(refs.contains(&"base:meter.reading"));
        assert!(!refs.contains(&"dep:gauge.level"));
        assert!(!refs.contains(&"core:health.hp"));
        assert!(!refs.contains(&"engine:clock.ticks"));
        assert!(!refs.contains(&"engine:identity.value"));
        assert!(!refs.contains(&"opt:sensor.active"));
        assert!(!refs.contains(&"other:secret.hidden"));

        // 跨包受限字段同时过滤动态字段与只读原生字段；同包仍保留只读/核心写提示。
        let core_document = authoring_document(&preflight, &catalog, "core", &capabilities);
        let core_health = core_document
            .field_completions
            .iter()
            .find(|field| field.reference == "core:health.hp")
            .expect("同包 core 字段应保留在补全中");
        assert!(!core_health.writable);
        assert!(core_health.core_reserved);
        let engine_document = authoring_document(&preflight, &catalog, "engine", &capabilities);
        let native_identity = engine_document
            .field_completions
            .iter()
            .find(|field| field.reference == "engine:identity.value")
            .expect("同包原生只读字段应保留在补全中");
        assert!(!native_identity.writable);
        assert!(native_identity.native);
        let dynamic_readonly = document
            .field_completions
            .iter()
            .find(|field| field.reference == "lab:locked.locked")
            .expect("动态只读字段应出现在补全中");
        assert!(!dynamic_readonly.writable);
        assert!(!dynamic_readonly.native);
        assert_eq!(dynamic_readonly.access, "read_only");

        let write_refs = enum_strings(
            &document.rule_schema["$defs"]["writableI32FieldRef"]["properties"]["field"]["enum"],
        );
        assert_eq!(write_refs, vec!["base:meter.reading", "lab:local.value"]);
        assert!(!write_refs.contains(&"dep:gauge.level"));
        assert!(!write_refs.contains(&"engine:clock.ticks"));
        assert!(!write_refs.contains(&"core:health.hp"));
        let query_components = enum_strings(
            &document.rule_schema["$defs"]["query"]["properties"]["all"]["items"]["enum"],
        );
        assert!(!query_components.contains(&"opt:sensor"));
        assert!(!query_components.contains(&"other:secret"));

        // 去掉对 core 的硬依赖后，即使存在可信 core 清单也不能引用 core 组件。
        let without_core_dependency = preflight_api4(&[
            ManifestInput::trusted_engine(
                "engine/mod.json",
                r#"{"id":"engine","version":1,"engine_api":4}"#,
            ),
            ManifestInput::trusted_core(
                "core/mod.json",
                r#"{"id":"core","version":1,"engine_api":4}"#,
            ),
            ManifestInput::new(
                "base/mod.json",
                r#"{"id":"base","version":1,"engine_api":4}"#,
            ),
            ManifestInput::new(
                "dep/mod.json",
                r#"{"id":"dep","version":1,"engine_api":4,"load_after":["base"]}"#,
            ),
            ManifestInput::new(
                "lab/mod.json",
                r#"{"id":"lab","version":1,"engine_api":4,"load_after":["dep"]}"#,
            ),
        ])
        .expect("无 core 硬依赖清单应预检成功");
        let restricted =
            authoring_document(&without_core_dependency, &catalog, "lab", &capabilities);
        assert!(restricted
            .field_completions
            .iter()
            .all(|field| field.reference != "core:health.hp"));

        // 没有可信 engine 清单时，普通包不能引用 engine 命名空间。
        let without_engine = preflight_api4(&[ManifestInput::new(
            "lab/mod.json",
            r#"{"id":"lab","version":1,"engine_api":4}"#,
        )])
        .expect("无可信 engine 清单应预检成功");
        let no_engine = authoring_document(&without_engine, &catalog, "lab", &capabilities);
        assert!(no_engine
            .field_completions
            .iter()
            .all(|field| !field.component.starts_with("engine:")));
    }
}
