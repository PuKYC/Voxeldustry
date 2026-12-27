//! S09：保存的 `Plan::edges()`/`batches()` 必须实际变成固定步调度约束。
use super::*;
use crate::gameplay::{DeathPlugin, EngineSetPlugin};
use crate::privacy::ExactHealth;
use crate::rules::{Condition, Program, Rule, SimulationRole};
use bevy::ecs::schedule::{InternedSystemSet, NodeId};
use game_engine::identity::StableEntityId;
use std::collections::BTreeSet;
use std::sync::Mutex;

fn damage_rule(id: &str, attribute: Attribute, trigger: Trigger) -> Rule {
    Rule {
        id: id.into(),
        enabled: true,
        phase: Phase::PreCombat,
        priority: 0,
        when: Condition { attribute, lte: 10 },
        trigger,
        actions: vec![Action::Damage { amount: 1 }],
    }
}

fn death_rule() -> Rule {
    Rule {
        id: "core:death".into(),
        enabled: true,
        phase: Phase::Reaction,
        priority: 0,
        when: Condition {
            attribute: Attribute::Health,
            lte: 0,
        },
        trigger: Trigger::OnEnter,
        actions: vec![Action::RequestDeath],
    }
}

fn multi_batch_rules() -> PreparedRules {
    let program = Program::compile(vec![
        damage_rule("probe:health_enter", Attribute::Health, Trigger::OnEnter),
        damage_rule(
            "probe:health_interval",
            Attribute::Health,
            Trigger::Interval { ticks: 5 },
        ),
        damage_rule("probe:hunger_enter", Attribute::Hunger, Trigger::OnEnter),
        death_rule(),
    ])
    .unwrap();
    PreparedRules::new(program, true)
}

fn make_app(prepared: PreparedRules) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .insert_resource(SimulationRole::OfflineAuthority)
        .insert_resource(prepared)
        .add_plugins((EngineSetPlugin, DeathPlugin));
    app
}

#[derive(Resource, Default)]
struct ProbeLog(Mutex<Vec<u32>>);

impl ProbeLog {
    fn record(&self, tag: u32) {
        self.0.lock().unwrap().push(tag);
    }

    fn take(&self) -> Vec<u32> {
        self.0.lock().unwrap().clone()
    }
}

macro_rules! probe {
    ($tag:expr) => {
        (move |log: Res<ProbeLog>| log.record($tag))
    };
}

fn set_node(app: &App, set: InternedSystemSet) -> NodeId {
    let graph = app.get_schedule(FixedUpdate).unwrap().graph();
    let key = graph
        .system_sets
        .get_key(set)
        .expect("scheduled set must be registered");
    NodeId::Set(key)
}

fn reaches(app: &App, from: NodeId, to: NodeId) -> bool {
    let graph = app.get_schedule(FixedUpdate).unwrap().graph().dependency();
    let mut stack = vec![from];
    let mut seen = BTreeSet::new();
    while let Some(node) = stack.pop() {
        if node == to {
            return true;
        }
        if !seen.insert(node) {
            continue;
        }
        stack.extend(graph.neighbors(node));
    }
    false
}

#[test]
fn every_saved_edge_is_mapped_and_host_anchors_reject_unknown_batches() {
    let rules = multi_batch_rules();
    let batch_ids: BTreeSet<_> = rules.plan().batches().iter().map(|b| b.id).collect();
    let edges = saved_edges(&rules, &batch_ids).unwrap();
    assert_eq!(edges.len(), rules.plan().edges().len());

    use crate::rules::Node::*;
    assert_eq!(
        schedule_set(ObservePre, &batch_ids).unwrap(),
        RuleAnchor::ObservePre.intern()
    );
    assert_eq!(
        schedule_set(CommitDamage, &batch_ids).unwrap(),
        RuleAnchor::CommitDamage.intern()
    );
    assert_eq!(
        schedule_set(ApplyDamage, &batch_ids).unwrap(),
        GameplaySet::Combat.intern()
    );
    assert_eq!(
        schedule_set(ObserveHealth, &batch_ids).unwrap(),
        RuleAnchor::ObserveHealth.intern()
    );
    assert_eq!(
        schedule_set(CommitDeath, &batch_ids).unwrap(),
        RuleAnchor::CommitDeath.intern()
    );
    assert_eq!(
        schedule_set(Cleanup, &batch_ids).unwrap(),
        GameplaySet::Cleanup.intern()
    );
    for id in 0..=3 {
        assert_eq!(
            schedule_set(Batch(id), &batch_ids).unwrap(),
            RuleBatchSet(id).intern()
        );
    }
    let error = schedule_set(Batch(99), &batch_ids).unwrap_err();
    assert!(error.contains("batch/99"), "{error}");
}

