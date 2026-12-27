//! Schema 1 的冻结规则。文件来源、命名空间所有权、覆盖和插件可用性由宿主检查。
mod codec;
mod compiler;
mod diagnostic;
pub use compiler::{Compiled, Definition};
pub use diagnostic::{
    split_code_prefix, BuildDiagnostic, BuildErrors, DiagnosticCode, DiagnosticLocation,
};
mod planner;
mod schema;
mod trigger;
pub use planner::{
    plan_new, planner_calls_on_current_thread, validate_saved, Batch, Kernel, Node, Plan,
};
pub use trigger::{advance, Active, Comparison};
#[cfg(test)]
mod tests;
pub use schema::{Action, Attribute, Condition, Phase, Rule, Trigger};

pub const MAX_RULES: usize = 4096;
pub const MAX_ACTIONS: usize = 8;
pub const MAX_WATCHERS: usize = 512;
pub const MAX_TICKS: u32 = 3_600_000;

/// 在本程序的 `rules()` 中的下标，按完整名字升序分配，包含禁用项。
pub type RuleId = usize;

/// 规则装配错误，内部始终携带结构化诊断集合。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    errors: BuildErrors,
}

impl Error {
    pub(crate) fn from_diagnostic(diagnostic: BuildDiagnostic) -> Self {
        Self {
            errors: BuildErrors::from_diagnostic(diagnostic),
        }
    }

    pub(crate) fn from_legacy(message: impl Into<String>) -> Self {
        Self {
            errors: BuildErrors::from_legacy(message),
        }
    }

    /// 全部结构化诊断，已按稳定顺序排列。
    pub fn diagnostics(&self) -> &[BuildDiagnostic] {
        self.errors.diagnostics()
    }

    /// 首个诊断的稳定码（R001–R010 等）。
    pub fn code(&self) -> &'static str {
        self.errors.code()
    }

    pub fn into_errors(self) -> BuildErrors {
        self.errors
    }
}

impl From<BuildErrors> for Error {
    fn from(errors: BuildErrors) -> Self {
        Self { errors }
    }
}

impl From<BuildDiagnostic> for Error {
    fn from(diagnostic: BuildDiagnostic) -> Self {
        Self::from_diagnostic(diagnostic)
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.errors.fmt(f)
    }
}

impl std::error::Error for Error {}

pub type Program = Compiled<Rule>;

impl Rule {
    /// 两个操作均要求生命；读取饥饿时还需订阅生命组件的增删。
    pub fn required(&self) -> &'static [Attribute] {
        match self.when.attribute {
            Attribute::Health => &[Attribute::Health],
            Attribute::Hunger => &[Attribute::Health, Attribute::Hunger],
        }
    }
}

impl Rule {
    fn phase_name(phase: Phase) -> &'static str {
        match phase {
            Phase::PreCombat => "pre_combat",
            Phase::Reaction => "reaction",
        }
    }

    fn binding_diagnostics(&self) -> BuildErrors {
        let mut errors = BuildErrors::new();
        if self.id == "core:death"
            && (!self.enabled
                || self.when.attribute != Attribute::Health
                || self.actions != [Action::RequestDeath])
        {
            errors.push(
                BuildDiagnostic::new(
                    DiagnosticCode::ReservedOp,
                    "core:death requires enabled, core:health and one core:request_death",
                )
                .with_rule(&self.id)
                .with_operation("core:request_death")
                .with_field("core:death")
                .with_expected("enabled, when.attribute=core:health, actions=[core:request_death]")
                .with_actual(format!(
                    "enabled={}, attribute={:?}, actions={:?}",
                    self.enabled, self.when.attribute, self.actions
                ))
                .with_context("owner", "core:death"),
            );
            return errors;
        }
        for (i, action) in self.actions.iter().enumerate() {
            match *action {
                Action::Damage { amount } => {
                    if self.phase != Phase::PreCombat {
                        errors.push(
                            BuildDiagnostic::new(
                                DiagnosticCode::BadPhase,
                                format!(
                                    "core:damage in {} requires pre_combat",
                                    Self::phase_name(self.phase)
                                ),
                            )
                            .with_rule(&self.id)
                            .with_operation("core:damage")
                            .with_field(format!("actions/{i}"))
                            .with_phase(Self::phase_name(self.phase))
                            .with_allowed_phase("pre_combat"),
                        );
                    }
                    if amount <= 0 {
                        errors.push(
                            BuildDiagnostic::new(
                                DiagnosticCode::InvalidRange,
                                format!(
                                    "actions/{i}/amount {amount} must be positive"
                                ),
                            )
                            .with_rule(&self.id)
                            .with_field(format!("actions/{i}/amount"))
                            .with_expected("> 0")
                            .with_actual(amount.to_string()),
                        );
                    }
                }
                Action::RequestDeath => {
                    if self.id != "core:death" {
                        errors.push(
                            BuildDiagnostic::new(
                                DiagnosticCode::ReservedOp,
                                "core:request_death reserved for core:death",
                            )
                            .with_rule(&self.id)
                            .with_operation("core:request_death")
                            .with_field(format!("actions/{i}"))
                            .with_expected("仅 core:death 可调用 core:request_death")
                            .with_actual(self.id.clone())
                            .with_context("owner", "core:death"),
                        );
                    }
                    if self.phase != Phase::Reaction || self.trigger != Trigger::OnEnter {
                        errors.push(
                            BuildDiagnostic::new(
                                DiagnosticCode::BadPhase,
                                "core:request_death requires reaction/on_enter",
                            )
                            .with_rule(&self.id)
                            .with_operation("core:request_death")
                            .with_field(format!("actions/{i}"))
                            .with_phase(Self::phase_name(self.phase))
                            .with_allowed_phase("reaction/on_enter")
                            .with_context("trigger", format!("{:?}", self.trigger)),
                        );
                    }
                }
            }
        }
        errors
    }
}

impl Definition for Rule {
    type Fact = Attribute;
    type Stage = Phase;
    type Kernel = Kernel;

    fn name(&self) -> &str {
        &self.id
    }
    fn enabled(&self) -> bool {
        self.enabled
    }
    fn stage(&self) -> Phase {
        self.phase
    }
    fn priority(&self) -> i16 {
        self.priority
    }
    fn trigger(&self) -> Trigger {
        self.trigger
    }
    fn action_count(&self) -> usize {
        self.actions.len()
    }
    fn required(&self) -> &[Attribute] {
        Rule::required(self)
    }
    fn kernel(&self) -> Kernel {
        Kernel::for_rule(self)
    }

    fn validate_binding(&self) -> Result<(), String> {
        let errors = self.binding_diagnostics();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.to_string())
        }
    }

    fn validate_diagnostics(&self) -> Result<(), BuildErrors> {
        let errors = self.binding_diagnostics();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}
