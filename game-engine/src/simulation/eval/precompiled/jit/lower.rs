//! 把固定槽位的通用条件与 `step_toward_i32` 动作降低为无外部调用的 Cranelift IR。
//!
//! 返回码：0=条件不匹配，1=匹配且成功，动作错误=2+动作序号*3+错误种类
//! （0=步长非正，1=目标越界，2=结果越界）。列批处理入口任何异常返回 -1。

use cranelift_codegen::ir::{
    condcodes::IntCC, types, Block, Endianness, InstBuilder, MemFlags, Value,
};
use cranelift_frontend::FunctionBuilder;

use super::super::{CompiledCondition, CompiledStepToward, Operand};
use crate::definition::{ConstValue, ValueType};

/// 列批处理入口支持的最大字段槽位数，覆盖 Code 与生成代码的定长约束。
pub(super) const MAX_BATCH_SLOTS: usize = 16;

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

#[derive(Clone, Copy)]
enum SlotSource<'a> {
    Direct {
        slots_ptr: Value,
    },
    Columns {
        columns: &'a [(Value, Value)],
        row: Value,
    },
}

#[derive(Clone, Copy)]
enum ActionOutput {
    Scalar {
        outputs_ptr: Value,
    },
    Batch {
        outputs_ptr: Value,
        base_offset: Value,
    },
}

fn column_mem_flags() -> MemFlags {
    MemFlags::new().with_endianness(Endianness::Little)
}

fn load_slot(
    builder: &mut FunctionBuilder<'_>,
    source: SlotSource<'_>,
    rule: &super::super::PrecompiledRule,
    index: usize,
) -> Option<Value> {
    let slot = rule.slots.get(index)?;
    let boolean = slot.address.value_type == ValueType::Bool;
    match source {
        SlotSource::Direct { slots_ptr } => {
            let offset = offset(index)?;
            Some(
                builder
                    .ins()
                    .load(types::I32, MemFlags::new(), slots_ptr, offset),
            )
        }
        SlotSource::Columns { columns, row } => {
            let &(base, stride) = columns.get(index)?;
            let displacement = builder.ins().imul(stride, row);
            let address = builder.ins().iadd(base, displacement);
            if boolean {
                let raw = builder
                    .ins()
                    .load(types::I8, column_mem_flags(), address, 0);
                let value = builder.ins().uextend(types::I32, raw);
                let one = builder.ins().iconst(types::I32, 1);
                let invalid = builder.ins().icmp(IntCC::UnsignedGreaterThan, value, one);
                let failure = builder.create_block();
                let proceed = builder.create_block();
                builder.ins().brif(invalid, failure, &[], proceed, &[]);
                builder.switch_to_block(failure);
                let error = builder.ins().iconst(types::I64, -1);
                builder.ins().return_(&[error]);
                builder.switch_to_block(proceed);
                Some(value)
            } else {
                Some(
                    builder
                        .ins()
                        .load(types::I32, column_mem_flags(), address, 0),
                )
            }
        }
    }
}

fn lower_operand(
    builder: &mut FunctionBuilder<'_>,
    operand: Operand,
    source: SlotSource<'_>,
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
            load_slot(builder, source, rule, index)
        }
    }
}

fn lower_condition(
    builder: &mut FunctionBuilder<'_>,
    condition: &CompiledCondition,
    source: SlotSource<'_>,
    rule: &super::super::PrecompiledRule,
) -> Option<Value> {
    let (kind, left, right) = match condition {
        CompiledCondition::Eq { left, right } => (IntCC::Equal, *left, *right),
        CompiledCondition::Lt { left, right } => (IntCC::SignedLessThan, *left, *right),
        CompiledCondition::Lte { left, right } => (IntCC::SignedLessThanOrEqual, *left, *right),
    };
    let left = lower_operand(builder, left, source, rule)?;
    let right = lower_operand(builder, right, source, rule)?;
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
    output: ActionOutput,
    action_index: usize,
    kind: i32,
) -> Option<Block> {
    let error_block = builder.create_block();
    let continue_block = builder.create_block();
    builder
        .ins()
        .brif(error, error_block, &[], continue_block, &[]);
    builder.switch_to_block(error_block);
    match output {
        ActionOutput::Scalar { outputs_ptr } => {
            let output_offset = offset(action_index)?;
            builder
                .ins()
                .store(MemFlags::new(), value, outputs_ptr, output_offset);
            let base = i32::try_from(action_index)
                .ok()?
                .checked_mul(3)?
                .checked_add(2)?;
            let code = base.checked_add(kind)?;
            let code = builder.ins().iconst(types::I32, i64::from(code));
            builder.ins().return_(&[code]);
        }
        ActionOutput::Batch { .. } => {
            let code = builder.ins().iconst(types::I64, -1);
            builder.ins().return_(&[code]);
        }
    }
    Some(continue_block)
}

