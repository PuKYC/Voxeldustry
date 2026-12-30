//! 规则求值纯函数：只读阶段输入，输出下次到期与有序写入意图。
//!
//! 本模块不访问 Bevy `World`，也不提交写入；所有动作共享同一份回调输入。

use crate::definition::rules::HostRequestArgument;
#[cfg(any(test, feature = "validation"))]
use crate::definition::{
    Access, ActionPlan, ConditionPlan, ConstValue, RulePlan, TriggerPlan, ValueExpr,
};
use crate::definition::{FieldAddress, FieldId, FieldValue, RulePhase, StableTypeId, ValueType};
#[cfg(any(test, feature = "validation"))]
use crate::rules::{advance, Active, Trigger, MAX_TICKS};

pub mod precompiled;

/// 稳定组件类型 + 组件内字段 ID 的字段键。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FieldKey {
    pub component_id: StableTypeId,
    pub field_id: FieldId,
}

impl FieldKey {
    /// 从编译后的字段地址取稳定键。
    #[must_use]
    pub fn from_address(address: &FieldAddress) -> Self {
        Self {
            component_id: address.component_id,
            field_id: address.field_id,
        }
    }
}

/// 结构化求值错误；任何错误都不会产生部分写入。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EvalError {
    /// 已有到期步早于当前步。
    ExpiredDue { due: u64, now: u64 },
    /// 计划的 interval 不在合法范围内。
    InvalidInterval { ticks: u32 },
    /// 到期步或首匹配计时加法溢出。
    TimerOverflow { now: u64, ticks: u32 },
    /// 动作读取的字段不存在。
    MissingField { field: FieldKey },
    /// 回调值或计划类型不匹配。
    TypeMismatch {
        field: Option<FieldKey>,
        expected: ValueType,
        actual: ValueType,
    },
    /// 动作写入只读字段。
    ReadOnlyField { field: FieldKey },
    /// 运行时步长非正。
    NonPositiveStep { action: usize, value: i32 },
    /// 目标值超出写入字段声明的 min/max。
    TargetOutOfRange {
        action: usize,
        field: FieldKey,
        value: i32,
        min: Option<i32>,
        max: Option<i32>,
    },
    /// 计算结果超出写入字段声明的 min/max。
    ResultOutOfRange {
        action: usize,
        field: FieldKey,
        value: i64,
        min: Option<i32>,
        max: Option<i32>,
    },
    /// 状态种类与触发类型不匹配。
    InvalidTriggerState,
}

/// 单条有序写入意图。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WriteIntent {
    pub component_id: StableTypeId,
    pub field_id: FieldId,
    pub action_index: usize,
    pub value: FieldValue,
}

/// 一条有序宿主请求意图（尚未附加主体与全局 tick）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostRequestIntent {
    pub action_index: usize,
    pub op: String,
    pub version: u32,
    pub rule_id: String,
    pub phase: RulePhase,
    pub argument: HostRequestArgument,
}

fn field_value_type(value: FieldValue) -> ValueType {
    match value {
        FieldValue::I32(_) => ValueType::I32,
        FieldValue::Bool(_) => ValueType::Bool,
    }
}

#[derive(Default)]
pub(super) struct ActionResult {
    pub(super) writes: Vec<WriteIntent>,
    pub(super) requests: Vec<HostRequestIntent>,
}

#[cfg(any(test, feature = "validation"))]
pub(super) use reference::evaluate_into;
#[cfg(any(test, feature = "validation"))]
pub use reference::{evaluate, evaluate_active, ActiveEvaluation, Evaluation};

#[cfg(any(test, feature = "validation"))]
mod reference {
    use super::*;
    /// 一次求值输出的下次到期、有序写入与宿主请求意图。
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Evaluation {
        pub next_due: Option<u64>,
        pub writes: Vec<WriteIntent>,
        pub requests: Vec<HostRequestIntent>,
    }

    /// 类型化触发求值结果，区分 `Active::Entered` 与 `Active::Due`。
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct ActiveEvaluation {
        pub next: Option<Active>,
        pub writes: Vec<WriteIntent>,
        pub requests: Vec<HostRequestIntent>,
    }

