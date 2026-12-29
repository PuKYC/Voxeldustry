//! 固定步规则：建档时冻结，按分组并行求值，在阶段边界统一提交。
mod checkpoint;
mod codec;
pub(crate) mod fault;
mod frozen;
pub mod identity;
mod persistence;
mod planner;
#[cfg(test)]
mod program_tests;
mod runtime;
mod schema;
pub mod source;
#[cfg(test)]
mod tests;
pub mod trace;

use bevy::prelude::*;
use std::sync::Arc;

pub use crate::gameplay::death::{DamageEvent, Deaths, EventDeath};
pub use crate::gameplay::survival::{Hunger, SurvivalDefaults};
pub use checkpoint::RuleCheckpoint;
pub use fault::simulation_healthy;
pub use game_engine::rules::{
    advance, planner_calls_on_current_thread, split_code_prefix, Active, BuildDiagnostic,
    BuildErrors, Comparison, Compiled, Definition, DiagnosticCode, DiagnosticLocation, Error,
    RuleId, Trigger, MAX_ACTIONS, MAX_RULES, MAX_TICKS, MAX_WATCHERS,
};
pub use identity::{
    DefinitionIdentity, DefinitionModule, ModuleDiff, RuleChangeKind, RuleFieldDiff,
};
pub use persistence::RuleStateV1;
pub use planner::{plan_new, validate_saved, Batch, Kernel, Node, Plan};
pub use runtime::{RuleFault, RuleMetrics, RuleTick};
pub use schema::{Action, Attribute, Condition, Phase, Program, Rule};
pub use trace::{
    RuleTrace, RuleTraceConfig, RuleTraceHandle, RuleTraceSnapshot, TraceEntry, TraceEvent,
    TraceFilter, TracePhase, TraceSubject,
};

/// 只由显式的 v3 会话安装。已存在的档保留准备期预读的冻结状态。
#[derive(Resource, Clone)]
pub struct RuleSaveSession(pub Option<game_engine::save::FrozenWorld>);

/// 由会话入口选择。复制和只读世界不进行权威结算。
#[derive(Resource, Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum SimulationRole {
    #[default]
    OfflineAuthority,
    ServerAuthority,
    ClientReplica,
    ReadOnly,
}

/// 规则定义的运行期来源；不进入冻结字节或指纹。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleOrigin {
    pub package: String,
    pub file: String,
    pub location: String,
}

/// 在装配 DeathPlugin 前插入。插件捕获不可变的程序与计划。
#[derive(Resource, Clone)]
pub struct PreparedRules {
    program: Arc<Program>,
    plan: Arc<Plan>,
    survival: bool,
    origins: Arc<std::collections::BTreeMap<String, RuleOrigin>>,
    rule_locations: Arc<std::collections::BTreeMap<String, DiagnosticLocation>>,
}

impl PreparedRules {
    /// 构建内嵌规则；关闭生存时仍保留死亡规则。
    pub fn builtin(survival: bool) -> Result<Self, String> {
        Ok(source::with_options(&[], source::Options::survival(survival))?.into_prepared())
    }

    /// 仅在新建世界时规划。
    pub fn new(program: Program, survival: bool) -> Self {
        Self::new_with_origins(program, survival, Default::default())
    }

    pub(super) fn new_with_origins(
        program: Program,
        survival: bool,
        origins: std::collections::BTreeMap<String, RuleOrigin>,
    ) -> Self {
        Self::new_with_origins_and_locations(program, survival, origins, Default::default())
    }

    pub(super) fn new_with_origins_and_locations(
        program: Program,
        survival: bool,
        origins: std::collections::BTreeMap<String, RuleOrigin>,
        rule_locations: std::collections::BTreeMap<String, DiagnosticLocation>,
    ) -> Self {
        let plan = plan_new(&program);
        Self {
            program: Arc::new(program),
            plan: Arc::new(plan),
            survival,
            origins: Arc::new(origins),
            rule_locations: Arc::new(rule_locations),
        }
    }

    /// 规则定义来源；从冻结字节恢复或测试直接构造的程序可能没有来源。
    pub fn origin(&self, rule_id: &str) -> Option<&RuleOrigin> {
        self.origins.get(rule_id)
    }

    /// 规则的结构化源位置；从冻结字节恢复或测试直接构造时可能为空。
    pub fn location(&self, rule_id: &str) -> Option<&DiagnosticLocation> {
        self.rule_locations.get(rule_id)
    }

    /// 检查当前 profile 是否提供所有启用规则所需绑定。
    pub fn binding_diagnostics(&self, profile: &[&str]) -> BuildErrors {
        source::check_profile_bindings(&self.program, &self.rule_locations, profile)
    }

    /// 返回实际安装的系统图。
    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    /// 标识规则程序、系统图和生存配置。
    pub fn fingerprint(&self) -> [u8; 32] {
        source::fingerprint(&self.program, &self.plan, self.survival)
    }

    /// 最终规则程序；用于分模块身份和只读差异展示。
    pub fn program(&self) -> &Program {
        &self.program
    }

    /// 冻结时记录的生存配置，供只读差异展示。
    pub fn survival(&self) -> bool {
        self.survival
    }
}

pub(crate) fn is_authority(
    role: Option<Res<SimulationRole>>,
    read_only: Option<Res<crate::input::ReadOnlySession>>,
    fault: Option<Res<RuleFault>>,
) -> bool {
    read_only.is_none()
        && matches!(
            role.as_deref().copied().unwrap_or_default(),
            SimulationRole::OfflineAuthority | SimulationRole::ServerAuthority
        )
        && fault.is_none_or(|fault| fault.0.is_none())
}

/// 普通世界沿用原存档格式，只安装内置的无计时死亡程序。
/// 独立保留协议身份，避免把这类会话误认为带冻结段的 v3。
#[cfg(feature = "net")]
#[derive(Resource)]
pub(crate) struct BuiltinDeathRules(pub [u8; 32]);

pub(crate) fn install(app: &mut App) {
    if app
        .world()
        .contains_resource::<crate::input::ReadOnlySession>()
        || matches!(
            app.world().get_resource::<SimulationRole>(),
            Some(SimulationRole::ReadOnly)
        )
    {
        return;
    }
    let prepared = app
        .world()
        .get_resource::<PreparedRules>()
        .cloned()
        .unwrap_or_else(|| {
            let rules = PreparedRules::builtin(false).expect("invalid embedded death rules");
            #[cfg(feature = "net")]
            app.insert_resource(BuiltinDeathRules(rules.fingerprint()));
            rules
        });
    if prepared.survival {
        app.init_resource::<SurvivalDefaults>();
    }
    runtime::install(app, prepared);
    fault::install(app);
}
