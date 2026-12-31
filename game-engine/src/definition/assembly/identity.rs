//! 模拟定义规范身份字节（供 M3 快照对比）。
//!
//! 编码是自描述、带版本、确定性的字节序列：整数字端固定为小端，字符串为
//! `u32 字节长度 + UTF-8`，集合带 `u32` 数量，可选值带 `u8` 存在标记，枚举/算子
//! 使用显式稳定标签，不依赖 Rust `Debug`、内存布局或任何哈希实现。无序组件/字段/
//! 原型/查询按稳定 ID 排序；条件、动作与规则数组保留语义顺序。
//!
//! 明确排除：视图、字段受众（`Audience`）、文件路径、注释、`World` 句柄与物理布局。
//! 首版核心算子（`core:eq`、`core:lt`、`core:lte`、`core:step_toward_i32`）语义版本固定为
//! [`CORE_OP_SEMANTICS_VERSION`]；改变任一算子语义或比较/步进规则都必须递增它。

use crate::definition::rules::HostRequestArgument;
use crate::definition::{
    Access, ActionPlan, CompiledRules, ConditionPlan, ConstValue, FieldAddress, FieldDefinition,
    FieldValue, FrozenDefinition, PrototypeDefinition, QueryComponent, RulePhase, TriggerPlan,
    ValueExpr, ValueType,
};

const MAGIC: &[u8] = b"voxeldustry.simulation.identity";
const SIMULATION_IDENTITY_VERSION: u32 = 1;
const RULE_PLAN_SCHEMA_VERSION: u32 = 2;
const CORE_OP_SEMANTICS_VERSION: u32 = 1;

struct Canonical(Vec<u8>);

impl Canonical {
    fn new() -> Self {
        let mut out = Vec::with_capacity(256);
        out.extend_from_slice(MAGIC);
        let mut canonical = Self(out);
        canonical.u32(SIMULATION_IDENTITY_VERSION);
        canonical.u32(RULE_PLAN_SCHEMA_VERSION);
        canonical.u32(CORE_OP_SEMANTICS_VERSION);
        canonical
    }

    fn u8(&mut self, value: u8) {
        self.0.push(value);
    }

    fn bool(&mut self, value: bool) {
        self.u8(u8::from(value));
    }

    fn u32(&mut self, value: u32) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    fn i32(&mut self, value: i32) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    fn i16(&mut self, value: i16) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    fn len(&mut self, len: usize) {
        let len = u32::try_from(len).expect("规范身份集合长度超过 u32");
        self.u32(len);
    }

    fn str(&mut self, value: &str) {
        self.len(value.len());
        self.0.extend_from_slice(value.as_bytes());
    }

    fn opt_str(&mut self, value: Option<&str>) {
        match value {
            None => self.u8(0),
            Some(value) => {
                self.u8(1);
                self.str(value);
            }
        }
    }

    fn opt_i32(&mut self, value: Option<i32>) {
        match value {
            None => self.u8(0),
            Some(value) => {
                self.u8(1);
                self.i32(value);
            }
        }
    }

    fn opt_field_value(&mut self, value: Option<FieldValue>) {
        match value {
            None => self.u8(0),
            Some(value) => {
                self.u8(1);
                self.field_value(value);
            }
        }
    }

    fn field_value(&mut self, value: FieldValue) {
        match value {
            FieldValue::I32(value) => {
                self.u8(1);
                self.i32(value);
            }
            FieldValue::Bool(value) => {
                self.u8(2);
                self.bool(value);
            }
        }
    }

    fn value_type(&mut self, value_type: ValueType) {
        self.u8(match value_type {
            ValueType::I32 => 1,
            ValueType::Bool => 2,
            ValueType::StableEntityId => 3,
        });
    }

    fn access(&mut self, access: Access) {
        self.u8(match access {
            Access::ReadWrite => 1,
            Access::ReadOnly => 2,
        });
    }

    fn phase(&mut self, phase: RulePhase) {
        self.u8(match phase {
            RulePhase::EngineSimulate => 1,
            RulePhase::EngineReaction => 2,
        });
    }

    fn field(&mut self, field: &FieldDefinition) {
        self.str(&field.name);
        self.u32(field.id.get());
        self.value_type(field.value_type);
        self.opt_field_value(field.default);
        self.opt_i32(field.min);
        self.opt_i32(field.max);
        self.opt_str(field.unit.as_deref());
        // Audience 不参与模拟定义身份。
    }

