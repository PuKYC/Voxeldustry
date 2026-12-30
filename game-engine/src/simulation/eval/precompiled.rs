//! 规则编译：将字段绑定为固定槽位，将纯数值动作和宿主请求分开。
//!
//! 默认使用 Cranelift 或宿主显式提供的后端，无法编译时拒绝安装。策略在 World 安装时读取一次，
//! 安装后修改策略资源不会改变已冻结的执行路径。后端处理 `eq`/`lt`/`lte`
//! 与 `step_toward_i32`；引擎保留计时、宿主请求和统一提交。
//! 旧模板与通用求值器只在单元测试或显式 `validation` 特性中编译。

use std::collections::BTreeMap;

use bevy::prelude::{App, Resource};

use super::super::runtime::{install, Budget, InstallError};
use super::{field_value_type, EvalError, FieldKey, WriteIntent};
#[cfg(any(test, feature = "validation"))]
use super::{
    reference::{in_range, step_toward},
    ActiveEvaluation,
};
use crate::definition::{
    Access, ActionPlan, CompiledSimulation, ConditionPlan, ConstValue, FieldAddress, FieldId,
    FieldValue, RulePlan, StableTypeId, TriggerPlan, ValueExpr, ValueType,
};
use crate::dynamic::DynamicWorld;
use crate::rules::{advance, Active, Trigger, MAX_TICKS};

mod jit;
pub(in crate::simulation) use jit::{BoundOperator, BoundRule, Kernel};
pub use jit::{RuleBackend, RuleBackendProvider, RuleKernel};

/// 安装时选择求值策略。对照路径仅供回归测试及基准使用。
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EvalPolicy {
    backend: Backend,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Backend {
    #[default]
    Auto,
    Template,
    Reference,
}

impl EvalPolicy {
    /// 使用显式注册的宿主后端，否则使用 Cranelift。
    pub const AUTO: Self = Self {
        backend: Backend::Auto,
    };
    /// 强制使用参考求值器。
    pub const REFERENCE: Self = Self {
        backend: Backend::Reference,
    };
    /// 显式启用预编译固定槽位与 `step_toward_i32` 模板候选。
    pub const PRECOMPILED_STEP_TOWARD: Self = Self {
        backend: Backend::Template,
    };

    /// 候选是否启用。
    #[must_use]
    pub const fn enabled(self) -> bool {
        !matches!(self.backend, Backend::Reference)
    }

    pub(in crate::simulation) const fn automatic(self) -> bool {
        matches!(self.backend, Backend::Auto)
    }

    /// 按安装期策略编译规则；策略关闭或形态不支持时返回 `None`。
    #[must_use]
    pub fn compile(self, plan: &RulePlan) -> Option<PrecompiledRule> {
        if !self.enabled() {
            return None;
        }
        PrecompiledRule::compile_inner(plan, self.automatic())
    }
}

/// 显式以给定策略安装运行时；策略仅在安装期生效，成功后不作为运行期资源保留。
pub fn install_with_eval_policy(
    app: &mut App,
    simulation: CompiledSimulation,
    budget: Budget,
    policy: EvalPolicy,
) -> Result<DynamicWorld, InstallError> {
    let previous = app.world_mut().remove_resource::<EvalPolicy>();
    app.world_mut().insert_resource(policy);
    let result = install(app, simulation, budget);
    let _ = app.world_mut().remove_resource::<EvalPolicy>();
    if result.is_err() {
        if let Some(previous) = previous {
            app.world_mut().insert_resource(previous);
        }
    }
    result
}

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

/// 单条规则的预编译候选：固定字段槽位 + 通用 `step_toward_i32` 模板。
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

/// 可复用的单规则求值暂存区，保存固定槽位在当前主体上的惰性读取缓存。
#[derive(Clone, Debug)]
pub struct EvalScratch {
    #[cfg(any(test, feature = "validation"))]
    epoch: u64,
    #[cfg(any(test, feature = "validation"))]
    states: Vec<SlotState>,
    inputs: Vec<i32>,
    outputs: Vec<i32>,
}

#[cfg(any(test, feature = "validation"))]
#[derive(Clone, Copy, Debug)]
struct SlotState {
    epoch: u64,
    value: Option<FieldValue>,
}

impl EvalScratch {
    fn new(slot_count: usize) -> Self {
        Self {
            #[cfg(any(test, feature = "validation"))]
            epoch: 0,
            inputs: Vec::with_capacity(slot_count),
            outputs: Vec::new(),
            #[cfg(any(test, feature = "validation"))]
            states: vec![
                SlotState {
                    epoch: 0,
                    value: None,
                };
                slot_count
            ],
        }
    }

    #[cfg(any(test, feature = "validation"))]
    fn begin_subject(&mut self, slot_count: usize) {
        if self.states.len() < slot_count {
            self.states.resize(
                slot_count,
                SlotState {
                    epoch: 0,
                    value: None,
                },
            );
        }
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            for state in &mut self.states {
                state.epoch = 0;
            }
            self.epoch = 1;
        }
    }

    #[cfg(any(test, feature = "validation"))]
    fn load(
        &mut self,
        index: usize,
        rule: &PrecompiledRule,
        read: &impl Fn(&FieldAddress) -> Option<FieldValue>,
    ) -> Option<FieldValue> {
        let slot = rule.slots.get(index)?;
        let state = self.states.get_mut(index)?;
        if state.epoch != self.epoch {
            state.epoch = self.epoch;
            state.value = read(&slot.address);
        }
        state.value
    }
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

    pub(in crate::simulation) fn evaluate_slots(
        &self,
        kernel: Option<&Kernel>,
        tick: u64,
        active: Option<Active>,
        fields: impl Iterator<Item = Option<FieldValue>>,
        scratch: &mut EvalScratch,
        result: &mut super::ActionResult,
    ) -> Result<Option<Active>, EvalError> {
        if let Some(kernel) = kernel {
            return kernel.evaluate(self, tick, active, fields, scratch, result);
        }
        #[cfg(not(any(test, feature = "validation")))]
        {
            Err(EvalError::InvalidTriggerState)
        }
        #[cfg(any(test, feature = "validation"))]
        {
            scratch.begin_subject(self.slots.len());
            for (slot, value) in scratch.states.iter_mut().zip(fields) {
                slot.epoch = scratch.epoch;
                slot.value = value;
            }
            self.evaluate_prepared(tick, active, |_| None, scratch, &mut result.writes)
        }
    }

    /// 预编译一条规则；不支持的形态或静态不一致计划返回 `None` 以回退参考路径。
    #[must_use]
    pub fn compile(plan: &RulePlan) -> Option<Self> {
        Self::compile_inner(plan, false)
    }

    fn compile_inner(plan: &RulePlan, host_requests: bool) -> Option<Self> {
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
                if !host_requests {
                    return None;
                }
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
        EvalScratch::new(self.slots.len())
    }
}

