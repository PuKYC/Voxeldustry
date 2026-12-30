//! JIT 只接收已验证的整数槽位。计时、预算、规则排序和 ECS 写入由 Rust 统一处理。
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
    pub(super) enum Code {}
    impl Code {
        pub(super) fn compile(_: &super::PrecompiledRule) -> Option<Self> {
            None
        }
        pub(super) fn invoke(&self, _: &[i32], _: bool, _: &mut [i32]) -> i32 {
            match *self {}
        }
    }
}

use super::super::ActionResult;
use super::{EvalError, FieldAddress, RulePlan};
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

pub(in crate::simulation) struct Kernel(Implementation);

enum Implementation {
    Cranelift(Box<native::Code>),
    External(Box<dyn RuleKernel>),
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
                .map(|code| Self(Implementation::External(code)));
        }
        native::Code::compile(rule).map(|code| Self(Implementation::Cranelift(Box::new(code))))
            .ok_or_else(|| "Cranelift JIT unavailable or compilation failed; register a RuleBackendProvider before installation".into())
    }

    /// 有错误时不发布写入意图，不通过其他执行器重放。
    pub(super) fn evaluate(
        &self,
        rule: &PrecompiledRule,
        tick: u64,
        active: Option<Active>,
        fields: impl Iterator<Item = Option<FieldValue>>,
        scratch: &mut EvalScratch,
        result: &mut ActionResult,
    ) -> Result<Option<Active>, EvalError> {
        let trigger = match (rule.trigger, active) {
            (CompiledTrigger::Interval(_), Some(Active::Entered))
            | (CompiledTrigger::OnEnter, Some(Active::Due(_))) => {
                return Err(EvalError::InvalidTriggerState)
            }
            (CompiledTrigger::Interval(_), Some(Active::Due(due))) if due < tick => {
                return Err(EvalError::ExpiredDue { due, now: tick })
            }
            (CompiledTrigger::Interval(ticks), _) => Trigger::Interval { ticks },
            (CompiledTrigger::OnEnter, _) => Trigger::OnEnter,
        };
        let fire = match trigger {
            Trigger::Interval { .. } => active == Some(Active::Due(tick)),
            Trigger::OnEnter => active.is_none(),
        };
        scratch.inputs.clear();
        for (slot, value) in rule.slots.iter().zip(fields) {
            let value = value.ok_or(EvalError::MissingField { field: slot.key })?;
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
        scratch.outputs.resize(rule.actions.len(), 0);
        if scratch.inputs.len() != rule.slots.len() {
            return Err(EvalError::InvalidTriggerState);
        }
        let matched = match &self.0 {
            Implementation::External(code) => {
                code.evaluate(&scratch.inputs, fire, &mut scratch.outputs)
            }
            Implementation::Cranelift(code) => {
                match code.invoke(&scratch.inputs, fire, &mut scratch.outputs) {
                    0 => Ok(false),
                    1 => Ok(true),
                    status => Err(action_error(rule, status, &scratch.outputs)),
                }
            }
        };
        if matches!(matched, Ok(false)) {
            return Ok(None);
        }
        let (next, fired) = advance(active, true, trigger, tick).map_err(|_| match trigger {
            Trigger::Interval { ticks } => EvalError::TimerOverflow { now: tick, ticks },
            Trigger::OnEnter => EvalError::InvalidTriggerState,
        })?;
        matched?;
        if fired != fire {
            return Err(EvalError::InvalidTriggerState);
        }
        if fired {
            result.requests.extend_from_slice(&rule.requests);
            result
                .writes
                .extend(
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
