//! 本模块是机器码 ABI 边界。函数无外部符号，只访问两个经长度检查的独立数组。
use super::{lower, PrecompiledRule};
use cranelift_codegen::ir::{types, AbiParam};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{default_libcall_names, Module};
use std::sync::Mutex;

type Entry = unsafe extern "C" fn(*const i32, i32, *mut i32) -> i32;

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
    inputs: usize,
    outputs: usize,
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
        module.finalize_definitions().ok()?;
        let address = module.get_finalized_function(id);
        // SAFETY: 以上签名使用宿主 C 调用约定，参数和返回值与 Entry 一致。
        // 仅在完成重定位并成功设置可执行权限后获取入口，allocation 持有代码页。
        let entry = unsafe { std::mem::transmute::<*const u8, Entry>(address) };
        Some(Self {
            _allocation: allocation,
            entry,
            inputs: rule.slots.len(),
            outputs: rule.actions.len(),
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
}