#[cfg(any(test, feature = "validation"))]
impl PrecompiledRule {
    /// 对单个主体求值，语义与 [`super::evaluate_active`] 等价。
    pub fn evaluate_active(
        &self,
        tick: u64,
        active: Option<Active>,
        read: impl Fn(&FieldAddress) -> Option<FieldValue>,
    ) -> Result<ActiveEvaluation, EvalError> {
        let mut scratch = self.scratch();
        self.evaluate_active_cached(tick, active, read, &mut scratch)
    }

    /// 使用调用方复用的暂存区对单个主体求值。
    pub fn evaluate_active_cached(
        &self,
        tick: u64,
        active: Option<Active>,
        read: impl Fn(&FieldAddress) -> Option<FieldValue>,
        scratch: &mut EvalScratch,
    ) -> Result<ActiveEvaluation, EvalError> {
        let mut writes = Vec::new();
        let next = self.evaluate_into(tick, active, read, scratch, &mut writes)?;
        Ok(ActiveEvaluation {
            next,
            writes,
            requests: Vec::new(),
        })
    }

    pub(in crate::simulation) fn evaluate_into(
        &self,
        tick: u64,
        active: Option<Active>,
        read: impl Fn(&FieldAddress) -> Option<FieldValue>,
        scratch: &mut EvalScratch,
        writes: &mut Vec<WriteIntent>,
    ) -> Result<Option<Active>, EvalError> {
        scratch.begin_subject(self.slots.len());
        self.evaluate_prepared(tick, active, read, scratch, writes)
    }

    fn evaluate_prepared(
        &self,
        tick: u64,
        active: Option<Active>,
        read: impl Fn(&FieldAddress) -> Option<FieldValue>,
        scratch: &mut EvalScratch,
        writes: &mut Vec<WriteIntent>,
    ) -> Result<Option<Active>, EvalError> {
        let (next, fire) = match self.trigger {
            CompiledTrigger::Interval(ticks) => {
                self.evaluate_interval(tick, active, ticks, &read, scratch)
            }
            CompiledTrigger::OnEnter => self.evaluate_on_enter(tick, active, &read, scratch),
        }?;
        if fire {
            writes.reserve(self.actions.len());
            for action in &self.actions {
                writes.push(self.evaluate_step_toward(action, &read, scratch)?);
            }
        }
        Ok(next)
    }

