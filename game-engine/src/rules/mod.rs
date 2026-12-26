//! Schema 1 的冻结规则。文件来源、命名空间所有权、覆盖和插件可用性由宿主检查。
mod codec;
mod compiler;
pub use compiler::{Compiled, Definition};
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(String);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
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
        if self.id == "core:death"
            && (!self.enabled
                || self.when.attribute != Attribute::Health
                || self.actions != [Action::RequestDeath])
        {
            return Err("R006_RESERVED_OP core:death requires enabled, core:health and one core:request_death".into());
        }
        for (i, action) in self.actions.iter().enumerate() {
            match *action {
                Action::Damage { amount } => {
                    if self.phase != Phase::PreCombat {
                        return Err(
                            "R003_BAD_PHASE core:damage in reaction requires pre_combat".into()
                        );
                    }
                    if amount <= 0 {
                        return Err(format!(
                            "R002_INVALID_RANGE actions/{i}/amount {amount} must be positive"
                        ));
                    }
                }
                Action::RequestDeath => {
                    if self.id != "core:death" {
                        return Err(
                            "R006_RESERVED_OP core:request_death reserved for core:death".into(),
                        );
                    }
                    if self.phase != Phase::Reaction || self.trigger != Trigger::OnEnter {
                        return Err(
                            "R003_BAD_PHASE core:request_death requires reaction/on_enter".into(),
                        );
                    }
                }
            }
        }
        Ok(())
    }
}
