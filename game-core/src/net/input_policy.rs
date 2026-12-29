//! Server-side sampling and input validation.
//!
//! Only a fresh sample advances the client input watermark. Rejected messages
//! never advance `Inbox::last`, so an out-of-window jump cannot lock out the
//! normal stream that follows it.
use std::sync::LazyLock;

use game_engine::input::raw::MAX_LOOK_DELTA;
use game_engine::input::ResolvedActions;
use game_engine::math::FixedPoint;

use super::{
    tick_delta, ClientInput, Inbox, InputRejection, PlayerInput, ServerInputStats,
    INPUT_HOLD_TICKS, INPUT_INITIAL_LEAD, INPUT_LEAD_PER_STEP, INPUT_MAX_LEAD,
    INPUT_RECEIVE_BUDGET, QUEUE_LIMIT,
};
use crate::input::actions::{mask_of_names, ActionDef, ACTION_TABLE, MAX_INPUT_CHANNELS};

static CONTINUOUS: LazyLock<u64> = LazyLock::new(|| {
    mask_of_names([
        "move_left",
        "move_right",
        "move_back",
        "move_forward",
        "sprint",
        "glide",
        "crouch",
    ])
});

static CORE_ACTIONS: LazyLock<u64> = LazyLock::new(|| action_mask_from(ACTION_TABLE));

fn action_mask_from(table: &[ActionDef]) -> u64 {
    table
        .iter()
        .filter(|def| def.channel_bit < MAX_INPUT_CHANNELS)
        .fold(0u64, |mask, def| mask | (1u64 << def.channel_bit))
}

pub(super) fn action_mask(resolved: Option<&ResolvedActions>) -> u64 {
    match resolved {
        Some(resolved) => action_mask_from(resolved.table()),
        None => *CORE_ACTIONS,
    }
}

fn look_limit() -> FixedPoint {
    FixedPoint::from_num(MAX_LOOK_DELTA) / FixedPoint::from_num(1000)
}

fn sanitize(mut input: PlayerInput) -> PlayerInput {
    let one = FixedPoint::from_num(1);
    let look = look_limit();
    input.move_x = input.move_x.clamp(-one, one);
    input.move_y = input.move_y.clamp(-one, one);
    input.look_yaw = input.look_yaw.clamp(-look, look);
    input.look_pitch = input.look_pitch.clamp(-look, look);
    input
}

impl Inbox {
    fn accept(&mut self, msg: ClientInput, actions: u64) -> Result<bool, InputRejection> {
        let masks = msg.input.held | msg.input.pressed | msg.input.released;
        if masks & !actions != 0 {
            return Err(InputRejection::Action);
        }
        let cost = if let Some(last) = self.last {
            let delta = tick_delta(msg.tick, last);
            if delta <= 0 {
                return Err(InputRejection::Stale);
            }
            let cost = delta as u32;
            if cost > self.lead_balance {
                return Err(InputRejection::Window);
            }
            cost
        } else {
            self.lead_balance = INPUT_INITIAL_LEAD;
            0
        };
        self.lead_balance -= cost;
        self.last = Some(msg.tick);
        let overflow = self.queue.len() == QUEUE_LIMIT;
        if overflow {
            self.queue.pop_front();
        }
        self.queue.push_back(msg);
        Ok(overflow)
    }

    /// Legacy queue helper used by focused queue tests. Per-step receive budget
    /// is enforced by `receive`, which runs only for authorized connections.
    #[cfg(test)]
    pub(super) fn push(&mut self, msg: ClientInput) -> bool {
        self.accept(msg, *CORE_ACTIONS).unwrap_or(false)
    }

    pub(super) fn receive(
        &mut self,
        msg: ClientInput,
        actions: u64,
    ) -> Result<bool, InputRejection> {
        self.budget_used = self.budget_used.saturating_add(1);
        if self.budget_used > INPUT_RECEIVE_BUDGET {
            return Err(InputRejection::Budget);
        }
        self.accept(msg, actions)
    }

