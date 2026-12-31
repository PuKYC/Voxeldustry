//! 通过 API4 包集合装配新版生存宿主（RFC §7.4 / M9）。
//!
//! 可信 `engine` 身份包与 `core` 生存包的清单、声明，以及规则和视图的原始
//! API4 JSONC 文本全部内嵌在 game-core 生产源码中；普通目录只作为不可信包经
//! [`PackageSet`] 读取，不能冒充 `core` / `engine`。宿主原生授权与规则能力固定
//! 来自 [`host_authorization`] 与 [`survival_capabilities`]，仅允许预定的 core
//! 请求，不向调用方开放能力覆写入口。

use std::path::PathBuf;

use game_engine::definition::rules::HostCapabilityError;
use game_engine::definition::{DeclarationFile, NativeRegistrationError};
use game_engine::modding::{FrozenPackageSet, PackageSet, PackageSourceError, TrustedPackage};
use game_engine::simulation::Budget;

use super::host::{
    survival_capabilities, CompiledSurvivalHost, CORE_RULES_MANIFEST, CORE_RULES_PATH,
    CORE_SURVIVAL_RULES,
};
use super::native::{core_declaration_file, core_view_file, host_authorization};

/// 生产内嵌 `engine` 身份包清单原文。
pub const EMBEDDED_ENGINE_MANIFEST: &str = include_str!("engine/mod.json");
/// 生产内嵌 `engine` 身份声明原文。
pub const EMBEDDED_ENGINE_IDENTITY: &str = include_str!("engine/data/identity.jsonc");
/// 内嵌 `engine` 包的诊断来源标签。
pub const EMBEDDED_ENGINE_SOURCE: &str = "embedded/engine/mod.json";
/// 内嵌 `core` 生存包的诊断来源标签。
pub const EMBEDDED_CORE_SOURCE: &str = "embedded/core/mod.json";

/// 内嵌 `engine` 身份包内声明文件路径。
pub const EMBEDDED_ENGINE_IDENTITY_PATH: &str = "data/identity.jsonc";

/// 构造宿主可信内嵌 `engine` 身份包。
#[must_use]
pub fn embedded_engine_package() -> TrustedPackage {
    TrustedPackage::engine(EMBEDDED_ENGINE_SOURCE, EMBEDDED_ENGINE_MANIFEST)
        .with_file(EMBEDDED_ENGINE_IDENTITY_PATH, EMBEDDED_ENGINE_IDENTITY)
}

/// 构造宿主可信内嵌 `core` 生存包（现有声明与内嵌规则）。
#[must_use]
pub fn embedded_core_package() -> TrustedPackage {
    let declaration = core_declaration_file();
    let rules = DeclarationFile::new("core", CORE_RULES_PATH, CORE_SURVIVAL_RULES);
    let view = core_view_file();
    TrustedPackage::core(EMBEDDED_CORE_SOURCE, CORE_RULES_MANIFEST)
        .with_file(declaration.file, declaration.source)
        .with_file(rules.file, rules.source)
        .with_file(view.file, view.source)
}

/// 本次装配固定注入的两个宿主可信包：内嵌 `engine` 与内嵌 `core`。
#[must_use]
pub fn trusted_survival_packages() -> [TrustedPackage; 2] {
    [embedded_engine_package(), embedded_core_package()]
}

/// 通过 [`PackageSet`] 加载内嵌可信 `engine` / `core` 与普通包目录。
///
/// 普通目录永远按不可信来源读取；包含 `core` / `engine` 清单、符号链接、越界
/// 路径或非法文件等错误由 `PackageSet` 统一拒绝。
pub fn load_survival_packages(
    directories: &[PathBuf],
) -> Result<PackageSet, SurvivalPackagesError> {
    PackageSet::load(directories, &trusted_survival_packages())
        .map_err(SurvivalPackagesError::Source)
}

/// 用固定宿主授权与预定 core 能力冻结已加载的 [`PackageSet`]。
///
/// 仅供本模块内部在注入可信 `engine` / `core` 后调用，不对外暴露未检查
/// `core` 是否存在的半个装配入口。授权始终来自 [`host_authorization`] 与
/// [`survival_capabilities`]：只允许 `core:starvation` / `core:death` 的预定
/// 宿主请求，普通包不能越权调用或冒充。
fn compile_survival_package_set(
    set: &PackageSet,
    budget: Budget,
) -> Result<CompiledSurvivalHost, SurvivalPackagesError> {
    let host = host_authorization()?;
    let capabilities = survival_capabilities()?;
    let simulation = set.compile_simulation(&host, &capabilities)?;
    Ok(CompiledSurvivalHost::new(simulation, budget).with_frozen_packages(set.frozen()))
}

/// 从存档冻结的 API4 包集合重新校验、解析依赖并冻结生存宿主。
///
/// 不读取当前内容包目录；所有文件只作为内存数据经同一 API4 预检与编译器处理。
/// 存档声称可信的 `engine` / `core` 必须与宿主内嵌的原生 API4 包逐项一致，
/// 缺少可信包或定义不匹配时明确拒绝。
pub fn compile_survival_from_frozen(
    frozen: &FrozenPackageSet,
    budget: Budget,
) -> Result<CompiledSurvivalHost, SurvivalPackagesError> {
    let set = PackageSet::load_frozen(frozen, &trusted_survival_packages())
        .map_err(SurvivalPackagesError::Source)?;
    if !set.preflight().trusted_engine_present() || !set.preflight().trusted_core_present() {
        return Err(SurvivalPackagesError::Source(
            PackageSourceError::SourceMismatch {
                package: "frozen".to_string(),
                message: "冻结定义缺少宿主可信 engine/core 包".to_string(),
            },
        ));
    }
    compile_survival_package_set(&set, budget)
}

/// 包装配、宿主授权注册或冻结失败。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SurvivalPackagesError {
    /// 宿主原生组件注册失败。
    Native(NativeRegistrationError),
    /// 预定宿主请求能力注册失败。
    Capability(HostCapabilityError),
    /// 包来源读取、预检或冻结失败（含普通包冒充核心、越权规则）。
    Source(PackageSourceError),
}

impl std::fmt::Display for SurvivalPackagesError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Native(error) => write!(formatter, "宿主原生注册失败：{error}"),
            Self::Capability(error) => write!(formatter, "宿主请求能力注册失败：{error}"),
            Self::Source(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for SurvivalPackagesError {}

impl From<NativeRegistrationError> for SurvivalPackagesError {
    fn from(error: NativeRegistrationError) -> Self {
        Self::Native(error)
    }
}

impl From<HostCapabilityError> for SurvivalPackagesError {
    fn from(error: HostCapabilityError) -> Self {
        Self::Capability(error)
    }
}

impl From<PackageSourceError> for SurvivalPackagesError {
    fn from(error: PackageSourceError) -> Self {
        Self::Source(error)
    }
}

impl CompiledSurvivalHost {
    /// 从内嵌可信 `engine` / `core` 与普通包目录装配新版生存宿主。
    ///
    /// 使用 [`load_survival_packages`] 的同一条 `PackageSet` 冻结路径，保留内嵌
    /// 原生 API4 生存规则、稳定身份绑定与固定宿主授权。
    pub fn from_packages(
        directories: &[PathBuf],
        budget: Budget,
    ) -> Result<Self, SurvivalPackagesError> {
        let set = load_survival_packages(directories)?;
        compile_survival_package_set(&set, budget)
    }
}
