//! 可信 core JSONC 生存规则与新版宿主资源（RFC §7.4 / M4）。

use bevy::prelude::Resource;
use game_engine::definition::rules::{
    HostCapabilityError, HostRequestArgument, HostRequestCapability, HostRequestShape,
};
use game_engine::definition::{
    CompiledSimulation, DeclarationFile, Diagnostic, NativeRegistrationError, RuleCapabilities,
    RulePhase,
};
use game_engine::modding::{preflight_api4, Api4Error, FrozenPackageSet, ManifestInput};
use game_engine::simulation::{Budget, HostRequestRecord};

use super::native::{core_declaration_file, core_view_file, host_authorization};

/// 饥饿伤害规则 ID（可信 core 包）。
pub const STARVATION_RULE_ID: &str = "core:starvation";
/// 死亡请求规则 ID（可信 core 包）。
pub const DEATH_RULE_ID: &str = "core:death";
/// 宿主请求：造成伤害（非保留 gameplay 操作名）。
pub const GAMEPLAY_DAMAGE_OP: &str = "gameplay:damage";
/// 宿主请求：请求死亡（非保留 gameplay 操作名）。
pub const GAMEPLAY_DEATH_OP: &str = "gameplay:request_death";
/// 当前宿主请求语义版本。
pub const HOST_REQUEST_VERSION: u32 = 1;

/// 可信 core 包内规则文件路径。
pub const CORE_RULES_PATH: &str = "rules/survival.jsonc";
/// 可信 core 规则 JSONC 原文。
pub const CORE_SURVIVAL_RULES: &str = include_str!("rules/survival.jsonc");
/// 含声明、规则与视图的可信 core 清单。
pub const CORE_RULES_MANIFEST: &str = r#"{"id":"core","version":1,"engine_api":4,"declarations":["data/survival.jsonc"],"rules":["rules/survival.jsonc"],"views":["views/survival.jsonc"]}"#;

/// 生存模拟编译错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SurvivalCompileError {
    /// 清单预检失败。
    Preflight(Api4Error),
    /// 宿主原生注册失败。
    Native(NativeRegistrationError),
    /// 宿主请求能力注册失败。
    Capability(HostCapabilityError),
    /// 旧生存定义无法可靠转换为可信 API4 输入。
    Convert(Diagnostic),
    /// 声明/规则/视图编译失败。
    Compile(Diagnostic),
}

