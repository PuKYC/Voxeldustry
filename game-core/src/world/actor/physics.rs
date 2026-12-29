use bevy::prelude::*;
use game_engine::{
    residency::BodyRef,
    voxel::{AngularVelocity, LinearVelocity, PhysicsSystems, Position, RigidBody},
};

use super::{ActorFootprint, ActorMotionGate};

/// 本步开始前的位置：Avian 可能在一步里把刚体推进未准备好的地形。
#[derive(Resource, Default)]
struct StepOrigins(Vec<(Entity, Vec3)>);

type BodiesBeforeStep<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static ActorFootprint,
        Option<&'static BodyRef>,
        &'static Position,
    ),
    With<RigidBody>,
>;

type BodiesAfterStep<'w, 's> = Query<
    'w,
    's,
    (
        &'static ActorFootprint,
        Option<&'static BodyRef>,
        &'static mut Position,
        Option<&'static mut LinearVelocity>,
        Option<&'static mut AngularVelocity>,
    ),
    With<RigidBody>,
>;

fn remember_step_origins(mut origins: ResMut<StepOrigins>, bodies: BodiesBeforeStep) {
    origins.0.clear();
    for (entity, _footprint, _body, position) in &bodies {
        origins.0.push((entity, position.0));
    }
}

/// Avian 会无视输入把刚体位移（重力、接触、冲量）。整条扫掠路径上的区块都仍然
/// 准备好时才能写回位姿，否则退回本步起点并清速度。
///
/// 刻意不用 `RigidBodyDisabled` 暂停：开关刚体会让 Avian 丢掉与静态地形的接触，
/// 重新启用后要好几步才恢复受力，玩家会先掉进地面再被推回来。
fn guard_step_results(
    origins: Res<StepOrigins>,
    mut gate: ActorMotionGate,
    mut bodies: BodiesAfterStep,
) {
    for &(entity, from) in &origins.0 {
        let Ok((footprint, body, mut position, linear, angular)) = bodies.get_mut(entity) else {
            continue;
        };
        if position.0 == from || gate.allows(Some(footprint), body, from, position.0) {
            continue;
        }
        position.0 = from;
        if let Some(mut velocity) = linear {
            *velocity = LinearVelocity::ZERO;
        }
        if let Some(mut velocity) = angular {
            *velocity = AngularVelocity::ZERO;
        }
    }
}

pub(super) fn install(app: &mut App) {
    app.init_resource::<StepOrigins>().add_systems(
        FixedPostUpdate,
        (
            remember_step_origins
                .after(PhysicsSystems::Prepare)
                .before(PhysicsSystems::StepSimulation)
                .run_if(crate::simulation_rules::gate::healthy),
            guard_step_results
                .after(PhysicsSystems::StepSimulation)
                .before(PhysicsSystems::Writeback)
                .run_if(crate::simulation_rules::gate::healthy),
        ),
    );
}
