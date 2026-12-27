use super::{
    Attribute, BuildDiagnostic, DiagnosticCode, Error, Phase, Program, Rule, RuleId, Trigger,
};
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
    pub(super) fn for_rule(r: &Rule) -> Self {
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

pub(super) fn record_planning() {
    PLANNER_CALLS.set(PLANNER_CALLS.get().wrapping_add(1));
}

pub fn plan_new(program: &Program) -> Plan {
    plan_with_limit(program, 32)
}

pub(super) fn plan_with_limit(program: &Program, limit: usize) -> Plan {
    let mut batches = Vec::new();
    let mut kernels = BTreeMap::new();
    let mut rule_to_batch = vec![None; program.rules().len()];
    program.plan_batches(limit.try_into().unwrap(), |id, phase, kernel, chunk| {
        let rules = chunk
            .iter()
            .map(|&i| {
                rule_to_batch[i] = Some(id);
                program.rules()[i].id.clone()
            })
            .collect();
        batches.push(Batch { id, phase, rules });
        kernels.insert(id, kernel);
    });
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
    Error::from_diagnostic(
        BuildDiagnostic::new(DiagnosticCode::PlanInvalid, msg.to_string())
            .with_context("plan_version", "1"),
    )
}

/// 读档不运行分桶算法，也不要求系统连续编号、32 条切分或成员按名字排列。
pub fn validate_saved(bytes: &[u8], program: &Program) -> Result<Plan, Error> {
    let mut plan = Plan::decode(bytes)?;
    if plan.program_fingerprint != program.fingerprint() {
        let expected = format!("{:016x}", program.fingerprint());
        let actual = format!("{:016x}", plan.program_fingerprint);
        return Err(Error::from_diagnostic(
            BuildDiagnostic::new(
                DiagnosticCode::PlanMismatch,
                format!("program expected {expected}, got {actual}"),
            )
            .with_expected(&expected)
            .with_actual(&actual)
            .with_context("plan_version", plan.planner_version.to_string()),
        ));
    }
    plan.rule_to_batch = program.restore_batches(
        plan.batches
            .iter()
            .map(|b| (b.id, b.phase, plan.kernels[&b.id], b.rules.as_slice())),
    )?;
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
        if let Some((&start, _)) = indegree.iter().find(|(_, d)| **d != 0) {
            // 残图中每个节点都有前驱。沿前驱回溯，去掉仅被环阻塞的尾部。
            let predecessors: BTreeMap<_, _> = plan
                .edges
                .iter()
                .filter(|(from, _)| indegree[from] != 0)
                .map(|&(from, to)| (to, from))
                .collect();
            let mut path = Vec::new();
            let mut positions = BTreeMap::new();
            let mut node = start;
            loop {
                if let Some(first) = positions.insert(node, path.len()) {
                    path.push(node);
                    let cycle = &mut path[first..];
                    cycle.reverse();
                    let nodes = cycle
                        .iter()
                        .map(|node| format!("{node:?}"))
                        .collect::<Vec<_>>();
                    return Err(Error::from_diagnostic(
                        BuildDiagnostic::new(
                            DiagnosticCode::PlanCycle,
                            format!("core.fixed.v1 dependencies {cycle:?}"),
                        )
                        .with_expected("无环的阶段依赖图")
                        .with_actual(nodes.join(" -> "))
                        .with_context("plan_version", plan.planner_version.to_string()),
                    ));
                }
                path.push(node);
                node = predecessors[&node];
            }
        }
        return Err(invalid(format!(
            "edge differs from core.fixed.v1: {edge:?}"
        )));
    }
    Ok(plan)
}
