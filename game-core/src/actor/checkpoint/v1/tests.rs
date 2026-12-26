use super::*;

fn action() -> ActionIntent {
    ActionIntent {
        ability: AbilityId::from_raw(12),
        instance: ActionInstanceId::from_raw(u64::MAX - 1),
        phase: AbilityPhase::Executing,
    }
}

fn source() -> PermissionSource {
    PermissionSource {
        grant_states: vec![StateKey::from_raw(1)],
        block_states: vec![StateKey::from_raw(2)],
        grant_capabilities: vec![CapabilityId::from_raw(3)],
        block_capabilities: vec![CapabilityId::from_raw(4)],
        modifiers: MovementModifiers {
            speed_multiplier: 1.25,
            movement_locked: true,
        },
    }
}

fn actor_parts() -> ActorParts {
    let mut machine = ActorMachineParts::new();
    machine.config = vec![StateKey::from_raw(5), StateKey::from_raw(2)];
    machine.context.intents.action = Some(action());
    machine.context.intents.movement = MovementIntent::Swim;
    machine.context.last_action = action().instance.raw();
    machine.next_seq = 7;
    let phase = |next| ActorTimerEvent::AbilityPhase {
        instance: action().instance,
        next,
    };
    for (key, event) in [
        (
            TimerKey::Builtin(TimerId(4)),
            ActorTimerEvent::Builtin(TimerId(4)),
        ),
        (TimerKey::Id("结束".into()), phase(None)),
        (TimerKey::Seq(5), phase(Some(AbilityPhase::Recovering))),
        (TimerKey::Seq(6), ActorTimerEvent::Raise(ActorEvent::Die)),
    ] {
        machine.timers.push(ActorTimerParts {
            key,
            delay: Duration::new(1, 123),
            event,
        });
    }
    let mut actor = ActorParts::new(ArchetypeId::from_raw(7), machine);
    actor.spawn_tick = 19;
    actor
        .permissions
        .sources
        .push(PermissionSourceParts::new(SourceToken(6), source()));
    actor
}

fn attributes() -> AttributeParts {
    let mut parts = AttributeParts::new();
    let id = AttributeId::from_raw(1);
    parts.values = vec![
        AttributeValueParts::new(AttributeId::from_raw(0), -0.0, None),
        AttributeValueParts::new(id, 1.23, Some(f32::MIN_POSITIVE)),
    ];
    for op in [
        ModifierOp::Add(-2.3),
        ModifierOp::AddPercent(0.3),
        ModifierOp::Multiply(1.7),
        ModifierOp::Override(3.0),
    ] {
        parts
            .modifiers
            .push(AttributeModifierParts::new(SourceToken(3), id, op).priority(-5));
    }
    parts.dirty.push(id);
    parts
}

fn inbox(target: StableEntityId) -> Vec<InboxParts<StableEntityId>> {
    let order = |sequence| ActorOrder {
        producer: 2,
        sequence,
    };
    let mut messages = vec![
        InboxParts::Capability(
            target,
            order(0),
            CapabilityUpdate::Set(SourceToken(3), source()),
        ),
        InboxParts::Capability(target, order(1), CapabilityUpdate::Remove(SourceToken(4))),
    ];
    for event in [
        ActorEvent::Move,
        ActorEvent::Stop,
        ActorEvent::Fly,
        ActorEvent::Land,
        ActorEvent::Swim,
        ActorEvent::LeaveWater,
        ActorEvent::RequestAbility(action().ability),
        ActorEvent::CancelAbility,
        ActorEvent::Die,
        ActorEvent::Revive,
        ActorEvent::Custom {
            id: EventId::from_raw(3),
            payload: u64::MAX,
        },
    ] {
        messages.push(InboxParts::Actor(
            target,
            order(messages.len() as u64),
            event,
        ));
    }
    messages
}

// 合成 Parts 只验证格式；实际状态图由独立 World 续跑测试覆盖。
fn checkpoint() -> ActorCheckpoint {
    let id = StableEntityId(u64::MAX);
    let other = StableEntityId(1);
    let mut runtime = RuntimeParts::new(42, ExtensionIdAllocatorParts::new(4, 10));
    runtime.fixed_timestep = Duration::from_nanos(16_666_667);
    runtime.inbox = inbox(other);
    runtime.initial = vec![
        (id, ActorEffect::Movement(MovementIntent::Idle)),
        (id, ActorEffect::Movement(MovementIntent::Run)),
        (id, ActorEffect::Movement(MovementIntent::Fly)),
        (
            id,
            ActorEffect::ActionStarted(ActionIntent {
                phase: AbilityPhase::Preparing,
                ..action()
            }),
        ),
        (id, ActorEffect::ActionPhaseChanged(action())),
        (id, ActorEffect::ActionExecuted(action())),
        (id, ActorEffect::ActionStopped(action())),
        (other, ActorEffect::Signal(u64::MAX)),
    ];
    let actor = actor_parts();
    for timer in &actor.machine.timers {
        runtime.timers.entries.push(TimerQueueEntryParts {
            target: id,
            key: timer.key.clone(),
            remaining_ticks: 27,
        });
    }
    let mut parts = WorldParts::new("test", runtime);
    let mut first = EntityParts::new(id);
    first.actor = Some(actor);
    first.tags = Some(TagParts::new());
    let mut second = EntityParts::new(other);
    second.attributes = Some(attributes());
    let mut tags = TagParts::new();
    tags.contributions.push(TagContributionParts::new(
        SourceToken(8),
        [TagId::from_raw(5), TagId::from_raw(1)],
    ));
    second.tags = Some(tags);
    parts.entities = vec![first, second];
    ActorCheckpoint {
        parts: Some(parts),
        inputs: BTreeMap::from([(9, ActorProducerParts::new(2, 20))]),
    }
}

#[test]
fn all_enabled_parts_round_trip_in_original_order() {
    let saved = checkpoint();
    let bytes = saved.encode_v1().unwrap();
    let decoded = ActorCheckpoint::decode_v1(&bytes).unwrap();
    assert_eq!(decoded, saved);
    assert_eq!(decoded.encode_v1().unwrap(), bytes);
}

#[test]
fn rejects_unknown_version_truncation_and_duplicate_keys() {
    assert!(ActorCheckpoint::decode_v1(br#"{"V2":"Absent"}"#).is_err());
    let bytes = checkpoint().encode_v1().unwrap();
    assert!(ActorCheckpoint::decode_v1(&bytes[..bytes.len() - 1]).is_err());
    for field in ["entities", "inputs"] {
        let mut data: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let items = data["V1"]["Present"][field].as_array_mut().unwrap();
        items.push(items[0].clone());
        let bytes = serde_json::to_vec(&data).unwrap();
        assert!(ActorCheckpoint::decode_v1(&bytes)
            .unwrap_err()
            .contains("duplicate"));
    }
}