fn store_action_output(
    builder: &mut FunctionBuilder<'_>,
    output: ActionOutput,
    action_index: usize,
    value: Value,
) -> Option<()> {
    match output {
        ActionOutput::Scalar { outputs_ptr } => {
            let output_offset = offset(action_index)?;
            builder
                .ins()
                .store(MemFlags::new(), value, outputs_ptr, output_offset);
        }
        ActionOutput::Batch {
            outputs_ptr,
            base_offset,
        } => {
            let index_offset = i32::try_from(action_index.checked_mul(4)?).ok()?;
            let index_value = builder.ins().iconst(types::I64, i64::from(index_offset));
            let offset = builder.ins().iadd(base_offset, index_value);
            let address = builder.ins().iadd(outputs_ptr, offset);
            builder.ins().store(column_mem_flags(), value, address, 0);
        }
    }
    Some(())
}

fn lower_action(
    builder: &mut FunctionBuilder<'_>,
    action: &CompiledStepToward,
    action_index: usize,
    source: SlotSource<'_>,
    output: ActionOutput,
    rule: &super::super::PrecompiledRule,
) -> Option<()> {
    let current32 = load_slot(builder, source, rule, action.write_slot)?;
    let target32 = lower_operand(builder, action.target, source, rule)?;
    let step32 = lower_operand(builder, action.step, source, rule)?;

    let current = builder.ins().sextend(types::I64, current32);
    let target = builder.ins().sextend(types::I64, target32);
    let step = builder.ins().sextend(types::I64, step32);

    let zero = builder.ins().iconst(types::I64, 0);
    let step_error = builder.ins().icmp(IntCC::SignedLessThanOrEqual, step, zero);
    let next_block = branch_on_error(builder, step_error, step32, output, action_index, 0)?;
    builder.switch_to_block(next_block);

    if let Some(target_error) = range_error(builder, target, action.min, action.max) {
        let next_block = branch_on_error(builder, target_error, target32, output, action_index, 1)?;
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
        let next_block = branch_on_error(builder, next_error, next32, output, action_index, 2)?;
        builder.switch_to_block(next_block);
    }

    store_action_output(builder, output, action_index, next32)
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
    let source = SlotSource::Direct { slots_ptr };
    let action_output = ActionOutput::Scalar { outputs_ptr };

    let mut matched = builder.ins().iconst(types::I8, 1);
    for condition in &rule.conditions {
        let condition = lower_condition(builder, condition, source, rule)?;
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
        lower_action(builder, action, index, source, action_output, rule)?;
    }
    builder.ins().jump(success_block, &[]);

    builder.switch_to_block(success_block);
    let success = builder.ins().iconst(types::I32, 1);
    builder.ins().return_(&[success]);

    builder.seal_all_blocks();
    Some(())
}

