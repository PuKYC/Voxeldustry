//! JIT 读取已验证的整数槽位或只读字段列。计时、预算、规则排序和 ECS 写入由 Rust 统一处理。
use super::{
    advance, field_value_type, Active, CompiledTrigger, EvalScratch, FieldValue, PrecompiledRule,
    Trigger, WriteIntent,
};

#[cfg(all(
    feature = "jit",
    any(target_arch = "x86_64", target_arch = "aarch64"),
    any(target_os = "linux", target_os = "windows", target_os = "macos")
))]
mod lower;

#[cfg(all(
    feature = "jit",
    any(target_arch = "x86_64", target_arch = "aarch64"),
    any(target_os = "linux", target_os = "windows", target_os = "macos")
))]
mod native;

#[cfg(not(all(
    feature = "jit",
    any(target_arch = "x86_64", target_arch = "aarch64"),
    any(target_os = "linux", target_os = "windows", target_os = "macos")
)))]
mod native {
    pub(super) struct Code;
    impl Code {
        pub(super) fn batch(
            &self,
            _: &[crate::dynamic::ColumnField<'_>],
            _: usize,
            _: bool,
            _: &mut [u32],
            _: &mut [i32],
        ) -> Option<usize> {
            None
        }
        pub(super) fn compile(_: &super::PrecompiledRule) -> Option<Self> {
            None
        }
        pub(super) fn invoke(&self, _: &[i32], _: bool, _: &mut [i32]) -> i32 {
            0
        }
    }
}

use super::super::ActionResult;
use super::{EvalError, FieldAddress, RulePlan};
use crate::dynamic::DynamicValue;
use std::sync::Arc;

/// 可信宿主后端。按输入槽位顺序编译，返回值按原计划中数值写动作的顺序排列。
/// 宿主请求由引擎根据匹配结果生成，后端不访问 ECS。
pub trait RuleBackend: Send + Sync + 'static {
    fn compile(
        &self,
        plan: &RulePlan,
        slots: &[&FieldAddress],
    ) -> Result<Box<dyn RuleKernel>, String>;
}

/// 每规则独立的纯计算函数。布尔输入为 0 或 1；返回条件是否匹配。
/// 仅当匹配且 fire 为真时填满 outputs。不得保留调用状态、执行宿主动作或修改计时。
pub trait RuleKernel: Send + Sync + 'static {
    fn evaluate(&self, inputs: &[i32], fire: bool, outputs: &mut [i32]) -> Result<bool, EvalError>;
}

/// 在安装前插入 World，显式替代内置 JIT。后端错误将终止安装。
#[derive(bevy::prelude::Resource, Clone)]
pub struct RuleBackendProvider(pub Arc<dyn RuleBackend>);

/// 安装期绑定的单规则算子：每个系统独占规则副本与暂存区。
pub(in crate::simulation) trait BoundOperator: Send + Sync + 'static {
    fn interval_column(
        &self,
    ) -> Option<(
        u32,
        crate::definition::StableTypeId,
        crate::definition::FieldId,
    )> {
        None
    }
    fn batch(
        &self,
        _: &[crate::dynamic::ColumnField<'_>],
        _: usize,
        _: bool,
        _: &mut [u32],
        _: &mut [i32],
    ) -> Option<usize> {
        None
    }
    fn apply(
        &mut self,
        tick: u64,
        active: Option<Active>,
        values: &[DynamicValue],
        result: &mut ActionResult,
    ) -> Result<Option<Active>, EvalError>;
}

/// 安装期绑定结果；后端分派在绑定阶段完成，主体循环内不再选择后端。
pub(in crate::simulation) enum BoundRule {
    Interval(NativeOperator<false>),
    OnEnter(NativeOperator<true>),
    External(ExternalOperator),
}

struct BoundRuleData {
    rule: PrecompiledRule,
    slots: Vec<usize>,
    scratch: EvalScratch,
}

impl BoundRuleData {
    fn new(rule: &PrecompiledRule, slots: Vec<usize>) -> Self {
        Self {
            rule: rule.clone(),
            slots,
            scratch: rule.scratch(),
        }
    }
}

#[inline]
fn bind_trigger(trigger: CompiledTrigger) -> Trigger {
    match trigger {
        CompiledTrigger::Interval(ticks) => Trigger::Interval { ticks },
        CompiledTrigger::OnEnter => Trigger::OnEnter,
    }
}

