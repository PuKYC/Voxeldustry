//! Schema 1 的冻结规则。文件来源、命名空间所有权、覆盖和插件可用性由宿主检查。
mod codec;
mod planner;
mod schema;
mod trigger;
pub use trigger::{advance, Active, Comparison};
pub use planner::{
    plan_new, planner_calls_on_current_thread, validate_saved, Batch, Kernel, Node, Plan,
};
#[cfg(test)]
mod tests;
pub use schema::{Action, Attribute, Condition, Phase, Rule, Trigger};

use std::cmp::Reverse;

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    rules: Vec<Rule>,
    watchers: [Vec<RuleId>; 2],
}

impl Program {
    pub fn compile(mut rules: Vec<Rule>) -> Result<Self, Error> {
        if rules.len() > MAX_RULES {
            return Err(Error(format!(
                "R007_BUDGET rules {} > {MAX_RULES}",
                rules.len()
            )));
        }
        rules.sort_by(|a, b| a.id.cmp(&b.id));
        let mut watchers = [Vec::new(), Vec::new()];
        let mut errors = Vec::new();
        for (i, rule) in rules.iter().enumerate() {
            if i > 0 && rules[i - 1].id == rule.id {
                errors.push(format!("duplicate rule {}", rule.id));
            }
            if let Err(message) = rule.validate() {
                errors.push(format!("{}: {message}", rule.id));
            }
            if rule.enabled {
                for &attr in rule.required() {
                    watchers[attr as usize].push(i);
                }
            }
        }
        for attr in [Attribute::Health, Attribute::Hunger] {
            let ids = &mut watchers[attr as usize];
            if ids.len() > MAX_WATCHERS {
                errors.push(format!(
                    "R007_BUDGET {attr:?} watchers {} > {MAX_WATCHERS}",
                    ids.len()
                ));
            }
            ids.sort_unstable_by_key(|&i| (rules[i].phase, Reverse(rules[i].priority), i));
        }
        if !errors.is_empty() {
            return Err(Error(errors.join("\n")));
        }
        Ok(Self { rules, watchers })
    }

    pub fn rules(&self) -> &[Rule] {
        &self.rules
    }

    pub fn rule_id(&self, name: &str) -> Option<RuleId> {
        self.rules
            .binary_search_by(|r| r.id.as_str().cmp(name))
            .ok()
    }

    pub fn watchers(&self, attribute: Attribute) -> &[RuleId] {
        &self.watchers[attribute as usize]
    }
}

impl Rule {
    /// 两个操作均要求生命；读取饥饿时还需订阅生命组件的增删。
    pub fn required(&self) -> &'static [Attribute] {
        match self.when.attribute {
            Attribute::Health => &[Attribute::Health],
            Attribute::Hunger => &[Attribute::Health, Attribute::Hunger],
        }
    }

    fn validate(&self) -> Result<(), String> {
        if !self.id.split_once(':').is_some_and(|(package, name)| {
            (1..=64).contains(&package.len())
                && package
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
                && (1..=64).contains(&name.len())
                && name.as_bytes()[0].is_ascii_lowercase()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        }) {
            return Err("invalid rule id, expected package:[a-z][a-z0-9_]{0,63}".into());
        }
        if !(1..=MAX_ACTIONS).contains(&self.actions.len()) {
            return Err(format!(
                "R007_BUDGET actions {} outside 1..={MAX_ACTIONS}",
                self.actions.len()
            ));
        }
        if let Trigger::Interval { ticks } = self.trigger {
            if !(1..=MAX_TICKS).contains(&ticks) {
                return Err(format!(
                    "R002_INVALID_RANGE trigger.ticks {ticks} outside 1..={MAX_TICKS}"
                ));
            }
        }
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