#[test]
fn saved_edges_order_anchors_without_serializing_sibling_batches() {
    let rules = multi_batch_rules();
    let batches: Vec<_> = rules
        .plan()
        .batches()
        .iter()
        .map(|batch| (batch.id, batch.phase))
        .collect();
    let pre: Vec<_> = batches
        .iter()
        .filter_map(|&(id, phase)| (phase == Phase::PreCombat).then_some(id))
        .collect();
    let reaction: Vec<_> = batches
        .iter()
        .filter_map(|&(id, phase)| (phase == Phase::Reaction).then_some(id))
        .collect();
    assert!(
        pre.len() >= 2,
        "fixture must create independent pre batches"
    );
    assert_eq!(reaction.len(), 1);
    let reaction = reaction[0];

    let mut app = make_app(rules.clone());
    app.insert_resource(ProbeLog::default());
    let mut observe_probe = probe!(0)
        .after(RuleAnchor::ObservePre)
        .before(RuleAnchor::CommitDamage);
    for &id in &pre {
        observe_probe = observe_probe.before(RuleBatchSet(id));
    }
    app.add_systems(FixedUpdate, observe_probe);
    for &id in &pre {
        app.add_systems(
            FixedUpdate,
            probe!(10 + id)
                .after(RuleBatchSet(id))
                .before(RuleAnchor::CommitDamage),
        );
    }
    app.add_systems(
        FixedUpdate,
        (
            probe!(20)
                .after(RuleAnchor::CommitDamage)
                .before(GameplaySet::Combat),
            probe!(21)
                .in_set(GameplaySet::Combat)
                .after(RuleAnchor::CommitDamage),
            probe!(22)
                .after(RuleAnchor::ObserveHealth)
                .before(RuleBatchSet(reaction)),
            probe!(23)
                .after(RuleBatchSet(reaction))
                .before(RuleAnchor::CommitDeath),
            probe!(24)
                .after(RuleAnchor::CommitDeath)
                .before(GameplaySet::Cleanup),
            probe!(25)
                .in_set(GameplaySet::Cleanup)
                .after(RuleAnchor::CommitDeath),
        ),
    );

    app.world_mut().spawn((
        StableEntityId(1),
        ExactHealth::full(10),
        Hunger::new(10, 10).unwrap(),
    ));
    app.world_mut().run_schedule(FixedUpdate);
    assert!(app.world().resource::<RuleFault>().0.is_none());
    assert_eq!(app.world().resource::<RuleTick>().0, 1);

    let log = app.world().resource::<ProbeLog>().take();
    assert_eq!(log.first(), Some(&0));
    assert_eq!(log.get(4..), Some([20, 21, 22, 23, 24, 25].as_slice()));
    let mut middle = log[1..4].to_vec();
    middle.sort_unstable();
    let mut expected: Vec<_> = pre.iter().map(|id| 10 + id).collect();
    expected.sort_unstable();
    assert_eq!(middle, expected);

    // 每个保存边都必须能在 Bevy 的真实依赖图中找到对应先后关系。
    let batch_ids: BTreeSet<_> = batches.iter().map(|&(id, _)| id).collect();
    for &(from, to) in rules.plan().edges() {
        let from = schedule_set(from, &batch_ids).unwrap();
        let to = schedule_set(to, &batch_ids).unwrap();
        let from = set_node(&app, from);
        let to = set_node(&app, to);
        assert!(
            reaches(&app, from, to),
            "saved edge {from:?} -> {to:?} is missing from the Bevy schedule"
        );
    }

    // 同一层独立批次之间不得被偷偷加上顺序，保留并行执行空间。
    for (i, &a) in pre.iter().enumerate() {
        for &b in &pre[i + 1..] {
            let a = set_node(&app, RuleBatchSet(a).intern());
            let b = set_node(&app, RuleBatchSet(b).intern());
            assert!(!reaches(&app, a, b), "batch sets must stay independent");
            assert!(!reaches(&app, b, a), "batch sets must stay independent");
        }
    }
}

