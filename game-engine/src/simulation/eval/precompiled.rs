//! 规则编译：将字段绑定为固定槽位，将纯数值动作和宿主请求分开。
//!
//! 由 Cranelift 或显式注册的宿主后端执行，无法编译时拒绝安装。

use std::collections::BTreeMap;

#[cfg(test)]
use super::ActiveEvaluation;
use super::{field_value_type, EvalError, FieldKey, WriteIntent};
use crate::definition::{
    Access, ActionPlan, ConditionPlan, ConstValue, FieldAddress, FieldId, FieldValue, RulePlan,
    StableTypeId, TriggerPlan, ValueExpr, ValueType,
};
use crate::rules::{advance, Active, Trigger, MAX_TICKS};

mod jit;
pub(in crate::simulation) use jit::{BoundOperator, BoundRule, Kernel};
pub use jit::{RuleBackend, RuleBackendProvider, RuleKernel};

#[derive(Clone, Debug, PartialEq, Eq)]
struct FieldSlot {
    address: FieldAddress,
    key: FieldKey,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operand {
    Const(ConstValue),
    Slot(usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CompiledCondition {
    Eq { left: Operand, right: Operand },
    Lt { left: Operand, right: Operand },
    Lte { left: Operand, right: Operand },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CompiledStepToward {
    write_slot: usize,
    target: Operand,
    step: Operand,
    component_id: StableTypeId,
    field_id: FieldId,
    action_index: usize,
    min: Option<i32>,
    max: Option<i32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CompiledTrigger {
    Interval(u32),
    OnEnter,
}

/// 安装期生成的规则 IR，包含类型化槽位、条件、数值动作和宿主请求。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrecompiledRule {
    requests: Vec<super::HostRequestIntent>,
    slots: Vec<FieldSlot>,
    conditions: Vec<CompiledCondition>,
    actions: Vec<CompiledStepToward>,
    trigger: CompiledTrigger,
}

struct Compiler {
    slots: Vec<FieldSlot>,
    slot_by_key: BTreeMap<FieldKey, usize>,
}

impl Compiler {
    fn new() -> Self {
        Self {
            slots: Vec::new(),
            slot_by_key: BTreeMap::new(),
        }
    }

    fn slot_for(&mut self, address: &FieldAddress) -> Option<usize> {
        let key = FieldKey::from_address(address);
        if let Some(&index) = self.slot_by_key.get(&key) {
            let existing = self.slots.get(index)?;
            if existing.address != *address {
                return None;
            }
            return Some(index);
        }
        let index = self.slots.len();
        self.slot_by_key.insert(key, index);
        self.slots.push(FieldSlot {
            address: address.clone(),
            key,
        });
        Some(index)
    }

    fn operand(&mut self, expression: &ValueExpr) -> Option<Operand> {
        match expression {
            ValueExpr::Field(address) => Some(Operand::Slot(self.slot_for(address)?)),
            ValueExpr::Const(value) => Some(Operand::Const(*value)),
        }
    }

    fn condition(&mut self, condition: &ConditionPlan) -> Option<CompiledCondition> {
        match condition {
            ConditionPlan::Eq { left, right } => {
                let left_type = left.value_type();
                let right_type = right.value_type();
                if left_type != right_type || !matches!(left_type, ValueType::I32 | ValueType::Bool)
                {
                    return None;
                }
                let left = self.operand(left)?;
                let right = self.operand(right)?;
                Some(CompiledCondition::Eq { left, right })
            }
            ConditionPlan::Lt { left, right } => {
                if left.value_type() != ValueType::I32 || right.value_type() != ValueType::I32 {
                    return None;
                }
                let left = self.operand(left)?;
                let right = self.operand(right)?;
                Some(CompiledCondition::Lt { left, right })
            }
            ConditionPlan::Lte { left, right } => {
                if left.value_type() != ValueType::I32 || right.value_type() != ValueType::I32 {
                    return None;
                }
                let left = self.operand(left)?;
                let right = self.operand(right)?;
                Some(CompiledCondition::Lte { left, right })
            }
        }
    }

    fn step_toward(
        &mut self,
        action_index: usize,
        write: &FieldAddress,
        target: &ValueExpr,
        step: &ValueExpr,
    ) -> Option<CompiledStepToward> {
        if write.value_type != ValueType::I32 || write.access != Access::ReadWrite {
            return None;
        }
        if target.value_type() != ValueType::I32 || step.value_type() != ValueType::I32 {
            return None;
        }
        let write_slot = self.slot_for(write)?;
        let target = self.operand(target)?;
        let step = self.operand(step)?;
        Some(CompiledStepToward {
            write_slot,
            target,
            step,
            component_id: write.component_id,
            field_id: write.field_id,
            action_index,
            min: write.min,
            max: write.max,
        })
    }
}

#[derive(Clone, Debug)]
pub struct EvalScratch {
    inputs: Vec<i32>,
    outputs: Vec<i32>,
    missing: Vec<bool>,
}

impl PrecompiledRule {
    pub(in crate::simulation) fn addresses(&self) -> impl Iterator<Item = &FieldAddress> + Clone {
        self.slots.iter().map(|slot| &slot.address)
    }

    /// 安装时把预编译槽位映射到 Bevy 查询的字段序，不在主体循环内查字段 ID。
    pub(in crate::simulation) fn bind_slots(
        &self,
        keys: &[(StableTypeId, FieldId)],
    ) -> Option<Vec<usize>> {
        self.slots
            .iter()
            .map(|slot| {
                keys.binary_search(&(slot.key.component_id, slot.key.field_id))
                    .ok()
            })
            .collect()
    }

    /// 编译为后端共享的规则 IR，静态不一致时拒绝。
    #[must_use]
    pub fn compile(plan: &RulePlan) -> Option<Self> {
        let trigger = match plan.trigger {
            TriggerPlan::Interval { ticks } if ticks > 0 && ticks <= MAX_TICKS => {
                CompiledTrigger::Interval(ticks)
            }
            TriggerPlan::Interval { .. } => return None,
            TriggerPlan::OnEnter => CompiledTrigger::OnEnter,
        };
        let mut compiler = Compiler::new();
        let mut conditions = Vec::with_capacity(plan.when.len());
        for condition in &plan.when {
            conditions.push(compiler.condition(condition)?);
        }
        let mut actions = Vec::with_capacity(plan.actions.len());
        let mut requests = Vec::new();
        for (index, action) in plan.actions.iter().enumerate() {
            if let ActionPlan::HostRequest {
                op,
                version,
                rule_id,
                phase,
                argument,
            } = action
            {
                requests.push(super::HostRequestIntent {
                    action_index: index,
                    op: op.clone(),
                    version: *version,
                    rule_id: rule_id.clone(),
                    phase: *phase,
                    argument: *argument,
                });
                continue;
            }
            let ActionPlan::StepTowardI32 {
                write,
                target,
                step,
            } = action
            else {
                return None;
            };
            actions.push(compiler.step_toward(index, write, target, step)?);
        }
        Some(Self {
            requests,
            slots: compiler.slots,
            conditions,
            actions,
            trigger,
        })
    }

    /// 固定字段槽位数量。
    #[must_use]
    pub fn slot_count(&self) -> usize {
        self.slots.len()
    }

    /// 为一次规则结算创建可跨主体复用的暂存区。
    #[must_use]
    pub fn scratch(&self) -> EvalScratch {
        EvalScratch {
            inputs: Vec::with_capacity(self.slots.len()),
            outputs: Vec::with_capacity(self.actions.len()),
            missing: Vec::with_capacity(self.slots.len()),
        }
    }
}

#[cfg(test)]
mod tests;
