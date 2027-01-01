use super::*;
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

fn encoded(world: &mut World) -> Vec<u8> {
    DeathCheckpoint::capture(world)
        .expect("完整死亡运行时必须可捕获")
        .encode()
        .expect("合法死亡检查点必须可编码")
}

#[test]
fn death_checkpoint_covers_pending_acceptance_delivery_and_orders() {
    let base = encoded(&mut state(10, 4, Some(sent(8, 0))));
    for mut changed in [
        state(10, 4, Some(sent(9, 0))),
        state(10, 4, Some(sent(8, 1))),
        state(10, 5, Some(sent(8, 0))),
        state(11, 4, Some(sent(8, 0))),
    ] {
        assert_ne!(encoded(&mut changed), base);
    }

    let mut queued_world = state(10, 4, Some(queued(10)));
    let mut queued_again = state(10, 4, Some(queued(10)));
    assert_eq!(encoded(&mut queued_world), encoded(&mut queued_again));
    assert_ne!(encoded(&mut queued_world), base);
    let mut sent_world = state(10, 4, Some(sent(9, 0)));
    assert_ne!(encoded(&mut queued_world), encoded(&mut sent_world));
}

#[test]
fn death_checkpoint_covers_empty_queue_tick_and_producer_sequence() {
    let base = encoded(&mut state(10, 4, None));
    for mut changed in [state(11, 4, None), state(10, 5, None)] {
        assert_ne!(encoded(&mut changed), base);
    }
}

#[test]
fn death_checkpoint_requires_complete_death_runtime() {
    let mut world = World::new();
    world.spawn(StableEntityId(1));
    assert!(DeathCheckpoint::capture(&mut world).is_err());
}
