use super::{
    split_code_prefix, BuildDiagnostic, BuildErrors, DiagnosticCode, DiagnosticLocation, Error,
    RuleId, Trigger, MAX_ACTIONS, MAX_RULES, MAX_TICKS, MAX_WATCHERS,
};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    fmt::Debug,
    num::NonZeroUsize,
};

thread_local! {
    static PLANNER_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// 同步打开世界前后采样；线程隔离避免并行测试中其它世界的建档干扰。
/// 只统计当前线程，不包含派发到工作线程的调用。
pub fn planner_calls_on_current_thread() -> u64 {
    PLANNER_CALLS.get()
}

fn record_planning() {
    PLANNER_CALLS.set(PLANNER_CALLS.get().wrapping_add(1));
}

fn invalid(msg: impl std::fmt::Display) -> Error {
    BuildDiagnostic::new(DiagnosticCode::PlanInvalid, msg.to_string())
        .with_context("plan_version", "1")
        .into()
}

/// 宿主解析后的有类型定义。每个阶段对应一个快照、依赖层和提交点；
/// 模板标识必须覆盖读取方式和触发种类，不能包含周期、优先级等参数。
pub trait Definition {
    type Fact: Copy + Ord + Debug;
    type Stage: Copy + Ord;
    type Kernel: Copy + Ord;

    fn name(&self) -> &str;
    fn enabled(&self) -> bool;
    fn stage(&self) -> Self::Stage;
    fn priority(&self) -> i16;
    fn trigger(&self) -> Trigger;
    fn action_count(&self) -> usize;
    /// 条件与操作共同要求的全部属性。
    fn required(&self) -> &[Self::Fact];
    fn kernel(&self) -> Self::Kernel;
    fn validate_binding(&self) -> Result<(), String>;

    /// 结构化绑定校验。旧的 `validate_binding` 实现会自动降级到单条诊断。
    fn validate_diagnostics(&self) -> Result<(), BuildErrors> {
        match self.validate_binding() {
            Ok(()) => Ok(()),
            Err(message) => {
                let diagnostic = if let Some((code, rest)) = split_code_prefix(&message) {
                    BuildDiagnostic::new(code, rest)
                } else {
                    BuildDiagnostic::new(DiagnosticCode::MissingBinding, message)
                }
                .with_rule(self.name());
                Err(BuildErrors::from_diagnostic(diagnostic))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compiled<D: Definition> {
    rules: Vec<D>,
    watchers: BTreeMap<D::Fact, Vec<RuleId>>,
}

fn validate<D: Definition>(rule: &D) -> BuildErrors {
    let mut errors = BuildErrors::new();
    let name = rule.name();
    if !name.split_once(':').is_some_and(|(package, name)| {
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
        errors.push(
            BuildDiagnostic::new(
                DiagnosticCode::InvalidRange,
                "invalid rule id, expected package:[a-z][a-z0-9_]{0,63}",
            )
            .with_rule(name)
            .with_field("id")
            .with_expected("package:[a-z][a-z0-9_]{0,63}")
            .with_actual(name),
        );
    }
    if !(1..=MAX_ACTIONS).contains(&rule.action_count()) {
        errors.push(
            BuildDiagnostic::new(
                DiagnosticCode::Budget,
                format!("actions {} outside 1..={MAX_ACTIONS}", rule.action_count()),
            )
            .with_rule(name)
            .with_field("actions")
            .with_expected(format!("1..={MAX_ACTIONS}"))
            .with_actual(rule.action_count().to_string()),
        );
    }
    if let Trigger::Interval { ticks } = rule.trigger() {
        if !(1..=MAX_TICKS).contains(&ticks) {
            errors.push(
                BuildDiagnostic::new(
                    DiagnosticCode::InvalidRange,
                    format!("trigger.ticks {ticks} outside 1..={MAX_TICKS}"),
                )
                .with_rule(name)
                .with_field("trigger.ticks")
                .with_expected(format!("1..={MAX_TICKS}"))
                .with_actual(ticks.to_string()),
            );
        }
    }
    if rule.required().is_empty() {
        errors.push(
            BuildDiagnostic::new(DiagnosticCode::MissingBinding, "no input fact")
                .with_rule(name)
                .with_field("required")
                .with_expected("至少绑定一个输入属性"),
        );
    }
    match rule.validate_diagnostics() {
        Ok(()) => {}
        Err(more) => {
            for mut diagnostic in more.into_vec() {
                if diagnostic.rule.is_none() {
                    diagnostic.rule = Some(name.to_string());
                }
                errors.push(diagnostic);
            }
        }
    }
    errors
}

impl<D: Definition> Compiled<D> {
    pub fn compile(rules: Vec<D>) -> Result<Self, Error> {
        Self::compile_with_locations(rules, &BTreeMap::new())
    }

    /// 编译并给诊断附加宿主提供的规则源位置（不进入规范化字节或身份）。
    pub fn compile_with_locations(
        mut rules: Vec<D>,
        locations: &BTreeMap<String, DiagnosticLocation>,
    ) -> Result<Self, Error> {
        if rules.len() > MAX_RULES {
            return Err(Error::from_diagnostic(
                BuildDiagnostic::new(
                    DiagnosticCode::Budget,
                    format!("rules {} > {MAX_RULES}", rules.len()),
                )
                .with_field("rules")
                .with_expected(format!("<= {MAX_RULES}"))
                .with_actual(rules.len().to_string()),
            ));
        }
        rules.sort_by(|a, b| a.name().cmp(b.name()));
        let mut watchers = BTreeMap::<_, Vec<RuleId>>::new();
        let mut errors = BuildErrors::new();
        for (i, rule) in rules.iter().enumerate() {
            let location = locations.get(rule.name());
            if i > 0 && rules[i - 1].name() == rule.name() {
                let mut diagnostic = BuildDiagnostic::new(
                    DiagnosticCode::Budget,
                    format!("duplicate rule {}", rule.name()),
                )
                .with_rule(rule.name())
                .with_field("rules")
                .with_expected("规则 ID 唯一")
                .with_actual(rule.name());
                if let Some(location) = location {
                    diagnostic.location = Some(location.clone());
                }
                errors.push(diagnostic);
            }
            for mut diagnostic in validate(rule).into_vec() {
                if diagnostic.location.is_none() {
                    if let Some(location) = location {
                        diagnostic.location = Some(location.clone());
                    }
                }
                errors.push(diagnostic);
            }
            if rule.enabled() {
                for &attr in rule.required() {
                    let ids = watchers.entry(attr).or_default();
                    if ids.last() != Some(&i) {
                        ids.push(i);
                    }
                }
            }
        }
        for (attr, ids) in &mut watchers {
            if ids.len() > MAX_WATCHERS {
                errors.push(
                    BuildDiagnostic::new(
                        DiagnosticCode::Budget,
                        format!("{attr:?} watchers {} > {MAX_WATCHERS}", ids.len()),
                    )
                    .with_field("watchers")
                    .with_expected(format!("<= {MAX_WATCHERS}"))
                    .with_actual(ids.len().to_string())
                    .with_context("attribute", format!("{attr:?}")),
                );
            }
            ids.sort_unstable_by_key(|&i| (rules[i].stage(), Reverse(rules[i].priority()), i));
        }
        if !errors.is_empty() {
            return Err(Error::from(errors));
        }
        Ok(Self { rules, watchers })
    }

    pub fn rules(&self) -> &[D] {
        &self.rules
    }

    pub fn rule_id(&self, name: &str) -> Option<RuleId> {
        self.rules.binary_search_by(|r| r.name().cmp(name)).ok()
    }

    pub fn watchers(&self, attribute: D::Fact) -> &[RuleId] {
        self.watchers.get(&attribute).map_or(&[], Vec::as_slice)
    }

    /// 密集编号已按全名升序分配。批次号和结果交付顺序不参与裁决。
    pub fn command_key<K: Ord>(
        &self,
        rule: RuleId,
        subject: K,
        action: u8,
    ) -> (D::Stage, Reverse<i16>, RuleId, K, u8) {
        let r = &self.rules[rule];
        (r.stage(), Reverse(r.priority()), rule, subject, action)
    }

    /// 仅建档调用。先按稳定执行键分桶，再按全名切块。
    pub fn plan_batches(
        &self,
        limit: NonZeroUsize,
        mut emit: impl FnMut(u32, D::Stage, D::Kernel, &[RuleId]),
    ) {
        record_planning();
        let mut buckets = BTreeMap::new();
        for (i, r) in self.rules.iter().enumerate().filter(|(_, r)| r.enabled()) {
            let facts: BTreeSet<_> = r.required().iter().copied().collect();
            buckets
                .entry((r.stage(), r.kernel(), facts))
                .or_insert_with(Vec::new)
                .push(i);
        }
        let mut id = 0;
        for ((stage, kernel, _), members) in buckets {
            for block in members.chunks(limit.get()) {
                emit(id, stage, kernel, block);
                id += 1;
            }
        }
    }

    /// 从存档原顺序恢复归属。模板、依赖集和覆盖率均以当前绑定为准。
    pub fn restore_batches<'a>(
        &self,
        batches: impl IntoIterator<Item = (u32, D::Stage, D::Kernel, &'a [String])>,
    ) -> Result<Vec<Option<u32>>, Error> {
        let mut assignment = vec![None; self.rules.len()];
        let mut seen = BTreeSet::new();
        for (id, stage, kernel, names) in batches {
            if !seen.insert(id) || names.is_empty() || names.len() > MAX_WATCHERS {
                return Err(invalid(format!("batch/{id} duplicate id or invalid size")));
            }
            let mut required = None;
            for name in names {
                let err = |why: &str| invalid(format!("batch/{id} {name}: {why}"));
                let i = self.rule_id(name).ok_or_else(|| err("unknown rule"))?;
                let rule = &self.rules[i];
                if !rule.enabled() || rule.stage() != stage || rule.kernel() != kernel {
                    return Err(err("disabled or incompatible phase/kernel"));
                }
                let facts: BTreeSet<_> = rule.required().iter().copied().collect();
                if required.as_ref().is_some_and(|prev| prev != &facts) {
                    return Err(err("incompatible required facts"));
                }
                required = Some(facts);
                if assignment[i].replace(id).is_some() {
                    return Err(err("duplicate rule"));
                }
            }
        }
        for (i, r) in self.rules.iter().enumerate() {
            if r.enabled() && assignment[i].is_none() {
                return Err(invalid(format!("missing {}", r.name())));
            }
        }
        Ok(assignment)
    }
}
