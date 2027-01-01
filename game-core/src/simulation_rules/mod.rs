//! 新版模拟规则独立模块（RFC §7.4 / M4）。
//!
//! 提供 `ExactHealth` / `Hunger` 的只读绑定、宿主原生字段注册与可信 `core`
//! 原生 API4 声明/规则/视图，并在装配时直接经 `compile_simulation` 冻结，
//! 交由新版宿主安装；不写 World，也不迁移旧档。

mod binding;
pub mod checkpoint;
pub(crate) mod frozen;
pub(crate) mod gate;
mod host;
mod native;
pub mod packages;
mod role;
pub mod slot;
pub mod storage;

pub use binding::{
    SurvivalComponent, SurvivalField, SurvivalFields, HEALTH_COMPONENT, HEALTH_CURRENT,
    HEALTH_CURRENT_ID, HEALTH_MAX, HEALTH_MAX_ID, HUNGER_COMPONENT, HUNGER_CURRENT,
    HUNGER_CURRENT_ID, HUNGER_MAX, HUNGER_MAX_ID,
};
pub use checkpoint::{UnloadedVoxelEdits, VoxelCheckpointConfig};
pub use host::{
    compile_survival_simulation, survival_capabilities, trusted_core_rules_manifest,
    CompiledSurvivalHost, SurvivalCompileError, CORE_RULES_MANIFEST, CORE_RULES_PATH,
    CORE_SURVIVAL_RULES, DEATH_RULE_ID, GAMEPLAY_DAMAGE_OP, GAMEPLAY_DEATH_OP,
    HOST_REQUEST_VERSION, STARVATION_RULE_ID,
};
pub(crate) use host::{damage_request as host_damage_request, death_request as host_death_request};
pub use native::{
    core_declaration_file, core_view_file, host_authorization, register_survival_native,
    trusted_core_manifest, CORE_DECLARATION_PATH, CORE_MODULE_MANIFEST, CORE_SURVIVAL_DECLARATION,
    CORE_SURVIVAL_VIEW, CORE_VIEW_PATH, HEALTH_TYPE_ID, HUNGER_TYPE_ID, SURVIVAL_SCHEMA_VERSION,
};
pub use role::SimulationRole;
pub use slot::{SurvivalPartitionConfig, SurvivalSaveOwnership};

#[cfg(test)]
mod budget_tests;
#[cfg(test)]
mod tests;