#[inline]
fn bound_fields<'a>(
    slots: &'a [usize],
    values: &'a [DynamicValue],
) -> impl Iterator<Item = Option<FieldValue>> + 'a {
    slots
        .iter()
        .map(|&slot| values.get(slot).copied().and_then(bound_field_value))
}

#[inline]
fn bound_field_value(value: DynamicValue) -> Option<FieldValue> {
    match value {
        DynamicValue::I32(v) => Some(FieldValue::I32(v)),
        DynamicValue::Bool(v) => Some(FieldValue::Bool(v)),
        DynamicValue::StableEntityId(_) => None,
    }
}

/// 内置 Cranelift 代码的已绑定算子。
pub(in crate::simulation) struct NativeOperator<const ENTER: bool> {
    data: BoundRuleData,
    code: Arc<native::Code>,
    ticks: u32,
}

impl<const ENTER: bool> BoundOperator for NativeOperator<ENTER> {
    fn interval_column(
        &self,
    ) -> Option<(
        u32,
        crate::definition::StableTypeId,
        crate::definition::FieldId,
    )> {
        let [action] = self.data.rule.actions.as_slice() else {
            return None;
        };
        (!ENTER && self.data.rule.requests.is_empty() && self.data.slots.len() <= 16).then_some((
            self.ticks,
            action.component_id,
            action.field_id,
        ))
    }

    fn batch(
        &self,
        fields: &[crate::dynamic::ColumnField<'_>],
        rows: usize,
        fire: bool,
        selected: &mut [u32],
        outputs: &mut [i32],
    ) -> Option<usize> {
        let mut ordered = [*fields.first()?; 16];
        let slots = ordered.get_mut(..self.data.slots.len())?;
        for (dst, &src) in slots.iter_mut().zip(&self.data.slots) {
            *dst = *fields.get(src)?;
            if dst.stride < if dst.boolean { 1 } else { 4 } || dst.bytes.is_empty() {
                return None;
            }
        }
        self.code.batch(slots, rows, fire, selected, outputs)
    }

    #[inline]
    fn apply(
        &mut self,
        tick: u64,
        active: Option<Active>,
        values: &[DynamicValue],
        result: &mut ActionResult,
    ) -> Result<Option<Active>, EvalError> {
        let rule = &self.data.rule;
        let trigger = if ENTER {
            Trigger::OnEnter
        } else {
            Trigger::Interval { ticks: self.ticks }
        };
        let fields = bound_fields(&self.data.slots, values);
        evaluate_with_invoke(
            (rule, trigger),
            tick,
            active,
            fields,
            &mut self.data.scratch,
            result,
            |inputs, fire, outputs| invoke_native(rule, &self.code, inputs, fire, outputs),
        )
    }
}

/// 宿主后端代码的已绑定算子。
pub(in crate::simulation) struct ExternalOperator {
    data: BoundRuleData,
    code: Arc<dyn RuleKernel>,
}

impl BoundOperator for ExternalOperator {
    #[inline]
    fn apply(
        &mut self,
        tick: u64,
        active: Option<Active>,
        values: &[DynamicValue],
        result: &mut ActionResult,
    ) -> Result<Option<Active>, EvalError> {
        let rule = &self.data.rule;
        let code = &self.code;
        let fields = bound_fields(&self.data.slots, values);
        evaluate_with_invoke(
            (rule, bind_trigger(rule.trigger)),
            tick,
            active,
            fields,
            &mut self.data.scratch,
            result,
            |inputs, fire, outputs| code.evaluate(inputs, fire, outputs),
        )
    }
}

/// 安装期绑定规则、后端和字段槽位。
impl PrecompiledRule {
    /// 安装期绑定单条规则、后端和字段槽位；每个系统持有独立暂存区。
    pub(in crate::simulation) fn bind_operator(
        &self,
        kernel: Option<&Kernel>,
        slots: Vec<usize>,
    ) -> BoundRule {
        match kernel {
            Some(Kernel(Implementation::Cranelift(code))) => {
                let data = BoundRuleData::new(self, slots);
                let code = Arc::clone(code);
                match self.trigger {
                    CompiledTrigger::Interval(ticks) => {
                        BoundRule::Interval(NativeOperator { data, code, ticks })
                    }
                    CompiledTrigger::OnEnter => BoundRule::OnEnter(NativeOperator {
                        data,
                        code,
                        ticks: 0,
                    }),
                }
            }
            Some(Kernel(Implementation::External(code))) => BoundRule::External(ExternalOperator {
                data: BoundRuleData::new(self, slots),
                code: Arc::clone(code),
            }),
            None => {
                unreachable!("compile_backend rejects missing kernels before system construction")
            }
        }
    }
}

pub(in crate::simulation) struct Kernel(Implementation);

enum Implementation {
    Cranelift(Arc<native::Code>),
    External(Arc<dyn RuleKernel>),
}

impl Kernel {
    pub(in crate::simulation) fn is_jit(&self) -> bool {
        matches!(self.0, Implementation::Cranelift(_))
    }