#[test]
fn empty_phases_keep_direct_observe_commit_edges_and_run() {
    // 只有前期规则：反应阶段为空，保存图直接连接 ObserveHealth -> CommitDeath。
    let program = Program::compile(vec![damage_rule(
        "probe:health_enter",
        Attribute::Health,
        Trigger::OnEnter,
    )])
    .unwrap();
    let rules = PreparedRules::new(program, false);
    assert!(rules.plan().edges().contains(&(
        crate::rules::Node::ObserveHealth,
        crate::rules::Node::CommitDeath
    )));
    let mut app = make_app(rules);
    app.insert_resource(ProbeLog::default());
    app.add_systems(
        FixedUpdate,
        (
            probe!(1)
                .after(RuleAnchor::ObserveHealth)
                .before(RuleAnchor::CommitDeath),
            probe!(2)
                .after(RuleAnchor::CommitDeath)
                .before(GameplaySet::Cleanup),
        ),
    );
    let entity = app
        .world_mut()
        .spawn((StableEntityId(1), ExactHealth::full(10)))
        .id();
    app.world_mut().run_schedule(FixedUpdate);
    assert!(app.world().resource::<RuleFault>().0.is_none());
    assert_eq!(app.world().get::<ExactHealth>(entity).unwrap().current, 9);
    assert_eq!(app.world().resource::<ProbeLog>().take(), [1, 2]);

    // 两个阶段都为空时仍按直接边运行观察、提交与宿主阶段。
    let empty = PreparedRules::new(Program::compile(vec![]).unwrap(), false);
    assert!(empty.plan().batches().is_empty());
    let mut app = make_app(empty);
    app.insert_resource(ProbeLog::default());
    app.add_systems(
        FixedUpdate,
        probe!(3)
            .after(RuleAnchor::ObservePre)
            .before(RuleAnchor::CommitDamage),
    );
    app.world_mut().run_schedule(FixedUpdate);
    assert!(app.world().resource::<RuleFault>().0.is_none());
    assert_eq!(app.world().resource::<RuleTick>().0, 1);
    assert_eq!(app.world().resource::<ProbeLog>().take(), [3]);
}

#[test]
fn unmappable_saved_batch_is_rejected_without_registering_partial_systems() {
    let program = Program::compile(vec![death_rule()]).unwrap();
    let mut rules = PreparedRules::new(program, false);
    std::sync::Arc::get_mut(&mut rules.plan)
        .unwrap()
        .edges
        .insert((
            crate::rules::Node::ObservePre,
            crate::rules::Node::Batch(99),
        ));
    let mut app = make_app(rules);
    app.world_mut().run_schedule(FixedUpdate);
    let fault = app
        .world()
        .resource::<RuleFault>()
        .0
        .clone()
        .expect("unmappable saved edge must reject assembly");
    assert!(fault.contains("batch/99"), "{fault}");
    assert_eq!(app.world().resource::<RuleTick>().0, 0);
    assert!(!app.world().contains_resource::<Frame>());
    assert!(!app.world().contains_resource::<Layout>());
}