    fn component(&mut self, component: &crate::definition::ComponentDefinition) {
        self.str(&component.id);
        self.u32(component.type_id.get());
        self.u32(component.version);
        self.bool(component.persist);
        self.access(component.access);
        match &component.binding {
            None => self.u8(0),
            Some(binding) => {
                self.u8(1);
                self.str(&binding.name);
            }
        }
        let mut fields: Vec<_> = component.fields.values().collect();
        fields.sort_by(|a, b| (a.id.get(), a.name.as_str()).cmp(&(b.id.get(), b.name.as_str())));
        self.len(fields.len());
        for field in fields {
            self.field(field);
        }
    }

    fn prototype(&mut self, prototype: &PrototypeDefinition, definition: &FrozenDefinition) {
        self.str(&prototype.id);
        self.u8(match prototype.residence {
            crate::definition::Residence::Global => 1,
        });
        let mut selected: Vec<_> = prototype.components.iter().collect();
        selected.sort_by(|(name_a, _), (name_b, _)| {
            let type_a = definition
                .component(name_a)
                .map_or(u32::MAX, |component| component.type_id.get());
            let type_b = definition
                .component(name_b)
                .map_or(u32::MAX, |component| component.type_id.get());
            (type_a, name_a.as_str()).cmp(&(type_b, name_b.as_str()))
        });
        self.len(selected.len());
        for (component_name, selection) in selected {
            let component = definition.component(component_name);
            self.str(component_name);
            self.u32(component.map_or(0, |component| component.type_id.get()));
            let mut values: Vec<_> = selection.values.iter().collect();
            values.sort_by(|(name_a, _), (name_b, _)| {
                let field_a = component
                    .and_then(|component| component.field(name_a))
                    .map_or(u32::MAX, |field| field.id.get());
                let field_b = component
                    .and_then(|component| component.field(name_b))
                    .map_or(u32::MAX, |field| field.id.get());
                (field_a, name_a.as_str()).cmp(&(field_b, name_b.as_str()))
            });
            self.len(values.len());
            for (field_name, value) in values {
                let field_id = component
                    .and_then(|component| component.field(field_name))
                    .map_or(0, |field| field.id.get());
                self.u32(field_id);
                self.str(field_name);
                self.field_value(*value);
            }
        }
    }

    fn query(&mut self, query: &crate::definition::QueryPlan) {
        let mut components: Vec<&QueryComponent> = query.all.iter().collect();
        components.sort_by(|a, b| {
            (a.type_id.get(), a.id.as_str()).cmp(&(b.type_id.get(), b.id.as_str()))
        });
        self.len(components.len());
        for component in components {
            self.u32(component.type_id.get());
            self.str(&component.id);
        }
    }

    fn field_address(&mut self, address: &FieldAddress) {
        self.str(&address.component);
        self.u32(address.component_id.get());
        self.str(&address.field);
        self.u32(address.field_id.get());
        self.value_type(address.value_type);
        self.opt_str(address.unit.as_deref());
        self.access(address.access);
        self.opt_i32(address.min);
        self.opt_i32(address.max);
    }

    fn const_value(&mut self, value: ConstValue) {
        match value {
            ConstValue::I32(value) => {
                self.u8(1);
                self.i32(value);
            }
            ConstValue::Bool(value) => {
                self.u8(2);
                self.bool(value);
            }
        }
    }

    fn value_expr(&mut self, value: &ValueExpr) {
        match value {
            ValueExpr::Field(address) => {
                self.u8(1);
                self.field_address(address);
            }
            ValueExpr::Const(value) => {
                self.u8(2);
                self.const_value(*value);
            }
        }
    }

    fn condition(&mut self, condition: &ConditionPlan) {
        match condition {
            ConditionPlan::Eq { left, right } => {
                self.u8(1);
                self.value_expr(left);
                self.value_expr(right);
            }
            ConditionPlan::Lt { left, right } => {
                self.u8(2);
                self.value_expr(left);
                self.value_expr(right);
            }
            ConditionPlan::Lte { left, right } => {
                self.u8(3);
                self.value_expr(left);
                self.value_expr(right);
            }
        }
    }

    fn trigger(&mut self, trigger: &TriggerPlan) {
        match trigger {
            TriggerPlan::Interval { ticks } => {
                self.u8(1);
                self.u32(*ticks);
            }
            TriggerPlan::OnEnter => {
                self.u8(2);
            }
        }
    }

    fn action(&mut self, action: &ActionPlan) {
        match action {
            ActionPlan::StepTowardI32 {
                write,
                target,
                step,
            } => {
                self.u8(1);
                self.field_address(write);
                self.value_expr(target);
                self.value_expr(step);
            }
            ActionPlan::HostRequest {
                op,
                version,
                rule_id,
                phase,
                argument,
            } => {
                self.u8(2);
                self.str(op);
                self.u32(*version);
                self.str(rule_id);
                self.phase(*phase);
                match argument {
                    HostRequestArgument::None => self.u8(1),
                    HostRequestArgument::PositiveI32(value) => {
                        self.u8(2);
                        self.i32(*value);
                    }
                }
            }
        }
    }