    /// 对单个主体求值一条 interval 规则（保留既有 `due` 接口）。
    ///
    /// 非 interval 规则会明确返回 [`EvalError::InvalidTriggerState`]；需要 `on_enter`
    /// 时使用 [`evaluate_active`]。`read` 是只读阶段快照访问器；不存在字段返回
    /// `None`。条件缺字段视为不匹配并取消计时；动作缺字段返回结构化错误且不输出
    /// 任何写入。
    pub fn evaluate(
        plan: &RulePlan,
        tick: u64,
        due: Option<u64>,
        read: impl Fn(&FieldAddress) -> Option<FieldValue>,
    ) -> Result<Evaluation, EvalError> {
        if !matches!(plan.trigger, TriggerPlan::Interval { .. }) {
            return Err(EvalError::InvalidTriggerState);
        }
        let result = evaluate_active(plan, tick, due.map(Active::Due), read)?;
        let next_due = match result.next {
            Some(Active::Due(next)) => Some(next),
            _ => None,
        };
        Ok(Evaluation {
            next_due,
            writes: result.writes,
            requests: result.requests,
        })
    }

    /// 对单个主体求值一条规则，允许传入完整的类型化触发状态。
    pub fn evaluate_active(
        plan: &RulePlan,
        tick: u64,
        active: Option<Active>,
        read: impl Fn(&FieldAddress) -> Option<FieldValue>,
    ) -> Result<ActiveEvaluation, EvalError> {
        let mut output = ActionResult::default();
        let next = evaluate_into(plan, tick, active, read, &mut output)?;
        Ok(ActiveEvaluation {
            next,
            writes: output.writes,
            requests: output.requests,
        })
    }

    /// 只追加到当前规则的私有缓冲；任一主体失败时调用者丢弃整个批次。
    pub(in crate::simulation) fn evaluate_into(
        plan: &RulePlan,
        tick: u64,
        active: Option<Active>,
        read: impl Fn(&FieldAddress) -> Option<FieldValue>,
        output: &mut ActionResult,
    ) -> Result<Option<Active>, EvalError> {
        let (next, fire) = match &plan.trigger {
            TriggerPlan::Interval { ticks } => evaluate_interval(plan, tick, active, *ticks, &read),
            TriggerPlan::OnEnter => evaluate_on_enter(plan, tick, active, &read),
        }?;
        if fire {
            evaluate_actions(plan, &read, output)?;
        }
        Ok(next)
    }

    fn evaluate_interval(
        plan: &RulePlan,
        tick: u64,
        active: Option<Active>,
        ticks: u32,
        read: &impl Fn(&FieldAddress) -> Option<FieldValue>,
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
        let matches = conditions_match(plan, read)?;
        advance(active, matches, Trigger::Interval { ticks }, tick)
            .map_err(|_| EvalError::TimerOverflow { now: tick, ticks })
    }

    fn evaluate_on_enter(
        plan: &RulePlan,
        tick: u64,
        active: Option<Active>,
        read: &impl Fn(&FieldAddress) -> Option<FieldValue>,
    ) -> Result<(Option<Active>, bool), EvalError> {
        if matches!(active, Some(Active::Due(_))) {
            return Err(EvalError::InvalidTriggerState);
        }
        let matches = conditions_match(plan, read)?;
        advance(active, matches, Trigger::OnEnter, tick).map_err(|_| EvalError::InvalidTriggerState)
    }

