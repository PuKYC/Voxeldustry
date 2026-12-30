//! 把固定槽位的通用条件与 `step_toward_i32` 动作降低为无外部调用的 Cranelift IR。
//!
//! 返回码：0=条件不匹配，1=匹配且成功，动作错误=2+动作序号*3+错误种类
//! （0=步长非正，1=目标越界，2=结果越界）。

use cranelift_codegen::ir::{condcodes::IntCC, types, Block, InstBuilder, MemFlags, Value};
use cranelift_frontend::FunctionBuilder;

use super::super::{CompiledCondition, CompiledStepToward, Operand};
use crate::definition::{ConstValue, ValueType};

fn offset(index: usize) -> Option<i32> {
    index
        .checked_mul(4)
        .and_then(|bytes| i32::try_from(bytes).ok())
}

fn operand_type(rule: &super::super::PrecompiledRule, operand: Operand) -> Option<ValueType> {
    match operand {
        Operand::Const(ConstValue::I32(_)) => Some(ValueType::I32),
        Operand::Const(ConstValue::Bool(_)) => Some(ValueType::Bool),
        Operand::Slot(index) => rule.slots.get(index).map(|slot| slot.address.value_type),
    }
}

fn validate(rule: &super::super::PrecompiledRule) -> Option<()> {
    i32::try_from(rule.slots.len().checked_mul(4)?).ok()?;
    i32::try_from(rule.actions.len().checked_mul(4)?).ok()?;
    i32::try_from(rule.actions.len().checked_mul(3)?.checked_add(2)?).ok()?;

    for condition in &rule.conditions {
        match condition {
            CompiledCondition::Eq { left, right } => {
                let left = operand_type(rule, *left)?;
                let right = operand_type(rule, *right)?;
                if left != right || !matches!(left, ValueType::I32 | ValueType::Bool) {
                    return None;
                }
            }
            CompiledCondition::Lt { left, right } | CompiledCondition::Lte { left, right } => {
                if operand_type(rule, *left)? != ValueType::I32
                    || operand_type(rule, *right)? != ValueType::I32
                {
                    return None;
                }
            }
        }
    }

    for action in &rule.actions {
        if rule.slots.get(action.write_slot)?.address.value_type != ValueType::I32
            || operand_type(rule, action.target)? != ValueType::I32
            || operand_type(rule, action.step)? != ValueType::I32
        {
            return None;
        }
    }
    Some(())
}

fn lower_operand(
    builder: &mut FunctionBuilder<'_>,
    operand: Operand,
    slots_ptr: Value,
    rule: &super::super::PrecompiledRule,
) -> Option<Value> {
    match operand {
        Operand::Const(ConstValue::I32(value)) => {
            Some(builder.ins().iconst(types::I32, i64::from(value)))
        }
        Operand::Const(ConstValue::Bool(value)) => {
            Some(builder.ins().iconst(types::I32, i64::from(value)))
        }
        Operand::Slot(index) => {
            if index >= rule.slots.len() {
                return None;
            }
            let offset = offset(index)?;
            Some(
                builder
                    .ins()
                    .load(types::I32, MemFlags::new(), slots_ptr, offset),
            )
        }
    }
}

fn lower_condition(
    builder: &mut FunctionBuilder<'_>,
    condition: &CompiledCondition,
    slots_ptr: Value,
    rule: &super::super::PrecompiledRule,
) -> Option<Value> {
    let (kind, left, right) = match condition {
        CompiledCondition::Eq { left, right } => (IntCC::Equal, *left, *right),
        CompiledCondition::Lt { left, right } => (IntCC::SignedLessThan, *left, *right),
        CompiledCondition::Lte { left, right } => (IntCC::SignedLessThanOrEqual, *left, *right),
    };
    let left = lower_operand(builder, left, slots_ptr, rule)?;
    let right = lower_operand(builder, right, slots_ptr, rule)?;
    Some(builder.ins().icmp(kind, left, right))
}

fn range_error(
    builder: &mut FunctionBuilder<'_>,
    value: Value,
    min: Option<i32>,
    max: Option<i32>,
) -> Option<Value> {
    let mut error = None;
    if let Some(min) = min {
        let min = builder.ins().iconst(types::I64, i64::from(min));
        error = Some(builder.ins().icmp(IntCC::SignedLessThan, value, min));
    }
    if let Some(max) = max {
        let max = builder.ins().iconst(types::I64, i64::from(max));
        let high = builder.ins().icmp(IntCC::SignedGreaterThan, value, max);
        error = Some(match error {
            Some(low) => builder.ins().bor(low, high),
            None => high,
        });
    }
    error
}

fn branch_on_error(
    builder: &mut FunctionBuilder<'_>,
    error: Value,
    value: Value,
    outputs_ptr: Value,
    output_offset: i32,
    return_code: i32,
) -> Block {
    let error_block = builder.create_block();
    let continue_block = builder.create_block();
    builder
        .ins()
        .brif(error, error_block, &[], continue_block, &[]);
    builder.switch_to_block(error_block);
    builder
        .ins()
        .store(MemFlags::new(), value, outputs_ptr, output_offset);
    let code = builder.ins().iconst(types::I32, i64::from(return_code));
    builder.ins().return_(&[code]);
    continue_block
}