    pub(super) fn end_fixed_step(&mut self) {
        self.budget_used = 0;
        if self.last.is_some() {
            self.lead_balance = self
                .lead_balance
                .saturating_add(INPUT_LEAD_PER_STEP)
                .min(INPUT_MAX_LEAD);
        }
    }

    pub(super) fn sample(&mut self, stats: &mut ServerInputStats) -> PlayerInput {
        let fresh = self.queue.pop_front();
        let input = if let Some(msg) = fresh {
            self.ack = Some(msg.tick);
            self.hold_left = INPUT_HOLD_TICKS;
            msg.input
        } else if self.hold_left != 0 {
            self.hold_left -= 1;
            self.continuous
        } else {
            return PlayerInput::NONE;
        };
        let result = sanitize(input);
        self.continuous = PlayerInput {
            move_x: result.move_x,
            move_y: result.move_y,
            held: result.held & *CONTINUOUS,
            ..PlayerInput::NONE
        };
        if fresh.is_none() && result != PlayerInput::NONE {
            stats.held_ticks = stats.held_ticks.saturating_add(1);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::{consume_inputs, receive_inputs, ClientInput, Incoming, NetworkPlayer};
    use bevy::prelude::*;
    use bevy_replicon::prelude::*;

    #[test]
    fn duplicate_binding_between_receive_and_step_discards_the_sample() {
        let mut app = App::new();
        app.add_plugins(crate::actor::CoreActorPlugin)
            .init_resource::<Incoming>()
            .init_resource::<ServerInputStats>()
            .add_message::<FromClient<ClientInput>>()
            .add_systems(PreUpdate, receive_inputs)
            .add_systems(FixedPreUpdate, consume_inputs);
        let world = app.world_mut();
        let client = world.spawn(AuthorizedClient).id();
        let avatar = world
            .spawn((NetworkPlayer { client }, PlayerInput::default()))
            .id();
        let archetype = world
            .resource::<game_engine::actor::ActorRuntime>()
            .archetype_id("player")
            .unwrap();
        crate::actor::attach_actor(world, avatar, archetype).unwrap();
        let input = PlayerInput {
            move_x: FixedPoint::from_num(1),
            ..PlayerInput::NONE
        };
        world.write_message(FromClient {
            client_id: ClientId::Client(client),
            message: ClientInput { tick: 7, input },
        });
        world.run_schedule(PreUpdate);
        assert_eq!(world.resource::<Incoming>().0[&client].queue.len(), 1);
        let duplicate = world.spawn(NetworkPlayer { client }).id();
        world.run_schedule(FixedPreUpdate);
        assert!(world.resource::<Incoming>().0.is_empty());
        assert_eq!(
            *world.get::<PlayerInput>(avatar).unwrap(),
            PlayerInput::NONE
        );
        world.despawn(duplicate);
        world.run_schedule(FixedPreUpdate);
        assert_eq!(
            *world.get::<PlayerInput>(avatar).unwrap(),
            PlayerInput::NONE
        );
    }

    #[test]
    fn clamp_axes_without_changing_edges_or_look() {
        let input = PlayerInput {
            move_x: FixedPoint::from_num(-4),
            move_y: FixedPoint::from_num(3),
            pressed: 16,
            look_yaw: FixedPoint::from_num(1),
            ..PlayerInput::NONE
        };
        assert_eq!(
            sanitize(input),
            PlayerInput {
                move_x: FixedPoint::from_num(-1),
                move_y: FixedPoint::from_num(1),
                ..input
            }
        );
    }

    #[test]
    fn clamp_look_deltas_to_protocol_range() {
        let limit = look_limit();
        let input = PlayerInput {
            look_yaw: FixedPoint::from_num(9999),
            look_pitch: FixedPoint::from_num(-9999),
            ..PlayerInput::NONE
        };
        let result = sanitize(input);
        assert_eq!(result.look_yaw, limit);
        assert_eq!(result.look_pitch, -limit);
        assert_eq!(result.move_x, FixedPoint::from_num(0));

        let in_range = PlayerInput {
            look_yaw: FixedPoint::from_num(-1),
            look_pitch: FixedPoint::from_num(1),
            ..PlayerInput::NONE
        };
        assert_eq!(sanitize(in_range), in_range);
    }
}