    fn evaluate_interval(
        &self,
        tick: u64,
        active: Option<Active>,
        ticks: u32,
        read: &impl Fn(&FieldAddress) -> Option<FieldValue>,
        scratch: &mut EvalScratch,
    ) -> Result<(Option<Active>, bool), EvalError> {
        if ticks == 0 || ticks > MAX_TICKS {
            return Err(EvalError::InvalidInterval { ticks });
        }
        if let Some(Active::Due(due)) = active {
            if due < tick {
                return Err(EvalError::ExpiredDue { due, now: tick });
            }
        }
        if matches!(active, Some(Active::Entered)) {
            return Err(EvalError::InvalidTriggerState);
        }
        let matched = self.conditions_match(read, scratch)?;
        advance(active, matched, Trigger::Interval { ticks }, tick)
            .map_err(|_| EvalError::TimerOverflow { now: tick, ticks })
    }

    fn evaluate_on_enter(
        &self,
        tick: u64,
        active: Option<Active>,
        read: &impl Fn(&FieldAddress) -> Option<FieldValue>,
        scratch: &mut EvalScratch,
    ) -> Result<(Option<Active>, bool), EvalError> {
        if matches!(active, Some(Active::Due(_))) {
            return Err(EvalError::InvalidTriggerState);
        }
        let matched = self.conditions_match(read, scratch)?;
        advance(active, matched, Trigger::OnEnter, tick).map_err(|_| EvalError::InvalidTriggerState)
    }

