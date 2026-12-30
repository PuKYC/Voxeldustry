//! 本模块是机器码 ABI 边界。函数无外部符号，只访问经长度检查的独立数组。
use super::{lower, PrecompiledRule};
use crate::definition::ValueType;
use cranelift_codegen::ir::{types, AbiParam};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{default_libcall_names, FuncId, Module};
use std::sync::Mutex;

type Entry = unsafe extern "C" fn(*const i32, i32, *mut i32) -> i32;
type BatchEntry =
    unsafe extern "C" fn(*const *const u8, *const usize, usize, i32, *mut u32, *mut i32) -> i64;

// JITModule 为 Send，但其链接器状态不可共享。发布后不再调用链接器，执行时无需锁。
struct Allocation(Mutex<Option<JITModule>>);

impl Drop for Allocation {
    fn drop(&mut self) {
        if let Some(module) = self.0.get_mut().unwrap_or_else(|e| e.into_inner()).take() {
            // SAFETY: 入口从不外泄，invoke 借用 Code。析构时没有并发调用，失败路径亦同。
            unsafe { module.free_memory() };
        }
    }
}

pub(super) struct Code {
    _allocation: Allocation,
    entry: Entry,
    batch_entry: Option<BatchEntry>,
    inputs: usize,
    outputs: usize,
    slot_boolean: [bool; lower::MAX_BATCH_SLOTS],
}

fn define_batch(module: &mut JITModule, rule: &PrecompiledRule) -> Option<FuncId> {
    // 列批处理 ABI 只在 little-endian x86_64/aarch64 上启用。
    if !cfg!(target_endian = "little") {
        return None;
    }
    let ptr = module.target_config().pointer_type();
    if ptr != types::I64 {
        return None;
    }
    let mut ctx = module.make_context();
    ctx.func
        .signature
        .params
        .extend([ptr, ptr, ptr, types::I32, ptr, ptr].map(AbiParam::new));
    ctx.func.signature.returns.push(AbiParam::new(types::I64));
    let id = module
        .declare_anonymous_function(&ctx.func.signature)
        .ok()?;
    let mut frontend = FunctionBuilderContext::new();
    let mut function = FunctionBuilder::new(&mut ctx.func, &mut frontend);
    lower::lower_batch(&mut function, rule)?;
    function.finalize();
    module.define_function(id, &mut ctx).ok()?;
    Some(id)
}

impl Code {
    pub(super) fn compile(rule: &PrecompiledRule) -> Option<Self> {
        // 后端可能在探测宿主 ISA 时 panic。安装期间失败仅影响本规则。
        std::panic::catch_unwind(|| Self::build(rule))
            .ok()
            .flatten()
    }

    fn build(rule: &PrecompiledRule) -> Option<Self> {
        let builder =
            JITBuilder::with_flags(&[("opt_level", "speed")], default_libcall_names()).ok()?;
        let mut allocation = Allocation(Mutex::new(Some(JITModule::new(builder))));
        let module = allocation.0.get_mut().ok()?.as_mut()?;
        let mut ctx = module.make_context();
        let ptr = module.target_config().pointer_type();
        if ptr != types::I64 {
            return None;
        }
        ctx.func
            .signature
            .params
            .extend([ptr, types::I32, ptr].map(AbiParam::new));
        ctx.func.signature.returns.push(AbiParam::new(types::I32));
        let id = module
            .declare_anonymous_function(&ctx.func.signature)
            .ok()?;
        let mut frontend = FunctionBuilderContext::new();
        let mut function = FunctionBuilder::new(&mut ctx.func, &mut frontend);
        lower::lower(&mut function, rule)?;
        function.finalize();
        module.define_function(id, &mut ctx).ok()?;
        let batch_id = if rule.slots.len() <= lower::MAX_BATCH_SLOTS && rule.actions.len() == 1 {
            define_batch(module, rule)
        } else {
            None
        };
        module.finalize_definitions().ok()?;
        let address = module.get_finalized_function(id);
        // SAFETY: 以上签名使用宿主 C 调用约定，参数和返回值与 Entry 一致。
        // 仅在完成重定位并成功设置可执行权限后获取入口，allocation 持有代码页。
        let entry = unsafe { std::mem::transmute::<*const u8, Entry>(address) };
        let batch_entry = batch_id.map(|id| {
            let address = module.get_finalized_function(id);
            // SAFETY: define_batch 使用宿主 C 调用约定构造六参数、i64 返回值签名，
            // 已重定位并设置可执行权限，allocation 持有全部代码页。
            unsafe { std::mem::transmute::<*const u8, BatchEntry>(address) }
        });
        let mut slot_boolean = [false; lower::MAX_BATCH_SLOTS];
        for (slot_boolean, slot) in slot_boolean.iter_mut().zip(rule.slots.iter()) {
            *slot_boolean = slot.address.value_type == ValueType::Bool;
        }
        Some(Self {
            _allocation: allocation,
            entry,
            batch_entry,
            inputs: rule.slots.len(),
            outputs: rule.actions.len(),
            slot_boolean,
        })
    }