    fn rules(&mut self, rules: &CompiledRules) {
        let mut list: Vec<_> = rules.rules().collect();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        self.len(list.len());
        for rule in list {
            self.str(&rule.id);
            self.phase(rule.phase);
            self.i16(rule.priority);
            self.query(&rule.query);
            self.len(rule.when.len());
            for condition in &rule.when {
                self.condition(condition);
            }
            self.trigger(&rule.trigger);
            self.len(rule.actions.len());
            for action in &rule.actions {
                self.action(action);
            }
        }
    }
}

pub(super) fn encode(definition: &FrozenDefinition, rules: &CompiledRules) -> Vec<u8> {
    let mut out = Canonical::new();

    let mut components: Vec<_> = definition.components().collect();
    components
        .sort_by(|a, b| (a.type_id.get(), a.id.as_str()).cmp(&(b.type_id.get(), b.id.as_str())));
    out.len(components.len());
    for component in components {
        out.component(component);
    }

    let mut prototypes: Vec<_> = definition.prototypes().collect();
    prototypes.sort_by(|a, b| a.id.cmp(&b.id));
    out.len(prototypes.len());
    for prototype in prototypes {
        out.prototype(prototype, definition);
    }

    out.rules(rules);
    out.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::{
        CompiledSimulation, DeclarationFile, HostAuthorization, RuleCapabilities,
    };
    use crate::modding::{preflight_api4, ManifestInput};

    const ENGINE_MANIFEST: &str = include_str!("../../../tests/fixtures/incubator/engine/mod.json");
    const ENGINE_IDENTITY: &str =
        include_str!("../../../tests/fixtures/incubator/engine/data/identity.jsonc");
    const LAB_MANIFEST: &str = include_str!("../../../tests/fixtures/incubator/lab/mod.json");
    const LAB_COMPONENTS: &str =
        include_str!("../../../tests/fixtures/incubator/lab/data/components.jsonc");
    const LAB_PROTOTYPES: &str =
        include_str!("../../../tests/fixtures/incubator/lab/data/prototypes.jsonc");
    const LAB_RULES: &str = include_str!("../../../tests/fixtures/incubator/lab/rules/heat.jsonc");
    const LAB_VIEWS: &str =
        include_str!("../../../tests/fixtures/incubator/lab/views/thermal.jsonc");

    fn compile(rules: &str, views: &str, reverse_declarations: bool) -> CompiledSimulation {
        compile_with_paths(rules, views, reverse_declarations, "rules/heat.jsonc")
    }

    fn compile_with_paths(
        rules: &str,
        views: &str,
        reverse_declarations: bool,
        rules_path: &str,
    ) -> CompiledSimulation {
        let lab_manifest = LAB_MANIFEST.replace("rules/heat.jsonc", rules_path);
        let preflight = preflight_api4(&[
            ManifestInput::trusted_engine("engine/mod.json", ENGINE_MANIFEST),
            ManifestInput::new("lab/mod.json", lab_manifest),
        ])
        .expect("清单预检成功");
        let mut declarations = vec![
            DeclarationFile::new("engine", "data/identity.jsonc", ENGINE_IDENTITY),
            DeclarationFile::new("lab", "data/components.jsonc", LAB_COMPONENTS),
            DeclarationFile::new("lab", "data/prototypes.jsonc", LAB_PROTOTYPES),
        ];
        if reverse_declarations {
            declarations.reverse();
        }
        preflight
            .compile_simulation(
                &declarations,
                &[DeclarationFile::new("lab", rules_path, rules)],
                &[DeclarationFile::new("lab", "views/thermal.jsonc", views)],
                &HostAuthorization::with_stable_entity_id(),
                &RuleCapabilities::with_core_ops(),
            )
            .expect("温控夹具编译成功")
    }

    #[test]
    fn shared_incubator_identity_is_deterministic_and_versioned() {
        let base = compile(LAB_RULES, LAB_VIEWS, false).simulation_identity_bytes();
        assert!(base.starts_with(MAGIC));
        assert_eq!(
            &base[MAGIC.len()..MAGIC.len() + 4],
            &SIMULATION_IDENTITY_VERSION.to_le_bytes()
        );
        let reordered = compile(LAB_RULES, LAB_VIEWS, true).simulation_identity_bytes();
        let formatted = compile(
            &format!("// 注释与空白不参与身份\n{LAB_RULES}\n"),
            LAB_VIEWS,
            false,
        )
        .simulation_identity_bytes();
        let changed_views = compile(LAB_RULES, &LAB_VIEWS.replace("0.001", "0.002"), false)
            .simulation_identity_bytes();
        let renamed_path = compile_with_paths(LAB_RULES, LAB_VIEWS, false, "rules/renamed.jsonc")
            .simulation_identity_bytes();
        assert_eq!(base, reordered, "声明文件顺序不影响规范身份");
        assert_eq!(base, formatted, "注释与空白格式不影响规范身份");
        assert_eq!(base, renamed_path, "规则相对路径不影响规范身份");
        assert_eq!(base, changed_views, "视图变化不影响规范身份");
        assert_eq!(
            base,
            compile(LAB_RULES, LAB_VIEWS, false).simulation_identity_bytes()
        );
    }

    #[test]
    fn cycle_ticks_and_action_parameters_change_identity() {
        let base = compile(LAB_RULES, LAB_VIEWS, false).simulation_identity_bytes();
        let changed_ticks = LAB_RULES.replace("\"ticks\": 5", "\"ticks\": 6");
        let changed_step = LAB_RULES.replace(
            "\"step\": { \"field\": \"lab:heater.step_mc\" }",
            "\"step\": 100",
        );
        let changed_op = LAB_RULES.replace("\"op\": \"core:lt\"", "\"op\": \"core:lte\"");
        let changed_trigger = LAB_RULES.replace(
            "\"kind\": \"interval\", \"ticks\": 5",
            "\"kind\": \"on_enter\"",
        );
        assert_ne!(
            base,
            compile(&changed_ticks, LAB_VIEWS, false).simulation_identity_bytes(),
            "周期变化必须改变规范身份"
        );
        assert_ne!(
            base,
            compile(&changed_step, LAB_VIEWS, false).simulation_identity_bytes(),
            "算子参数变化必须改变规范身份"
        );
        assert_ne!(
            base,
            compile(&changed_op, LAB_VIEWS, false).simulation_identity_bytes(),
            "条件算子变化必须改变规范身份"
        );
        assert_ne!(
            base,
            compile(&changed_trigger, LAB_VIEWS, false).simulation_identity_bytes(),
            "触发类型变化必须改变规范身份"
        );
    }

    #[test]
    fn phase_and_action_encoding_tags_are_stable() {
        use crate::definition::rules::HostRequestArgument;
        let phase_tag = |phase: RulePhase| {
            let mut canonical = Canonical(Vec::new());
            canonical.phase(phase);
            canonical.0[0]
        };
        assert_eq!(phase_tag(RulePhase::EngineSimulate), 1);
        assert_eq!(phase_tag(RulePhase::EngineReaction), 2);
        let action_bytes = |version: u32, phase: RulePhase, argument: HostRequestArgument| {
            let mut canonical = Canonical(Vec::new());
            canonical.action(&ActionPlan::HostRequest {
                op: "lab:vent".into(),
                version,
                rule_id: "lab:heat".into(),
                phase,
                argument,
            });
            canonical.0
        };
        let base = action_bytes(1, RulePhase::EngineSimulate, HostRequestArgument::None);
        assert_eq!(base[0], 2);
        assert_ne!(
            base,
            action_bytes(2, RulePhase::EngineSimulate, HostRequestArgument::None)
        );
        assert_ne!(
            base,
            action_bytes(1, RulePhase::EngineReaction, HostRequestArgument::None)
        );
        assert_ne!(
            base,
            action_bytes(
                1,
                RulePhase::EngineSimulate,
                HostRequestArgument::PositiveI32(1)
            )
        );
    }

    #[test]
    fn trigger_encoding_tags_are_stable() {
        let tag = |trigger: TriggerPlan| {
            let mut canonical = Canonical(Vec::new());
            canonical.trigger(&trigger);
            canonical.0[0]
        };
        assert_eq!(tag(TriggerPlan::Interval { ticks: 5 }), 1);
        assert_eq!(tag(TriggerPlan::OnEnter), 2);
    }

    #[test]
    fn condition_encoding_tags_are_stable() {
        let value = ValueExpr::Const(ConstValue::Bool(true));
        let tag = |condition: ConditionPlan| {
            let mut canonical = Canonical(Vec::new());
            canonical.condition(&condition);
            canonical.0[0]
        };
        assert_eq!(
            tag(ConditionPlan::Eq {
                left: value.clone(),
                right: value.clone()
            }),
            1
        );
        assert_eq!(
            tag(ConditionPlan::Lt {
                left: value.clone(),
                right: value.clone()
            }),
            2
        );
        assert_eq!(
            tag(ConditionPlan::Lte {
                left: value.clone(),
                right: value
            }),
            3
        );
    }
}