fn lower_action(
    builder: &mut FunctionBuilder<'_>,
    action: &CompiledStepToward,
    output_index: usize,
    slots_ptr: Value,
    outputs_ptr: Value,
    rule: &super::super::PrecompiledRule,
) -> Option<()> {
    let output_offset = offset(output_index)?;
    let base = i32::try_from(output_index)
        .ok()?
        .checked_mul(3)?
        .checked_add(2)?;

    let write_offset = offset(action.write_slot)?;
    let current32 = builder
        .ins()
        .load(types::I32, MemFlags::new(), slots_ptr, write_offset);
    let target32 = lower_operand(builder, action.target, slots_ptr, rule)?;
    let step32 = lower_operand(builder, action.step, slots_ptr, rule)?;

    let current = builder.ins().sextend(types::I64, current32);
    let target = builder.ins().sextend(types::I64, target32);
    let step = builder.ins().sextend(types::I64, step32);

    let zero = builder.ins().iconst(types::I64, 0);
    let step_error = builder.ins().icmp(IntCC::SignedLessThanOrEqual, step, zero);
    let next_block = branch_on_error(
        builder,
        step_error,
        step32,
        outputs_ptr,
        output_offset,
        base,
    );
    builder.switch_to_block(next_block);

    if let Some(target_error) = range_error(builder, target, action.min, action.max) {
        let next_block = branch_on_error(
            builder,
            target_error,
            target32,
            outputs_ptr,
            output_offset,
            base.checked_add(1)?,
        );
        builder.switch_to_block(next_block);
    }

    let less = builder.ins().icmp(IntCC::SignedLessThan, current, target);
    let greater = builder
        .ins()
        .icmp(IntCC::SignedGreaterThan, current, target);
    let plus = builder.ins().iadd(current, step);
    let plus_clamped = builder.ins().smin(plus, target);
    let minus = builder.ins().isub(current, step);
    let minus_clamped = builder.ins().smax(minus, target);
    let toward_less = builder.ins().select(less, plus_clamped, current);
    let next = builder.ins().select(greater, minus_clamped, toward_less);
    let next32 = builder.ins().ireduce(types::I32, next);

    if let Some(next_error) = range_error(builder, next, action.min, action.max) {
        let next_block = branch_on_error(
            builder,
            next_error,
            next32,
            outputs_ptr,
            output_offset,
            base.checked_add(2)?,
        );
        builder.switch_to_block(next_block);
    }

    builder
        .ins()
        .store(MemFlags::new(), next32, outputs_ptr, output_offset);
    Some(())
}

pub(super) fn lower(
    builder: &mut cranelift_frontend::FunctionBuilder<'_>,
    rule: &super::super::PrecompiledRule,
) -> Option<()> {
    validate(rule)?;

    let signature = &builder.func.stencil.signature;
    if signature.params.len() != 3
        || signature.returns.len() != 1
        || signature.params[0].value_type != types::I64
        || signature.params[1].value_type != types::I32
        || signature.params[2].value_type != types::I64
        || signature.returns[0].value_type != types::I32
    {
        return None;
    }

    let entry = builder.create_block();
    builder.append_block_params_for_function_params(entry);
    builder.switch_to_block(entry);
    let (slots_ptr, fire, outputs_ptr) = {
        let params = builder.block_params(entry);
        (params[0], params[1], params[2])
    };

    let mut matched = builder.ins().iconst(types::I8, 1);
    for condition in &rule.conditions {
        let condition = lower_condition(builder, condition, slots_ptr, rule)?;
        matched = builder.ins().band(matched, condition);
    }

    let mismatch_block = builder.create_block();
    let proceed_block = builder.create_block();
    let actions_block = builder.create_block();
    let success_block = builder.create_block();

    builder
        .ins()
        .brif(matched, proceed_block, &[], mismatch_block, &[]);

    builder.switch_to_block(mismatch_block);
    let zero_result = builder.ins().iconst(types::I32, 0);
    builder.ins().return_(&[zero_result]);

    builder.switch_to_block(proceed_block);
    let zero = builder.ins().iconst(types::I32, 0);
    let skip = builder.ins().icmp(IntCC::Equal, fire, zero);
    builder
        .ins()
        .brif(skip, success_block, &[], actions_block, &[]);

    builder.switch_to_block(actions_block);
    for (index, action) in rule.actions.iter().enumerate() {
        lower_action(builder, action, index, slots_ptr, outputs_ptr, rule)?;
    }
    builder.ins().jump(success_block, &[]);

    builder.switch_to_block(success_block);
    let success = builder.ins().iconst(types::I32, 1);
    builder.ins().return_(&[success]);

    builder.seal_all_blocks();
    Some(())
}
