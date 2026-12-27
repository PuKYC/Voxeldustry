use super::*;
use crate::rules::{
    source::{rules_checksum_v1, rules_checksum_v2},
    RuleTick,
};
use game_engine::actor::ActorProducerParts;

fn sent(accepted: u64, sequence: u64) -> PendingDeath {
    PendingDeath {
        accepted,
        delivery: Delivery::Sent(ActorOrder {
            producer: 7,
            sequence,
        }),
    }
}

fn queued(accepted: u64) -> PendingDeath {
    PendingDeath {
        accepted,
        delivery: Delivery::Queued,
    }
}

fn state(pending_tick: u64, producer_sequence: u64, record: Option<PendingDeath>) -> World {
    let mut world = World::new();
    world.insert_resource(RuleTick(10));
    world.insert_resource(Deaths { count: 2 });
    world.insert_resource(DeathProducer(
        ActorProducer::from_parts(ActorProducerParts::new(7, producer_sequence)).unwrap(),
    ));
    let entity = world
        .spawn((StableEntityId(42), ExactHealth { current: 0, max: 2 }))
        .id();
    let mut entries = BTreeMap::new();
    if let Some(record) = record {
        world.entity_mut(entity).insert(PendingDespawn);
        entries.insert((Some(42), entity), record);
    }
    world.insert_resource(PendingDeaths {
        tick: pending_tick,
        entries,
    });
    world
}

#[test]
fn full_checksum_covers_pending_death_acceptance_delivery_and_orders() {
    let mut base = state(10, 4, Some(sent(8, 0)));
    let v1_base = rules_checksum_v1(&mut base);
    let v2_base = rules_checksum_v2(&mut base);

    for mut changed in [
        state(10, 4, Some(sent(9, 0))),
        state(10, 4, Some(sent(8, 1))),
        state(10, 5, Some(sent(8, 0))),
        state(11, 4, Some(sent(8, 0))),
    ] {
        assert_eq!(rules_checksum_v1(&mut changed), v1_base);
        assert_ne!(rules_checksum_v2(&mut changed), v2_base);
    }

    let mut queued_world = state(10, 4, Some(queued(10)));
    let mut queued_again = state(10, 4, Some(queued(10)));
    assert_eq!(
        rules_checksum_v2(&mut queued_world),
        rules_checksum_v2(&mut queued_again)
    );
    assert_ne!(rules_checksum_v2(&mut queued_world), v2_base);
    assert_eq!(rules_checksum_v1(&mut queued_world), v1_base);

    let mut sent_world = state(10, 4, Some(sent(9, 0)));
    assert_eq!(
        rules_checksum_v1(&mut queued_world),
        rules_checksum_v1(&mut sent_world)
    );
    assert_ne!(
        rules_checksum_v2(&mut queued_world),
        rules_checksum_v2(&mut sent_world)
    );
}

#[test]
fn full_checksum_covers_empty_death_queue_tick_and_producer_sequence() {
    let mut base = state(10, 4, None);
    let v1_base = rules_checksum_v1(&mut base);
    let v2_base = rules_checksum_v2(&mut base);

    for mut changed in [state(11, 4, None), state(10, 5, None)] {
        assert_eq!(rules_checksum_v1(&mut changed), v1_base);
        assert_ne!(rules_checksum_v2(&mut changed), v2_base);
    }
}

#[test]
fn full_checksum_is_defined_without_death_runtime() {
    let mut world = World::new();
    world.spawn(StableEntityId(1));
    let v1 = rules_checksum_v1(&mut world);
    let v2 = rules_checksum_v2(&mut world);
    assert_eq!(v1, rules_checksum_v1(&mut world));
    assert_eq!(v2, rules_checksum_v2(&mut world));
}