    pub(super) fn invoke(&self, inputs: &[i32], fire: bool, outputs: &mut [i32]) -> i32 {
        if inputs.len() != self.inputs || outputs.len() != self.outputs {
            return 2;
        }
        // SAFETY: lower 只生成编译期确定的槽位偏移；两切片无别名、长度符合本入口，
        // 不向机器码提供 World、组件指针或回调。调用期间 self 保证代码页有效。
        unsafe { (self.entry)(inputs.as_ptr(), i32::from(fire), outputs.as_mut_ptr()) }
    }

    pub(super) fn batch(
        &self,
        fields: &[crate::dynamic::ColumnField<'_>],
        rows: usize,
        fire: bool,
        selected: &mut [u32],
        outputs: &mut [i32],
    ) -> Option<usize> {
        let entry = self.batch_entry?;
        if fields.len() != self.inputs || self.inputs > lower::MAX_BATCH_SLOTS {
            return None;
        }
        if rows > u32::MAX as usize || self.outputs != 1 {
            return None;
        }
        if selected.len() < rows || (fire && outputs.len() < rows.checked_mul(self.outputs)?) {
            return None;
        }

        let mut bases = [std::ptr::null::<u8>(); lower::MAX_BATCH_SLOTS];
        let mut strides = [0usize; lower::MAX_BATCH_SLOTS];
        for (index, field) in fields.iter().enumerate() {
            if field.boolean != self.slot_boolean[index] {
                return None;
            }
            let width = if field.boolean { 1usize } else { 4usize };
            if field.stride < width || field.bytes.len() < width {
                return None;
            }
            if rows != 0 {
                let last = (rows - 1).checked_mul(field.stride)?.checked_add(width)?;
                if last > field.bytes.len() {
                    return None;
                }
            }
            bases[index] = field.bytes.as_ptr();
            strides[index] = field.stride;
        }

        // SAFETY:
        // - entry 由同一编译期规则生成，六参数签名与 BatchEntry 一致，调用期间 self
        //   持有代码页且无并发链接/释放；
        // - bases/strides 为栈上定长数组，前 fields.len() 项已按槽位顺序初始化，生成代码
        //   只索引 < self.inputs 的槽位；字段切片对覆盖的末行元素长度为 checked 校验，
        //   行步长不小于字段宽度，因此每次 bases[slot]+stride[slot]*row 均落在 bytes 内；
        // - bool 字段由机器码校验 u8 仍为 0/1，i32 按小端非对齐读取；任一异常立即返回 -1；
        // - selected 至少有 rows 个 u32，fire 为假时生成代码不访问 outputs，
        //   否则 outputs 至少有 rows*actions 个 i32，生成代码按命中
        //   序号写入且在越界前返回 -1；两可变切片与只读 fields 不重叠；
        // - 只借出经授权的只读列地址，不提供 World、可写 ECS 指针或回调。
        let result = unsafe {
            (entry)(
                bases.as_ptr(),
                strides.as_ptr(),
                rows,
                i32::from(fire),
                selected.as_mut_ptr(),
                outputs.as_mut_ptr(),
            )
        };
        if result < 0 {
            return None;
        }
        let count = usize::try_from(result).ok()?;
        if count > rows || count > selected.len() {
            return None;
        }
        if fire {
            let produced = count.checked_mul(self.outputs)?;
            if produced > outputs.len() {
                return None;
            }
        }
        Some(count)
    }
}
