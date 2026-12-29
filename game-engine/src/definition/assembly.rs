//! API4 模拟装配入口：把声明、规则与视图冻结成一个整体。

mod identity;

use super::native::NativeHostRegistry;
use super::rules::{CompiledRules, RuleCapabilities};
use super::views::FrozenViews;
use super::{DeclarationFile, Diagnostic, FrozenDefinition, HostAuthorization};
use crate::modding::Api4Preflight;

/// 已通过三类文件严格校验的冻结模拟输入，供 M2 安装。
///
/// 字段私有且没有可变/拆换访问器；只能通过
/// [`Api4Preflight::compile_simulation`] 获得。
#[derive(Clone, Debug)]
pub struct CompiledSimulation {
    definition: FrozenDefinition,
    rules: CompiledRules,
    views: FrozenViews,
    native_registry: NativeHostRegistry,
}

impl CompiledSimulation {
    /// 冻结声明定义。
    #[must_use]
    pub fn definition(&self) -> &FrozenDefinition {
        &self.definition
    }

    /// 冻结规则计划。
    #[must_use]
    pub fn rules(&self) -> &CompiledRules {
        &self.rules
    }

    /// 冻结字段视图。
    #[must_use]
    pub fn views(&self) -> &FrozenViews {
        &self.views
    }

    /// 供安装阶段按目标 World 绑定的宿主原生访问器注册表。
    ///
    /// 只保留定义实际绑定的原生组件和已导出字段；函数指针与 `ComponentId` 均不
    /// 进入 `FrozenDefinition`、规范身份或存档。
    #[must_use]
    pub fn native_registry(&self) -> &NativeHostRegistry {
        &self.native_registry
    }

    /// 供 M3 快照对比的模拟定义规范身份字节（版本化、确定性、无歧义）。
    ///
    /// 不包含视图、受众、来源文件路径、注释、`World` 句柄或物理布局。
    #[must_use]
    pub fn simulation_identity_bytes(&self) -> Vec<u8> {
        identity::encode(&self.definition, &self.rules)
    }
}

impl Api4Preflight {
    /// 唯一高层装配入口：依次严格校验声明、规则、视图文件并冻结。
    pub fn compile_simulation(
        &self,
        declarations: &[DeclarationFile],
        rules: &[DeclarationFile],
        views: &[DeclarationFile],
        host: &HostAuthorization,
        capabilities: &RuleCapabilities,
    ) -> Result<CompiledSimulation, Diagnostic> {
        let definition = self.compile_declarations(declarations, host)?;
        let compiled_rules = self.compile_rules(&definition, rules, capabilities)?;
        let compiled_views = self.compile_views(&definition, views)?;
        let native_registry = host.native_registry().restrict_to_definition(&definition);
        Ok(CompiledSimulation {
            definition,
            rules: compiled_rules,
            views: compiled_views,
            native_registry,
        })
    }
}