pub(super) fn lower_batch(
    builder: &mut cranelift_frontend::FunctionBuilder<'_>,
    rule: &super::super::PrecompiledRule,
) -> Option<()> {
    validate(rule)?;
    if rule.slots.len() > MAX_BATCH_SLOTS || rule.actions.len() != 1 {
        return None;
    }

    let signature = &builder.func.stencil.signature;
    if signature.params.len() != 6
        || signature.returns.len() != 1
        || signature.params[0].value_type != types::I64
        || signature.params[1].value_type != types::I64
        || signature.params[2].value_type != types::I64
        || signature.params[3].value_type != types::I32
        || signature.params[4].value_type != types::I64
        || signature.params[5].value_type != types::I64
        || signature.returns[0].value_type != types::I64
    {
        return None;
    }

    let entry = builder.create_block();
    builder.append_block_params_for_function_params(entry);
    builder.switch_to_block(entry);
    let (bases, strides, rows, fire, selected, outputs) = {
        let params = builder.block_params(entry);
        (
            params[0], params[1], params[2], params[3], params[4], params[5],
        )
    };

    // 列地址与行宽在整个表内不变，显式移出机器码内层循环。
    let mut columns = Vec::with_capacity(rule.slots.len());
    for index in 0..rule.slots.len() {
        let offset = i32::try_from(index.checked_mul(8)?).ok()?;
        let base = builder
            .ins()
            .load(types::I64, MemFlags::new(), bases, offset);
        let stride = builder
            .ins()
            .load(types::I64, MemFlags::new(), strides, offset);
        columns.push((base, stride));
    }
    let header = builder.create_block();
    builder.append_block_param(header, types::I64);
    builder.append_block_param(header, types::I64);
    let body = builder.create_block();
    builder.append_block_param(body, types::I64);
    builder.append_block_param(body, types::I64);
    let done = builder.create_block();
    builder.append_block_param(done, types::I64);

    let zero = builder.ins().iconst(types::I64, 0);
    builder.ins().jump(header, &[zero.into(), zero.into()]);

    builder.switch_to_block(header);
    let (row, count) = {
        let params = builder.block_params(header);
        (params[0], params[1])
    };
    let active = builder.ins().icmp(IntCC::UnsignedLessThan, row, rows);
    builder.ins().brif(
        active,
        body,
        &[row.into(), count.into()],
        done,
        &[count.into()],
    );

    builder.switch_to_block(body);
    let (row, count) = {
        let params = builder.block_params(body);
        (params[0], params[1])
    };
    let source = SlotSource::Columns {
        columns: &columns,
        row,
    };

    let mut matched = builder.ins().iconst(types::I8, 1);
    for condition in &rule.conditions {
        let condition = lower_condition(builder, condition, source, rule)?;
        matched = builder.ins().band(matched, condition);
    }

    let matched_block = builder.create_block();
    let mismatch_block = builder.create_block();
    builder
        .ins()
        .brif(matched, matched_block, &[], mismatch_block, &[]);

    builder.switch_to_block(mismatch_block);
    let one = builder.ins().iconst(types::I64, 1);
    let next_row = builder.ins().iadd(row, one);
    builder.ins().jump(header, &[next_row.into(), count.into()]);

    builder.switch_to_block(matched_block);
    let fire_zero = builder.ins().iconst(types::I32, 0);
    let should_fire = builder.ins().icmp(IntCC::NotEqual, fire, fire_zero);
    let actions_block = builder.create_block();
    let commit_block = builder.create_block();
    builder
        .ins()
        .brif(should_fire, actions_block, &[], commit_block, &[]);

    builder.switch_to_block(actions_block);
    let output_stride = i64::try_from(rule.actions.len().checked_mul(4)?).ok()?;
    let output_stride = builder.ins().iconst(types::I64, output_stride);
    let base_offset = builder.ins().imul(count, output_stride);
    let action_output = ActionOutput::Batch {
        outputs_ptr: outputs,
        base_offset,
    };
    for (index, action) in rule.actions.iter().enumerate() {
        lower_action(builder, action, index, source, action_output, rule)?;
    }
    builder.ins().jump(commit_block, &[]);

    builder.switch_to_block(commit_block);
    let selected_scale = builder.ins().iconst(types::I64, 4);
    let selected_offset = builder.ins().imul(count, selected_scale);
    let selected_address = builder.ins().iadd(selected, selected_offset);
    let row32 = builder.ins().ireduce(types::I32, row);
    builder
        .ins()
        .store(MemFlags::new(), row32, selected_address, 0);
    let one = builder.ins().iconst(types::I64, 1);
    let next_count = builder.ins().iadd(count, one);
    let next_row = builder.ins().iadd(row, one);
    builder
        .ins()
        .jump(header, &[next_row.into(), next_count.into()]);

    builder.switch_to_block(done);
    let result = {
        let params = builder.block_params(done);
        params[0]
    };
    builder.ins().return_(&[result]);

    builder.seal_all_blocks();
    Some(())
}
