use super::{Attribute, Error, Phase, Program, Rule, RuleId, Trigger, MAX_WATCHERS};
use std::collections::{BTreeMap, BTreeSet};

/// v1 每阶段只有一个观察点、依赖层和提交目标；属性决定完整 required 集合。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Kernel {
    HealthEnter = 0,
    HealthInterval = 1,
    HungerEnter = 2,
    HungerInterval = 3,
}

impl Kernel {
    fn for_rule(r: &Rule) -> Self {
        match (r.when.attribute, r.trigger) {
            (Attribute::Health, Trigger::OnEnter) => Self::HealthEnter,
            (Attribute::Health, Trigger::Interval { .. }) => Self::HealthInterval,
            (Attribute::Hunger, Trigger::OnEnter) => Self::HungerEnter,
            (Attribute::Hunger, Trigger::Interval { .. }) => Self::HungerInterval,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Node {
    ObservePre,
    Batch(u32),
    CommitDamage,
    ApplyDamage,
    ObserveHealth,
    CommitDeath,
    Cleanup,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Batch {
    pub id: u32,
    pub phase: Phase,
    pub rules: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub(super) planner_version: u32,
    pub(super) program_fingerprint: u64,
    pub(super) batches: Vec<Batch>,
    pub(super) kernels: BTreeMap<u32, Kernel>,
    pub(super) edges: BTreeSet<(Node, Node)>,
    pub(super) rule_to_batch: Vec<Option<u32>>,
}

impl Plan {
    pub fn batches(&self) -> &[Batch] {
        &self.batches
    }
    pub fn edges(&self) -> &BTreeSet<(Node, Node)> {
        &self.edges
    }
    pub fn kernel(&self, id: u32) -> Option<Kernel> {
        self.kernels.get(&id).copied()
    }
    pub fn batch_for_rule(&self, id: RuleId) -> Option<u32> {
        self.rule_to_batch.get(id).copied().flatten()
    }
    pub fn planner_version(&self) -> u32 {
        self.planner_version
    }
}

/// core.fixed.v1 只允许观察 → 独立求值 → 提交；空阶段直接连到提交点。
/// 这些边严格跨层，不存在同层依赖，因此合并同桶节点不会引入环。
fn contract(batches: &[Batch]) -> BTreeSet<(Node, Node)> {
    use Node::*;
    let mut edges = BTreeSet::from([
        (CommitDamage, ApplyDamage),
        (ApplyDamage, ObserveHealth),
        (CommitDeath, Cleanup),
    ]);
    for (phase, start, end) in [
        (Phase::PreCombat, ObservePre, CommitDamage),
        (Phase::Reaction, ObserveHealth, CommitDeath),
    ] {
        let mut empty = true;
        for b in batches.iter().filter(|b| b.phase == phase) {
            empty = false;
            edges.insert((start, Batch(b.id)));
            edges.insert((Batch(b.id), end));
        }
        if empty {
            edges.insert((start, end));
        }
    }
    edges
}

thread_local! {
    static PLANNER_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// 同步打开世界前后采样；线程隔离避免并行测试中其它世界的建档干扰。
/// 只统计当前线程，不包含派发到工作线程的调用。
pub fn planner_calls_on_current_thread() -> u64 {
    PLANNER_CALLS.get()
}

pub fn plan_new(program: &Program) -> Plan {
    PLANNER_CALLS.set(PLANNER_CALLS.get().wrapping_add(1));
    let mut buckets = BTreeMap::new();
    for (i, r) in program
        .rules()
        .iter()
        .enumerate()
        .filter(|(_, r)| r.enabled)
    {
        buckets
            .entry((r.phase, Kernel::for_rule(r)))
            .or_insert_with(Vec::new)
            .push(i);
    }
    let mut batches = Vec::new();
    let mut kernels = BTreeMap::new();
    let mut rule_to_batch = vec![None; program.rules().len()];
    for ((phase, kernel), members) in buckets {
        for chunk in members.chunks(32) {
            let id = batches.len() as u32;
            let rules = chunk
                .iter()
                .map(|&i| {
                    rule_to_batch[i] = Some(id);
                    program.rules()[i].id.clone()
                })
                .collect();
            batches.push(Batch { id, phase, rules });
            kernels.insert(id, kernel);
        }
    }
    Plan {
        planner_version: 1,
        program_fingerprint: program.fingerprint(),
        edges: contract(&batches),
        batches,
        kernels,
        rule_to_batch,
    }
}

pub(super) fn invalid(msg: impl std::fmt::Display) -> Error {
    Error(format!("R009_PLAN_INVALID {msg}"))
}

/// 读档不运行分桶算法，也不要求系统连续编号、32 条切分或成员按名字排列。
pub fn validate_saved(bytes: &[u8], program: &Program) -> Result<Plan, Error> {
    let mut plan = Plan::decode(bytes)?;
    if plan.program_fingerprint != program.fingerprint() {
        return Err(Error(format!(
            "R010_PLAN_MISMATCH program expected {:016x}, got {:016x}",
            program.fingerprint(),
            plan.program_fingerprint
        )));
    }
    plan.rule_to_batch = vec![None; program.rules().len()];
    for b in &plan.batches {
        if b.rules.is_empty() || b.rules.len() > MAX_WATCHERS {
            return Err(invalid(format!("batch/{} invalid size", b.id)));
        }
        for name in &b.rules {
            let err = |why: &str| invalid(format!("batch/{} {name}: {why}", b.id));
            let i = program.rule_id(name).ok_or_else(|| err("unknown rule"))?;
            let rule = &program.rules()[i];
            if !rule.enabled
                || rule.phase != b.phase
                || plan.kernel(b.id) != Some(Kernel::for_rule(rule))
            {
                return Err(err("disabled or incompatible phase/kernel"));
            }
            if plan.rule_to_batch[i].replace(b.id).is_some() {
                return Err(err("duplicate rule"));
            }
        }
    }
    for (i, r) in program.rules().iter().enumerate() {
        if r.enabled && plan.rule_to_batch[i].is_none() {
            return Err(invalid(format!("missing {}", r.id)));
        }
    }
    let expected = contract(&plan.batches);
    if let Some(edge) = expected.symmetric_difference(&plan.edges).next() {
        // 仅在失败时区分环与其它非法依赖。
        let mut graph = BTreeMap::<Node, Vec<Node>>::new();
        let mut indegree = BTreeMap::<Node, usize>::new();
        for &(from, to) in &plan.edges {
            graph.entry(from).or_default().push(to);
            indegree.entry(from).or_default();
            *indegree.entry(to).or_default() += 1;
        }
        let mut ready: Vec<_> = indegree
            .iter()
            .filter_map(|(&n, &d)| (d == 0).then_some(n))
            .collect();
        while let Some(node) = ready.pop() {
            for next in graph.get(&node).into_iter().flatten() {
                let d = indegree.get_mut(next).unwrap();
                *d -= 1;
                if *d == 0 {
                    ready.push(*next);
                }
            }
        }
        if let Some((n, _)) = indegree.iter().find(|(_, d)| **d != 0) {
            return Err(Error(format!("R008_PLAN_CYCLE blocked node {n:?}")));
        }
        return Err(invalid(format!(
            "edge differs from core.fixed.v1: {edge:?}"
        )));
    }
    Ok(plan)
}
