//! 常驻主体的运动与控制状态。瞬时按键和视角增量不跨磁盘重放。
use super::*;
use crate::{
    gameplay::{Facing, Velocity},
    input::{
        control::{ControlledBy, InputSourceId, LocalPlayer},
        snapshot::PlayerInput,
    },
};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Participant {
    pose: Option<([f32; 3], [f32; 4], [f32; 3])>,
    velocity: Option<[f32; 3]>,
    facing: Option<[f32; 2]>,
    local: bool,
    source: Option<u64>,
    input: Option<PlayerInput>,
}

impl Participant {
    pub(super) fn capture(world: &World, e: Entity) -> Option<Self> {
        if world.get::<ExactHealth>(e).is_none()
            && world.get::<Hunger>(e).is_none()
            && world.get::<game_engine::actor::ActorInstance>(e).is_none()
        {
            return None;
        }
        Some(Self {
            pose: world.get::<Transform>(e).map(|p| {
                (
                    p.translation.to_array(),
                    p.rotation.to_array(),
                    p.scale.to_array(),
                )
            }),
            velocity: world.get::<Velocity>(e).map(|v| v.linear.to_array()),
            facing: world.get::<Facing>(e).map(|f| [f.yaw, f.pitch]),
            local: world.get::<LocalPlayer>(e).is_some(),
            source: world.get::<ControlledBy>(e).map(|c| c.source.0),
            input: world.get::<PlayerInput>(e).copied(),
        })
    }

    pub(super) fn validate(&self) -> Result<(), String> {
        if let Some((pos, rot, size)) = self.pose {
            let pose = Transform {
                translation: Vec3::from_array(pos),
                rotation: Quat::from_array(rot),
                scale: Vec3::from_array(size),
            };
            if !pose.translation.is_finite()
                || !pose.rotation.is_normalized()
                || !pose.scale.is_finite()
            {
                return Err("invalid rule subject pose".into());
            }
        }
        if self
            .velocity
            .is_some_and(|velocity| !Vec3::from_array(velocity).is_finite())
        {
            return Err("invalid rule subject velocity".into());
        }
        if self
            .facing
            .is_some_and(|[yaw, pitch]| !yaw.is_finite() || !pitch.is_finite())
        {
            return Err("invalid rule subject facing".into());
        }
        Ok(())
    }

    pub(super) fn install(self, target: &mut EntityWorldMut, disk: bool) -> Result<(), String> {
        self.validate()?;
        if let Some((pos, rot, size)) = self.pose {
            let pose = Transform {
                translation: Vec3::from_array(pos),
                rotation: Quat::from_array(rot),
                scale: Vec3::from_array(size),
            };
            target.insert(pose);
        }
        if let Some(velocity) = self.velocity {
            target.insert(Velocity {
                linear: Vec3::from_array(velocity),
            });
        }
        if let Some([yaw, pitch]) = self.facing {
            target.insert(Facing { yaw, pitch });
        }
        if let Some(source) = self.source {
            target.insert(ControlledBy {
                source: InputSourceId(source),
            });
        }
        if let Some(input) = self.input {
            target.insert(if disk { PlayerInput::NONE } else { input });
        }
        if self.local {
            target.insert(LocalPlayer);
        }
        Ok(())
    }
}
