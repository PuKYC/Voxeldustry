//! S08：在真实求值和提交之间破坏最后一个槽，前面的有效输出也不能泄漏。
use super::*;
use crate::gameplay::{DeathPlugin, EngineSetPlugin};
use game_engine::rules::{Condition, Program, Rule};

fn candidate() -> App {
    let rule = |name: &str, attribute| Rule {
        id: format!("probe:{name}"),
        enabled: true,
        phase: Phase::PreCombat,
        priority: 0,
        when: Condition { attribute, lte: 10 },
        trigger: Trigger::OnEnter,
        actions: vec![Action::Damage { amount: 1 }],
    };
    let program = Program::compile(vec![
        rule("health", Attribute::Health),
        rule("hunger", Attribute::Hunger),
    ])
    .unwrap();
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .insert_resource(PreparedRules::new(program, true))
        .add_plugins((EngineSetPlugin, DeathPlugin));
    assert_eq!(app.world().resource::<Frame>().slots.len(), 2);
    app
}

#[test]
fn empty_results_are_valid_and_slots_can_be_reused() {
    let mut app = candidate();
    let world = app.world_mut();
    world.run_schedule(FixedUpdate);
    assert!(world.resource::<RuleFault>().0.is_none());
    let target = world
        .spawn((
            StableEntityId(1),
            ExactHealth::full(10),
            Hunger::new(0, 10).unwrap(),
        ))
        .id();
    world.run_schedule(FixedUpdate);
    assert!(world.resource::<RuleFault>().0.is_none());
    assert_eq!(world.get::<ExactHealth>(target).unwrap().current, 8);
    let metrics = world.resource::<RuleMetrics>();
    assert_eq!((metrics.candidates, metrics.peak_queue), (2, 2));
    assert_eq!((metrics.commands, metrics.committed), (2, 2));
    world.run_schedule(FixedUpdate);
    let metrics = world.resource::<RuleMetrics>();
    assert_eq!(metrics.tick, 3);
    assert_eq!((metrics.commands, metrics.committed), (0, 0));
}

#[derive(Clone, Copy)]
enum Fault {
    Missing,
    Duplicate,
    WrongTick,
    WrongPhase,
    WrongBatch,
}

#[test]
fn invalid_publication_rejects_all_batches_before_domain_commit() {
    for (fault, reason) in [
        (Fault::Missing, "missing batch"),
        (Fault::Duplicate, "duplicate batch"),
        (Fault::WrongTick, "epoch mismatch"),
        (Fault::WrongPhase, "epoch mismatch"),
        (Fault::WrongBatch, "epoch mismatch"),
    ] {
        let mut app = candidate();
        let inject = move |mut frame: ResMut<Frame>| {
            let slot = frame.slots.last_mut().unwrap();
            let mut output = slot.output.take().unwrap();
            match fault {
                Fault::Missing => return,
                Fault::Duplicate => slot.publish(Publication {
                    batch: output.batch,
                    epoch: output.epoch,
                    result: Ok(Vec::new()),
                }),
                Fault::WrongTick => output.epoch.0 -= 1,
                Fault::WrongPhase => output.epoch.1 = Phase::Reaction,
                Fault::WrongBatch => output.batch ^= 1,
            }
            slot.publish(output);
        };
        app.add_systems(
            FixedUpdate,
            inject
                .after(Evaluate(Phase::PreCombat))
                .after(RuleBatchSet(1))
                .before(commit::<true>)
                .run_if(is_authority),
        );
        let world = app.world_mut();
        let entity = world
            .spawn((
                StableEntityId(42),
                ExactHealth::full(10),
                Hunger::new(0, 10).unwrap(),
            ))
            .id();
        world.run_schedule(FixedUpdate);
        assert!(world
            .resource::<RuleFault>()
            .0
            .as_deref()
            .unwrap()
            .contains(reason));
        world.run_schedule(FixedUpdate);
        assert_eq!(world.resource::<RuleTick>().0, 1);
        assert!(world.resource::<State>().active.is_empty());
        assert!(world.resource::<Messages<DamageEvent>>().is_empty());
        assert_eq!(world.get::<ExactHealth>(entity).unwrap().current, 10);
    }
}