    fn conditions_match(
        plan: &RulePlan,
        read: &impl Fn(&FieldAddress) -> Option<FieldValue>,
    ) -> Result<bool, EvalError> {
        for condition in &plan.when {
            if !condition_matches(condition, read)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn condition_matches(
        condition: &ConditionPlan,
        read: &impl Fn(&FieldAddress) -> Option<FieldValue>,
    ) -> Result<bool, EvalError> {
        match condition {
            ConditionPlan::Eq { left, right } => eq_condition(left, right, read),
            ConditionPlan::Lt { left, right } => lt_condition(left, right, read),
            ConditionPlan::Lte { left, right } => lte_condition(left, right, read),
        }
    }

    fn eq_condition(
        left: &ValueExpr,
        right: &ValueExpr,
        read: &impl Fn(&FieldAddress) -> Option<FieldValue>,
    ) -> Result<bool, EvalError> {
        let left_type = left.value_type();
        let right_type = right.value_type();
        if left_type != right_type {
            return Err(EvalError::TypeMismatch {
                field: field_key_of(right),
                expected: left_type,
                actual: right_type,
            });
        }
        if !matches!(left_type, ValueType::I32 | ValueType::Bool) {
            return Err(EvalError::TypeMismatch {
                field: field_key_of(left),
                expected: ValueType::I32,
                actual: left_type,
            });
        }
        let Some(left_value) = read_expression(left, read)? else {
            return Ok(false);
        };
        let Some(right_value) = read_expression(right, read)? else {
            return Ok(false);
        };
        Ok(left_value == right_value)
    }

    fn lt_condition(
        left: &ValueExpr,
        right: &ValueExpr,
        read: &impl Fn(&FieldAddress) -> Option<FieldValue>,
    ) -> Result<bool, EvalError> {
        let Some(left_value) = read_condition_i32(left, read)? else {
            return Ok(false);
        };
        let Some(right_value) = read_condition_i32(right, read)? else {
            return Ok(false);
        };
        Ok(left_value < right_value)
    }

    fn lte_condition(
        left: &ValueExpr,
        right: &ValueExpr,
        read: &impl Fn(&FieldAddress) -> Option<FieldValue>,
    ) -> Result<bool, EvalError> {
        let Some(left_value) = read_condition_i32(left, read)? else {
            return Ok(false);
        };
        let Some(right_value) = read_condition_i32(right, read)? else {
            return Ok(false);
        };
        Ok(left_value <= right_value)
    }

    fn read_expression(
        expression: &ValueExpr,
        read: &impl Fn(&FieldAddress) -> Option<FieldValue>,
    ) -> Result<Option<FieldValue>, EvalError> {
        match expression {
            ValueExpr::Const(ConstValue::I32(value)) => Ok(Some(FieldValue::I32(*value))),
            ValueExpr::Const(ConstValue::Bool(value)) => Ok(Some(FieldValue::Bool(*value))),
            ValueExpr::Field(address) => {
                let Some(value) = read(address) else {
                    return Ok(None);
                };
                let expected = address.value_type;
                let actual = field_value_type(value);
                if actual != expected {
                    return Err(EvalError::TypeMismatch {
                        field: Some(FieldKey::from_address(address)),
                        expected,
                        actual,
                    });
                }
                Ok(Some(value))
            }
        }
    }

    fn read_condition_i32(
        expression: &ValueExpr,
        read: &impl Fn(&FieldAddress) -> Option<FieldValue>,
    ) -> Result<Option<i32>, EvalError> {
        if expression.value_type() != ValueType::I32 {
            return Err(EvalError::TypeMismatch {
                field: field_key_of(expression),
                expected: ValueType::I32,
                actual: expression.value_type(),
            });
        }
        match read_expression(expression, read)? {
            Some(FieldValue::I32(value)) => Ok(Some(value)),
            Some(other) => Err(EvalError::TypeMismatch {
                field: field_key_of(expression),
                expected: ValueType::I32,
                actual: field_value_type(other),
            }),
            None => Ok(None),
        }
    }

    fn field_key_of(expression: &ValueExpr) -> Option<FieldKey> {
        match expression {
            ValueExpr::Field(address) => Some(FieldKey::from_address(address)),
            ValueExpr::Const(_) => None,
        }
    }

    fn evaluate_actions(
        plan: &RulePlan,
        read: &impl Fn(&FieldAddress) -> Option<FieldValue>,
        result: &mut ActionResult,
    ) -> Result<(), EvalError> {
        for (action_index, action) in plan.actions.iter().enumerate() {
            match action {
                ActionPlan::StepTowardI32 { .. } => {
                    result
                        .writes
                        .push(evaluate_action(action_index, action, read)?);
                }
                ActionPlan::HostRequest {
                    op,
                    version,
                    rule_id,
                    phase,
                    argument,
                } => {
                    result.requests.push(HostRequestIntent {
                        action_index,
                        op: op.clone(),
                        version: *version,
                        rule_id: rule_id.clone(),
                        phase: *phase,
                        argument: *argument,
                    });
                }
            }
        }
        Ok(())
    }

    fn evaluate_action(
        action_index: usize,
        action: &ActionPlan,
        read: &impl Fn(&FieldAddress) -> Option<FieldValue>,
    ) -> Result<WriteIntent, EvalError> {
        let ActionPlan::StepTowardI32 {
            write,
            target,
            step,
        } = action
        else {
            return Err(EvalError::InvalidTriggerState);
        };
        let key = FieldKey::from_address(write);
        if write.value_type != ValueType::I32 {
            return Err(EvalError::TypeMismatch {
                field: Some(key),
                expected: ValueType::I32,
                actual: write.value_type,
            });
        }
        if write.access != Access::ReadWrite {
            return Err(EvalError::ReadOnlyField { field: key });
        }
        let Some(current_value) = read(write) else {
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
        let target_value = read_action_i32(target, read)?;
        let step_value = read_action_i32(step, read)?;
        if step_value <= 0 {
            return Err(EvalError::NonPositiveStep {
                action: action_index,
                value: step_value,
            });
        }
        let target_out = !in_range(target_value, write.min, write.max);
        if target_out {
            return Err(EvalError::TargetOutOfRange {
                action: action_index,
                field: key,
                value: target_value,
                min: write.min,
                max: write.max,
            });
        }
        let next_i64 = step_toward(current, target_value, step_value);
        let next = i32::try_from(next_i64).map_err(|_| EvalError::ResultOutOfRange {
            action: action_index,
            field: key,
            value: next_i64,
            min: write.min,
            max: write.max,
        })?;
        if !in_range(next, write.min, write.max) {
            return Err(EvalError::ResultOutOfRange {
                action: action_index,
                field: key,
                value: next_i64,
                min: write.min,
                max: write.max,
            });
        }
        Ok(WriteIntent {
            component_id: write.component_id,
            field_id: write.field_id,
            action_index,
            value: FieldValue::I32(next),
        })
    }

    fn read_action_i32(
        expression: &ValueExpr,
        read: &impl Fn(&FieldAddress) -> Option<FieldValue>,
    ) -> Result<i32, EvalError> {
        match expression {
            ValueExpr::Const(ConstValue::I32(value)) => Ok(*value),
            ValueExpr::Const(ConstValue::Bool(_)) => Err(EvalError::TypeMismatch {
                field: None,
                expected: ValueType::I32,
                actual: ValueType::Bool,
            }),
            ValueExpr::Field(address) => {
                let key = FieldKey::from_address(address);
                if address.value_type != ValueType::I32 {
                    return Err(EvalError::TypeMismatch {
                        field: Some(key),
                        expected: ValueType::I32,
                        actual: address.value_type,
                    });
                }
                let Some(value) = read(address) else {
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

    pub(super) fn in_range(value: i32, min: Option<i32>, max: Option<i32>) -> bool {
        min.is_none_or(|bound| value >= bound) && max.is_none_or(|bound| value <= bound)
    }

    pub(super) fn step_toward(current: i32, target: i32, step: i32) -> i64 {
        let current = i64::from(current);
        let target = i64::from(target);
        let step = i64::from(step);
        if current < target {
            (current + step).min(target)
        } else if current > target {
            (current - step).max(target)
        } else {
            current
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::{QueryPlan, RulePhase};
    use std::collections::BTreeMap;

    const THERMAL: u32 = 7001;
    const HEATER: u32 = 7002;

    fn address(
        component: u32,
        field: u32,
        field_type: ValueType,
        access: Access,
        min: Option<i32>,
        max: Option<i32>,
    ) -> FieldAddress {
        FieldAddress {
            component: format!("test:component_{component}"),
            component_id: StableTypeId::new(component),
            field: format!("field_{field}"),
            field_id: FieldId::new(field),
            value_type: field_type,
            unit: None,
            access,
            min,
            max,
        }
    }

    fn step_action(write: FieldAddress, target: ValueExpr, step: ValueExpr) -> ActionPlan {
        ActionPlan::StepTowardI32 {
            write,
            target,
            step,
        }
    }

    fn thermal_plan(actions: Vec<ActionPlan>) -> RulePlan {
        RulePlan {
            id: "lab:heat".to_string(),
            phase: RulePhase::EngineSimulate,
            priority: 0,
            query: QueryPlan { all: Vec::new() },
            when: vec![ConditionPlan::Lt {
                left: ValueExpr::Field(address(
                    THERMAL,
                    1,
                    ValueType::I32,
                    Access::ReadWrite,
                    None,
                    None,
                )),
                right: ValueExpr::Field(address(
                    THERMAL,
                    2,
                    ValueType::I32,
                    Access::ReadWrite,
                    None,
                    None,
                )),
            }],
            trigger: TriggerPlan::Interval { ticks: 5 },
            actions,
        }
    }

    fn values(current: i32, target: i32, step: i32) -> BTreeMap<FieldKey, FieldValue> {
        let mut map = BTreeMap::new();
        map.insert(
            FieldKey {
                component_id: StableTypeId::new(THERMAL),
                field_id: FieldId::new(1),
            },
            FieldValue::I32(current),
        );
        map.insert(
            FieldKey {
                component_id: StableTypeId::new(THERMAL),
                field_id: FieldId::new(2),
            },
            FieldValue::I32(target),
        );
        map.insert(
            FieldKey {
                component_id: StableTypeId::new(HEATER),
                field_id: FieldId::new(2),
            },
            FieldValue::I32(step),
        );
        map
    }

    fn read<'a>(
        map: &'a BTreeMap<FieldKey, FieldValue>,
    ) -> impl Fn(&FieldAddress) -> Option<FieldValue> + 'a {
        move |address| map.get(&FieldKey::from_address(address)).copied()
    }

    fn thermal_action(write: FieldAddress, target: FieldAddress, step: FieldAddress) -> ActionPlan {
        step_action(write, ValueExpr::Field(target), ValueExpr::Field(step))
    }

    #[test]
    fn interval_timing_and_direction_boundaries() {
        let write = address(THERMAL, 1, ValueType::I32, Access::ReadWrite, None, None);
        let target = address(THERMAL, 2, ValueType::I32, Access::ReadWrite, None, None);
        let step = address(HEATER, 2, ValueType::I32, Access::ReadWrite, Some(1), None);
        let plan = thermal_plan(vec![thermal_action(
            write.clone(),
            target.clone(),
            step.clone(),
        )]);
        let mut map = values(20000, 20500, 250);

        let first = evaluate(&plan, 1, None, read(&map)).unwrap();
        assert_eq!(first.next_due, Some(6));
        assert!(first.writes.is_empty());

        let early = evaluate(&plan, 4, Some(6), read(&map)).unwrap();
        assert_eq!(early.next_due, Some(6));
        assert!(early.writes.is_empty());

        let due = evaluate(&plan, 6, Some(6), read(&map)).unwrap();
        assert_eq!(due.next_due, Some(11));
        assert_eq!(due.writes.len(), 1);
        assert_eq!(due.writes[0].component_id.get(), THERMAL);
        assert_eq!(due.writes[0].field_id, FieldId::new(1));
        assert_eq!(due.writes[0].action_index, 0);
        assert_eq!(due.writes[0].value, FieldValue::I32(20250));

        map.insert(
            FieldKey {
                component_id: StableTypeId::new(THERMAL),
                field_id: FieldId::new(1),
            },
            FieldValue::I32(20250),
        );
        map.insert(
            FieldKey {
                component_id: StableTypeId::new(HEATER),
                field_id: FieldId::new(2),
            },
            FieldValue::I32(300),
        );
        let clamped = evaluate(&plan, 11, Some(11), read(&map)).unwrap();
        assert_eq!(clamped.next_due, Some(16));
        assert_eq!(clamped.writes[0].value, FieldValue::I32(20500));

        map.insert(
            FieldKey {
                component_id: StableTypeId::new(THERMAL),
                field_id: FieldId::new(1),
            },
            FieldValue::I32(20500),
        );
        let cancelled = evaluate(&plan, 12, Some(16), read(&map)).unwrap();
        assert_eq!(cancelled.next_due, None);
        assert!(cancelled.writes.is_empty());

        map.insert(
            FieldKey {
                component_id: StableTypeId::new(THERMAL),
                field_id: FieldId::new(1),
            },
            FieldValue::I32(20500),
        );
        map.insert(
            FieldKey {
                component_id: StableTypeId::new(THERMAL),
                field_id: FieldId::new(2),
            },
            FieldValue::I32(20000),
        );
        map.insert(
            FieldKey {
                component_id: StableTypeId::new(HEATER),
                field_id: FieldId::new(2),
            },
            FieldValue::I32(3000),
        );
        let mut reverse_plan = plan.clone();
        reverse_plan.when.clear();
        let reverse = evaluate(&reverse_plan, 20, Some(20), read(&map)).unwrap();
        assert_eq!(reverse.writes[0].value, FieldValue::I32(20000));
    }

    #[test]
    fn on_enter_uses_typed_active_and_fires_once_per_entry() {
        let write = address(THERMAL, 1, ValueType::I32, Access::ReadWrite, None, None);
        let target = address(THERMAL, 2, ValueType::I32, Access::ReadWrite, None, None);
        let step = address(HEATER, 2, ValueType::I32, Access::ReadWrite, Some(1), None);
        let mut plan = thermal_plan(vec![thermal_action(write, target, step)]);
        plan.trigger = TriggerPlan::OnEnter;
        let map = values(20000, 20500, 250);

        let first = evaluate_active(&plan, 1, None, read(&map)).unwrap();
        assert_eq!(first.next, Some(Active::Entered));
        assert_eq!(first.writes.len(), 1);
        assert_eq!(first.writes[0].value, FieldValue::I32(20250));

        let held = evaluate_active(&plan, 2, Some(Active::Entered), read(&map)).unwrap();
        assert_eq!(held.next, Some(Active::Entered));
        assert!(held.writes.is_empty());

        let false_map = values(20500, 20500, 250);
        let exited = evaluate_active(&plan, 3, Some(Active::Entered), read(&false_map)).unwrap();
        assert_eq!(exited.next, None);
        assert!(exited.writes.is_empty());

        let reentered = evaluate_active(&plan, 4, None, read(&map)).unwrap();
        assert_eq!(reentered.next, Some(Active::Entered));
        assert_eq!(reentered.writes.len(), 1);

        let mismatch = evaluate_active(&plan, 5, Some(Active::Due(9)), read(&map)).unwrap_err();
        assert_eq!(mismatch, EvalError::InvalidTriggerState);
        let rejected = evaluate(&plan, 1, None, read(&map)).unwrap_err();
        assert_eq!(rejected, EvalError::InvalidTriggerState);
    }

    #[test]
    fn false_or_missing_condition_cancels_timer_and_expired_due_errors() {
        let write = address(THERMAL, 1, ValueType::I32, Access::ReadWrite, None, None);
        let target = address(THERMAL, 2, ValueType::I32, Access::ReadWrite, None, None);
        let step = address(HEATER, 2, ValueType::I32, Access::ReadWrite, Some(1), None);
        let plan = thermal_plan(vec![thermal_action(write, target, step)]);
        let mut map = values(20000, 20500, 250);
        map.insert(
            FieldKey {
                component_id: StableTypeId::new(THERMAL),
                field_id: FieldId::new(1),
            },
            FieldValue::I32(20500),
        );
        let cancelled = evaluate(&plan, 6, Some(6), read(&map)).unwrap();
        assert_eq!(cancelled.next_due, None);
        assert!(cancelled.writes.is_empty());

        map.remove(&FieldKey {
            component_id: StableTypeId::new(THERMAL),
            field_id: FieldId::new(1),
        });
        let missing = evaluate(&plan, 6, Some(6), read(&map)).unwrap();
        assert_eq!(missing.next_due, None);
        assert!(missing.writes.is_empty());

        let expired = evaluate(&plan, 7, Some(6), read(&map)).unwrap_err();
        assert_eq!(expired, EvalError::ExpiredDue { due: 6, now: 7 });
    }

    #[test]
    fn overflow_and_invalid_interval_report_without_writes() {
        let write = address(THERMAL, 1, ValueType::I32, Access::ReadWrite, None, None);
        let always = RulePlan {
            id: "lab:always".to_string(),
            phase: RulePhase::EngineSimulate,
            priority: 0,
            query: QueryPlan { all: Vec::new() },
            when: vec![ConditionPlan::Eq {
                left: ValueExpr::Const(ConstValue::Bool(true)),
                right: ValueExpr::Const(ConstValue::Bool(true)),
            }],
            trigger: TriggerPlan::Interval { ticks: 5 },
            actions: vec![step_action(
                write,
                ValueExpr::Const(ConstValue::I32(10)),
                ValueExpr::Const(ConstValue::I32(1)),
            )],
        };
        let mut map = BTreeMap::new();
        map.insert(
            FieldKey {
                component_id: StableTypeId::new(THERMAL),
                field_id: FieldId::new(1),
            },
            FieldValue::I32(0),
        );
        let overflow = evaluate(&always, u64::MAX, None, read(&map)).unwrap_err();
        assert_eq!(
            overflow,
            EvalError::TimerOverflow {
                now: u64::MAX,
                ticks: 5
            }
        );

        let due_overflow = evaluate(&always, u64::MAX, Some(u64::MAX), read(&map)).unwrap_err();
        assert_eq!(
            due_overflow,
            EvalError::TimerOverflow {
                now: u64::MAX,
                ticks: 5
            }
        );

        let mut invalid = always.clone();
        invalid.trigger = TriggerPlan::Interval { ticks: 0 };
        let invalid = evaluate(&invalid, 1, None, read(&map)).unwrap_err();
        assert_eq!(invalid, EvalError::InvalidInterval { ticks: 0 });
    }

    #[test]
    fn actions_share_phase_input_and_fail_without_partial_output() {
        let write = address(THERMAL, 1, ValueType::I32, Access::ReadWrite, None, None);
        let mut map = BTreeMap::new();
        map.insert(
            FieldKey {
                component_id: StableTypeId::new(THERMAL),
                field_id: FieldId::new(1),
            },
            FieldValue::I32(100),
        );
        let mut plan = thermal_plan(vec![
            step_action(
                write.clone(),
                ValueExpr::Const(ConstValue::I32(200)),
                ValueExpr::Const(ConstValue::I32(150)),
            ),
            step_action(
                write.clone(),
                ValueExpr::Const(ConstValue::I32(300)),
                ValueExpr::Const(ConstValue::I32(50)),
            ),
        ]);
        plan.when.clear();
        let result = evaluate(&plan, 5, Some(5), read(&map)).unwrap();
        assert_eq!(
            result.writes.iter().map(|w| w.value).collect::<Vec<_>>(),
            vec![FieldValue::I32(200), FieldValue::I32(150)]
        );

        let mut failing = thermal_plan(vec![
            step_action(
                write.clone(),
                ValueExpr::Const(ConstValue::I32(200)),
                ValueExpr::Const(ConstValue::I32(150)),
            ),
            step_action(
                write,
                ValueExpr::Const(ConstValue::I32(200)),
                ValueExpr::Const(ConstValue::I32(0)),
            ),
        ]);
        failing.when.clear();
        let error = evaluate(&failing, 5, Some(5), read(&map)).unwrap_err();
        assert_eq!(
            error,
            EvalError::NonPositiveStep {
                action: 1,
                value: 0
            }
        );
    }

    #[test]
    fn types_missing_fields_read_only_and_target_ranges_are_checked() {
        let bounded = address(
            THERMAL,
            1,
            ValueType::I32,
            Access::ReadWrite,
            Some(150),
            Some(250),
        );
        let mut plan = thermal_plan(vec![step_action(
            bounded.clone(),
            ValueExpr::Const(ConstValue::I32(300)),
            ValueExpr::Const(ConstValue::I32(10)),
        )]);
        plan.when.clear();
        let mut map = BTreeMap::new();
        map.insert(FieldKey::from_address(&bounded), FieldValue::I32(200));
        let out_of_range = evaluate(&plan, 5, Some(5), read(&map)).unwrap_err();
        assert!(matches!(
            out_of_range,
            EvalError::TargetOutOfRange { action: 0, .. }
        ));

        map.insert(FieldKey::from_address(&bounded), FieldValue::Bool(true));
        let mismatched = evaluate(&plan, 5, Some(5), read(&map)).unwrap_err();
        assert!(matches!(mismatched, EvalError::TypeMismatch { .. }));

        map.remove(&FieldKey::from_address(&bounded));
        let missing = evaluate(&plan, 5, Some(5), read(&map)).unwrap_err();
        assert_eq!(
            missing,
            EvalError::MissingField {
                field: FieldKey::from_address(&bounded)
            }
        );

        let read_only = address(THERMAL, 1, ValueType::I32, Access::ReadOnly, None, None);
        map.insert(FieldKey::from_address(&read_only), FieldValue::I32(1));
        let mut plan = thermal_plan(vec![step_action(
            read_only.clone(),
            ValueExpr::Const(ConstValue::I32(2)),
            ValueExpr::Const(ConstValue::I32(1)),
        )]);
        plan.when.clear();
        let error = evaluate(&plan, 5, Some(5), read(&map)).unwrap_err();
        assert_eq!(
            error,
            EvalError::ReadOnlyField {
                field: FieldKey::from_address(&read_only)
            }
        );
    }
}
