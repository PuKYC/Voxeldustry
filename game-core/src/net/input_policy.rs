//! Server-side sampling. Only a fresh sample advances the client input watermark.
use std::sync::LazyLock;

use game_engine::math::FixedPoint;

use super::{Inbox, PlayerInput, ServerInputStats, INPUT_HOLD_TICKS};
use crate::input::actions::mask_of_names;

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

fn sanitize(mut input: PlayerInput) -> PlayerInput {
    let one = FixedPoint::from_num(1);
    input.move_x = input.move_x.clamp(-one, one);
    input.move_y = input.move_y.clamp(-one, one);
    input
}

impl Inbox {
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
}