    pub(in crate::simulation) fn compile(
        rule: &PrecompiledRule,
        plan: &RulePlan,
        provider: Option<&RuleBackendProvider>,
    ) -> Result<Self, String> {
        if let Some(provider) = provider {
            return provider
                .0
                .compile(plan, &rule.addresses().collect::<Vec<_>>())
                .map(|code| Self(Implementation::External(Arc::from(code))));
        }
        native::Code::compile(rule)
            .map(|code| Self(Implementation::Cranelift(Arc::new(code))))
            .ok_or_else(|| "Cranelift JIT unavailable or compilation failed; register a RuleBackendProvider before installation".into())
    }

    #[cfg(test)]
    pub(super) fn native(rule: &PrecompiledRule) -> Self {
        Self(Implementation::Cranelift(Arc::new(
            native::Code::compile(rule).expect("JIT"),
        )))
    }

    #[cfg(test)]
    pub(super) fn evaluate(
        &self,
        rule: &PrecompiledRule,
        tick: u64,
        active: Option<Active>,
        fields: impl Iterator<Item = Option<FieldValue>>,
        scratch: &mut EvalScratch,
        result: &mut ActionResult,
    ) -> Result<Option<Active>, EvalError> {
        let trigger = bind_trigger(rule.trigger);
        match &self.0 {
            Implementation::External(code) => evaluate_with_invoke(
                (rule, trigger),
                tick,
                active,
                fields,
                scratch,
                result,
                |inputs, fire, outputs| code.evaluate(inputs, fire, outputs),
            ),
            Implementation::Cranelift(code) => evaluate_with_invoke(
                (rule, trigger),
                tick,
                active,
                fields,
                scratch,
                result,
                |inputs, fire, outputs| invoke_native(rule, code, inputs, fire, outputs),
            ),
        }
    }
}

#[inline]
fn invoke_native(
    rule: &PrecompiledRule,
    code: &native::Code,
    inputs: &[i32],
    fire: bool,
    outputs: &mut [i32],
) -> Result<bool, EvalError> {
    match code.invoke(inputs, fire, outputs) {
        0 => Ok(false),
        1 => Ok(true),
        status => Err(action_error(rule, status, outputs)),
    }
}

#[inline]
fn check_trigger(trigger: Trigger, tick: u64, active: Option<Active>) -> Result<bool, EvalError> {
    match trigger {
        Trigger::Interval { .. } => {
            if matches!(active, Some(Active::Entered)) {
                return Err(EvalError::InvalidTriggerState);
            }
            if let Some(Active::Due(due)) = active {
                if due < tick {
                    return Err(EvalError::ExpiredDue { due, now: tick });
                }
            }
            Ok(active == Some(Active::Due(tick)))
        }
        Trigger::OnEnter => {
            if matches!(active, Some(Active::Due(_))) {
                return Err(EvalError::InvalidTriggerState);
            }
            Ok(active.is_none())
        }
    }
}

#[inline]
fn evaluate_with_invoke(
    (rule, trigger): (&PrecompiledRule, Trigger),
    tick: u64,
    active: Option<Active>,
    fields: impl Iterator<Item = Option<FieldValue>>,
    scratch: &mut EvalScratch,
    result: &mut ActionResult,
    invoke: impl FnOnce(&[i32], bool, &mut [i32]) -> Result<bool, EvalError>,
) -> Result<Option<Active>, EvalError> {
    let fire = check_trigger(trigger, tick, active)?;
    scratch.inputs.clear();
    scratch.missing.clear();
    let mut fields = fields;
    for slot in &rule.slots {
        let value = fields.next().flatten();
        scratch.missing.push(value.is_none());
        let Some(value) = value else {
            scratch.inputs.push(0);
            continue;
        };
        if field_value_type(value) != slot.address.value_type {
            return Err(EvalError::TypeMismatch {
                field: Some(slot.key),
                expected: slot.address.value_type,
                actual: field_value_type(value),
            });
        }
        scratch.inputs.push(match value {
            FieldValue::I32(v) => v,
            FieldValue::Bool(v) => i32::from(v),
        });
    }
    if fields.next().is_some() {
        return Err(EvalError::InvalidTriggerState);
    }
    if rule
        .conditions
        .iter()
        .any(|condition| condition_slots(condition).any(|slot| scratch.missing[slot]))
    {
        let (next, _) = advance_matched(active, false, trigger, tick)?;
        return Ok(next);
    }
    scratch.outputs.resize(rule.actions.len(), 0);
    let missing_action = fire
        .then(|| first_missing_action(rule, &scratch.missing))
        .flatten();
    let matched = invoke(&scratch.inputs, fire, &mut scratch.outputs);
    if matches!(matched, Ok(false)) {
        return Ok(None);
    }
    let (next, fired) = advance_matched(active, true, trigger, tick)?;
    if let (Err(error), Some((action, missing))) = (&matched, &missing_action) {
        if action_error_index(error).is_none_or(|failed| *action <= failed) {
            return Err(missing.clone());
        }
    }
    matched?;
    if fired != fire {
        return Err(EvalError::InvalidTriggerState);
    }
    if fired {
        if let Some((_, error)) = missing_action {
            return Err(error);
        }
        result.requests.extend_from_slice(&rule.requests);
        result.writes.extend(
            rule.actions
                .iter()
                .zip(&scratch.outputs)
                .map(|(action, &value)| WriteIntent {
                    component_id: action.component_id,
                    field_id: action.field_id,
                    action_index: action.action_index,
                    value: FieldValue::I32(value),
                }),
        );
    }
    Ok(next)
}

#[inline]
fn condition_slots(condition: &super::CompiledCondition) -> impl Iterator<Item = usize> {
    use super::{CompiledCondition, Operand};
    let operands = match condition {
        CompiledCondition::Eq { left, right }
        | CompiledCondition::Lt { left, right }
        | CompiledCondition::Lte { left, right } => [*left, *right],
    };
    operands.into_iter().filter_map(|operand| match operand {
        Operand::Slot(slot) => Some(slot),
        Operand::Const(_) => None,
    })
}

#[inline]
fn first_missing_action(rule: &PrecompiledRule, missing: &[bool]) -> Option<(usize, EvalError)> {
    use super::Operand;
    for action in &rule.actions {
        if missing[action.write_slot] {
            return Some((
                action.action_index,
                EvalError::MissingField {
                    field: rule.slots[action.write_slot].key,
                },
            ));
        }
        for operand in [action.target, action.step] {
            match operand {
                Operand::Slot(slot) if missing[slot] => {
                    return Some((
                        action.action_index,
                        EvalError::MissingField {
                            field: rule.slots[slot].key,
                        },
                    ));
                }
                _ => {}
            }
        }
    }
    None
}

#[inline]
fn action_error_index(error: &EvalError) -> Option<usize> {
    match error {
        EvalError::NonPositiveStep { action, .. }
        | EvalError::TargetOutOfRange { action, .. }
        | EvalError::ResultOutOfRange { action, .. } => Some(*action),
        _ => None,
    }
}

#[inline]
fn advance_matched(
    active: Option<Active>,
    matched: bool,
    trigger: Trigger,
    tick: u64,
) -> Result<(Option<Active>, bool), EvalError> {
    advance(active, matched, trigger, tick).map_err(|_| match trigger {
        Trigger::Interval { ticks } => EvalError::TimerOverflow { now: tick, ticks },
        Trigger::OnEnter => EvalError::InvalidTriggerState,
    })
}

fn action_error(rule: &PrecompiledRule, status: i32, outputs: &[i32]) -> EvalError {
    let code = status.wrapping_sub(2) as usize;
    let index = code / 3;
    let Some(item) = rule.actions.get(index) else {
        return EvalError::InvalidTriggerState;
    };
    let action = item.action_index;
    let field = rule.slots[item.write_slot].key;
    let (min, max, value) = (item.min, item.max, outputs[index]);
    match code % 3 {
        0 => EvalError::NonPositiveStep { action, value },
        1 => EvalError::TargetOutOfRange {
            action,
            field,
            value,
            min,
            max,
        },
        _ => EvalError::ResultOutOfRange {
            action,
            field,
            value: i64::from(value),
            min,
            max,
        },
    }
}