impl std::fmt::Display for SurvivalCompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Preflight(error) => write!(f, "{error}"),
            Self::Native(error) => write!(f, "{error}"),
            Self::Capability(error) => write!(f, "{error}"),
            Self::Convert(error) => write!(f, "{error}"),
            Self::Compile(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for SurvivalCompileError {}

impl From<Api4Error> for SurvivalCompileError {
    fn from(error: Api4Error) -> Self {
        Self::Preflight(error)
    }
}

impl From<NativeRegistrationError> for SurvivalCompileError {
    fn from(error: NativeRegistrationError) -> Self {
        Self::Native(error)
    }
}

impl From<HostCapabilityError> for SurvivalCompileError {
    fn from(error: HostCapabilityError) -> Self {
        Self::Capability(error)
    }
}

impl From<Diagnostic> for SurvivalCompileError {
    fn from(error: Diagnostic) -> Self {
        Self::Compile(error)
    }
}

/// 可信 core 规则清单输入；普通 `ManifestInput::new` 不能伪造。
#[must_use]
pub fn trusted_core_rules_manifest() -> ManifestInput {
    ManifestInput::trusted_core("core/mod.json", CORE_RULES_MANIFEST)
}

/// 注册宿主显式授权的生存规则能力（core 规则 ID + 非保留 gameplay 操作名）。
pub fn survival_capabilities() -> Result<RuleCapabilities, HostCapabilityError> {
    let mut capabilities = RuleCapabilities::with_core_ops();
    capabilities.enable_reaction();
    capabilities.register_host_request(HostRequestCapability::new(
        GAMEPLAY_DAMAGE_OP,
        HOST_REQUEST_VERSION,
        STARVATION_RULE_ID,
        [RulePhase::EngineSimulate],
        HostRequestShape::PositiveI32Amount,
    ))?;
    capabilities.register_host_request(HostRequestCapability::new(
        GAMEPLAY_DEATH_OP,
        HOST_REQUEST_VERSION,
        DEATH_RULE_ID,
        [RulePhase::EngineReaction],
        HostRequestShape::NoArgs,
    ))?;
    Ok(capabilities)
}

fn compile_trusted_core(
    declarations: &[DeclarationFile],
    rules: &[DeclarationFile],
) -> Result<CompiledSimulation, SurvivalCompileError> {
    let preflight = preflight_api4(&[trusted_core_rules_manifest()])?;
    let host = host_authorization()?;
    let capabilities = survival_capabilities()?;
    let views = [core_view_file()];
    Ok(preflight.compile_simulation(declarations, rules, &views, &host, &capabilities)?)
}

/// 编译可信 core 生存声明与饥饿/死亡规则。
pub fn compile_survival_simulation() -> Result<CompiledSimulation, SurvivalCompileError> {
    let declarations = [core_declaration_file()];
    let rules = [DeclarationFile::new(
        "core",
        CORE_RULES_PATH,
        CORE_SURVIVAL_RULES,
    )];
    compile_trusted_core(&declarations, &rules)
}

/// 显式选择新版生存模拟宿主；插入后再安装 `DeathPlugin`，旧规则执行器将不安装。
#[derive(Resource, Clone, Debug)]
pub struct CompiledSurvivalHost {
    simulation: CompiledSimulation,
    budget: Budget,
    frozen_packages: Option<FrozenPackageSet>,
}

impl CompiledSurvivalHost {
    /// 使用给定冻结模拟和预算构造宿主选择资源。
    #[must_use]
    pub fn new(simulation: CompiledSimulation, budget: Budget) -> Self {
        Self {
            simulation,
            budget,
            frozen_packages: None,
        }
    }

    /// 附加可随存档冻结的完整 API4 包定义。
    #[must_use]
    pub fn with_frozen_packages(mut self, packages: FrozenPackageSet) -> Self {
        self.frozen_packages = Some(packages);
        self
    }

    /// 本次装配使用的完整冻结包定义（仅由包编译入口提供）。
    #[must_use]
    pub fn frozen_packages(&self) -> Option<&FrozenPackageSet> {
        self.frozen_packages.as_ref()
    }

    /// 从内嵌可信 core 声明与 JSONC 规则构造宿主选择资源。
    pub fn builtin() -> Result<Self, SurvivalCompileError> {
        Ok(Self::new(compile_survival_simulation()?, Budget::default()))
    }

    /// 装配时把已解析/打补丁的旧生存定义转换为可信 API4 输入并冻结。
    ///
    /// 只读取 [`crate::rules::PreparedRules`] 的最终程序，不安装旧执行器或迁移旧档；
    /// 无法可靠表达的额外/非法规则会以诊断拒绝。
    pub fn from_prepared(
        prepared: &crate::rules::PreparedRules,
        budget: Budget,
    ) -> Result<Self, SurvivalCompileError> {
        let converted =
            super::convert::convert_prepared(prepared).map_err(SurvivalCompileError::Convert)?;
        let simulation = compile_trusted_core(&converted.declarations, &converted.rules)?;
        Ok(Self::new(simulation, budget))
    }

    /// 冻结模拟。
    #[must_use]
    pub fn simulation(&self) -> &CompiledSimulation {
        &self.simulation
    }

    /// 固定步执行预算。
    #[must_use]
    pub fn budget(&self) -> Budget {
        self.budget
    }
}

/// 从新版阶段输出中校验并提取饥饿伤害请求。
pub(crate) fn damage_request(record: &HostRequestRecord) -> Option<(u64, i32)> {
    if record.stable_id == 0
        || record.op != GAMEPLAY_DAMAGE_OP
        || record.version != HOST_REQUEST_VERSION
        || record.rule_id != STARVATION_RULE_ID
        || record.phase != RulePhase::EngineSimulate
    {
        return None;
    }
    match record.argument {
        HostRequestArgument::PositiveI32(amount) if amount > 0 => Some((record.stable_id, amount)),
        _ => None,
    }
}

/// 从新版阶段输出中校验并提取死亡请求稳定 ID。
pub(crate) fn death_request(record: &HostRequestRecord) -> Option<u64> {
    if record.stable_id == 0
        || record.op != GAMEPLAY_DEATH_OP
        || record.version != HOST_REQUEST_VERSION
        || record.rule_id != DEATH_RULE_ID
        || record.phase != RulePhase::EngineReaction
        || !matches!(record.argument, HostRequestArgument::None)
    {
        return None;
    }
    Some(record.stable_id)
}