    fn conditions_match(
        &self,
        read: &impl Fn(&FieldAddress) -> Option<FieldValue>,
        scratch: &mut EvalScratch,
    ) -> Result<bool, EvalError> {
        for condition in &self.conditions {
            if !self.condition_matches(condition, read, scratch)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn condition_matches(
        &self,
        condition: &CompiledCondition,
        read: &impl Fn(&FieldAddress) -> Option<FieldValue>,
        scratch: &mut EvalScratch,
    ) -> Result<bool, EvalError> {
        match condition {
            CompiledCondition::Eq { left, right } => {
                self.eq_condition(*left, *right, read, scratch)
            }
            CompiledCondition::Lt { left, right } => {
                self.order_condition(*left, *right, Order::Lt, read, scratch)
            }
            CompiledCondition::Lte { left, right } => {
                self.order_condition(*left, *right, Order::Lte, read, scratch)
            }
        }
    }

    fn eq_condition(
        &self,
        left: Operand,
        right: Operand,
        read: &impl Fn(&FieldAddress) -> Option<FieldValue>,
        scratch: &mut EvalScratch,
    ) -> Result<bool, EvalError> {
        let Some(left_value) = self.read_expression(left, read, scratch)? else {
            return Ok(false);
        };
        let Some(right_value) = self.read_expression(right, read, scratch)? else {
            return Ok(false);
        };
        Ok(left_value == right_value)
    }

    fn order_condition(
        &self,
        left: Operand,
        right: Operand,
        order: Order,
        read: &impl Fn(&FieldAddress) -> Option<FieldValue>,
        scratch: &mut EvalScratch,
    ) -> Result<bool, EvalError> {
        let Some(left_value) = self.read_condition_i32(left, read, scratch)? else {
            return Ok(false);
        };
        let Some(right_value) = self.read_condition_i32(right, read, scratch)? else {
            return Ok(false);
        };
        Ok(match order {
            Order::Lt => left_value < right_value,
            Order::Lte => left_value <= right_value,
        })
    }

    fn read_expression(
        &self,
        operand: Operand,
        read: &impl Fn(&FieldAddress) -> Option<FieldValue>,
        scratch: &mut EvalScratch,
    ) -> Result<Option<FieldValue>, EvalError> {
        match operand {
            Operand::Const(ConstValue::I32(value)) => Ok(Some(FieldValue::I32(value))),
            Operand::Const(ConstValue::Bool(value)) => Ok(Some(FieldValue::Bool(value))),
            Operand::Slot(index) => {
                let slot = self
                    .slots
                    .get(index)
                    .ok_or(EvalError::InvalidTriggerState)?;
                let Some(value) = scratch.load(index, self, read) else {
                    return Ok(None);
                };
                let actual = field_value_type(value);
                if actual != slot.address.value_type {
                    return Err(EvalError::TypeMismatch {
                        field: Some(slot.key),
                        expected: slot.address.value_type,
                        actual,
                    });
                }
                Ok(Some(value))
            }
        }
    }

    fn read_condition_i32(
        &self,
        operand: Operand,
        read: &impl Fn(&FieldAddress) -> Option<FieldValue>,
        scratch: &mut EvalScratch,
    ) -> Result<Option<i32>, EvalError> {
        if let Some((index, _)) = self.operand_slot(operand) {
            let slot = self
                .slots
                .get(index)
                .ok_or(EvalError::InvalidTriggerState)?;
            if slot.address.value_type != ValueType::I32 {
                return Err(EvalError::TypeMismatch {
                    field: Some(slot.key),
                    expected: ValueType::I32,
                    actual: slot.address.value_type,
                });
            }
        }
        match self.read_expression(operand, read, scratch)? {
            Some(FieldValue::I32(value)) => Ok(Some(value)),
            Some(other) => Err(EvalError::TypeMismatch {
                field: self.operand_key(operand),
                expected: ValueType::I32,
                actual: field_value_type(other),
            }),
            None => Ok(None),
        }
    }

    fn evaluate_step_toward(
        &self,
        action: &CompiledStepToward,
        read: &impl Fn(&FieldAddress) -> Option<FieldValue>,
        scratch: &mut EvalScratch,
    ) -> Result<WriteIntent, EvalError> {
        let slot = self
            .slots
            .get(action.write_slot)
            .ok_or(EvalError::InvalidTriggerState)?;
        let key = slot.key;
        let Some(current_value) = scratch.load(action.write_slot, self, read) else {
            return Err(EvalError::MissingField { field: key });
        };
        let current = match current_value {
            FieldValue::I32(value) => value,
            other => {
                return Err(EvalError::TypeMismatch {
                    field: Some(key),
                    expected: ValueType::I32,
                    actual: field_value_type(other),
                });
            }
        };
        let target_value = self.read_action_i32(action.target, read, scratch)?;
        let step_value = self.read_action_i32(action.step, read, scratch)?;
        if step_value <= 0 {
            return Err(EvalError::NonPositiveStep {
                action: action.action_index,
                value: step_value,
            });
        }
        if !in_range(target_value, action.min, action.max) {
            return Err(EvalError::TargetOutOfRange {
                action: action.action_index,
                field: key,
                value: target_value,
                min: action.min,
                max: action.max,
            });
        }
        let next_i64 = step_toward(current, target_value, step_value);
        let next = i32::try_from(next_i64).map_err(|_| EvalError::ResultOutOfRange {
            action: action.action_index,
            field: key,
            value: next_i64,
            min: action.min,
            max: action.max,
        })?;
        if !in_range(next, action.min, action.max) {
            return Err(EvalError::ResultOutOfRange {
                action: action.action_index,
                field: key,
                value: next_i64,
                min: action.min,
                max: action.max,
            });
        }
        Ok(WriteIntent {
            component_id: action.component_id,
            field_id: action.field_id,
            action_index: action.action_index,
            value: FieldValue::I32(next),
        })
    }

    fn read_action_i32(
        &self,
        operand: Operand,
        read: &impl Fn(&FieldAddress) -> Option<FieldValue>,
        scratch: &mut EvalScratch,
    ) -> Result<i32, EvalError> {
        match operand {
            Operand::Const(ConstValue::I32(value)) => Ok(value),
            Operand::Const(ConstValue::Bool(_)) => Err(EvalError::TypeMismatch {
                field: None,
                expected: ValueType::I32,
                actual: ValueType::Bool,
            }),
            Operand::Slot(index) => {
                let slot = self
                    .slots
                    .get(index)
                    .ok_or(EvalError::InvalidTriggerState)?;
                let key = slot.key;
                if slot.address.value_type != ValueType::I32 {
                    return Err(EvalError::TypeMismatch {
                        field: Some(key),
                        expected: ValueType::I32,
                        actual: slot.address.value_type,
                    });
                }
                let Some(value) = scratch.load(index, self, read) else {
                    return Err(EvalError::MissingField { field: key });
                };
                match value {
                    FieldValue::I32(value) => Ok(value),
                    other => Err(EvalError::TypeMismatch {
                        field: Some(key),
                        expected: ValueType::I32,
                        actual: field_value_type(other),
                    }),
                }
            }
        }
    }

    fn operand_slot(&self, operand: Operand) -> Option<(usize, FieldKey)> {
        match operand {
            Operand::Slot(index) => self.slots.get(index).map(|slot| (index, slot.key)),
            Operand::Const(_) => None,
        }
    }

    fn operand_key(&self, operand: Operand) -> Option<FieldKey> {
        self.operand_slot(operand).map(|(_, key)| key)
    }
}

#[cfg(any(test, feature = "validation"))]
#[derive(Clone, Copy)]
enum Order {
    Lt,
    Lte,
}

#[cfg(test)]
mod tests;
