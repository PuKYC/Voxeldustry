//! 预测 / 回滚绑定。
//!
//! 单人预测 / 回滚链路已实现：
//!
//! - [`Snapshot`]：回滚基线；[`apply_input`] / [`resimulate`]：可脱离 Bevy 单测的纯函数；
//! - [`record_local_history`] / [`PredictionPlugin`]：每逻辑 tick 写历史并挂引擎回滚时钟。
//!
//! 本地位移模型参数 [`MAX_SPEED`] / [`ACCEL`] / [`HISTORY_CAPACITY`] 在此定义，
//! 并与 `dev` 场景共用；输入类型的唯一真值在 [`crate::input::snapshot`]。
//!
//! 网络模式由 `NetPredictionPlugin` 在下一个逻辑 tick 前采纳权威基线并重演输入。

#[cfg(feature = "net")]
mod reconciliation;
#[cfg(feature = "net")]
pub(crate) use reconciliation::MotionHistory;
#[cfg(feature = "net")]
pub use reconciliation::NetPredictionPlugin;

use bevy::prelude::*;

use game_engine::presentation::RenderTransform;
use game_engine::rollback::{
    sample_render_states, RenderHistory, RenderSampleSystems, ReplayContract, ReplaySideEffects,
    ReplayTimestep, RollbackPlugin, RollbackState,
};

use crate::actor::MoveDirection;
use crate::gameplay::{Facing, Velocity, LOOK_SENSITIVITY};
use crate::input::control::LocalPlayer;
use crate::input::snapshot::PlayerInput;
use crate::input::SimulationTick;
use game_engine::actor::{ActorInstance, ActorRuntime, MovementIntent};

/// 预测快照：回滚的基线（参与预测的组件状态）。
#[cfg_attr(feature = "net", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Snapshot {
    #[cfg_attr(feature = "net", serde(with = "vec3_wire"))]
    pub translation: Vec3,
    #[cfg_attr(feature = "net", serde(with = "vec3_wire"))]
    pub velocity: Vec3,
    /// 朝向 yaw（弧度）。移动方向由它决定，回滚重演必须带上，否则重演出的位移会偏。
    /// pitch 不影响位移，不进快照。
    pub yaw: f32,
}

// Keep the packet layout independent of Bevy serialization features.
#[cfg(feature = "net")]
mod vec3_wire {
    use super::Vec3;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    pub fn serialize<S: Serializer>(v: &Vec3, serializer: S) -> Result<S::Ok, S::Error> {
        v.to_array().serialize(serializer)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec3, D::Error> {
        <[f32; 3]>::deserialize(deserializer).map(Vec3::from_array)
    }
}

/// 可验证运动回放契约的稳定模型/字段/依赖名称。
pub const MOTION_TRANSLATION_FIELD: &str = "Snapshot.translation";
pub const MOTION_VELOCITY_FIELD: &str = "Snapshot.velocity";
pub const MOTION_YAW_FIELD: &str = "Snapshot.yaw";
pub const MOTION_MOVE_X_INPUT: &str = "PlayerInput.move_x";
pub const MOTION_MOVE_Y_INPUT: &str = "PlayerInput.move_y";
pub const MOTION_LOOK_YAW_INPUT: &str = "PlayerInput.look_yaw";
pub const MOTION_LOOK_PITCH_INPUT: &str = "PlayerInput.look_pitch";
pub const MOTION_TIMESTEP_DEPENDENCY: &str = "Time<Fixed>";
pub const MOTION_INPUT_BUFFER_DEPENDENCY: &str = "InputBuffer";
pub const MOTION_DECISIONS_DEPENDENCY: &str = "MotionHistory";

/// `Planar` 预测模型：输入驱动位置、速度与 yaw，仅使用已记录的 Actor 运动决策。
pub const MOTION_REPLAY_CONTRACT: ReplayContract = ReplayContract {
    model: "core.motion.planar.v1",
    inputs: &[
        MOTION_MOVE_X_INPUT,
        MOTION_MOVE_Y_INPUT,
        MOTION_LOOK_YAW_INPUT,
        MOTION_LOOK_PITCH_INPUT,
    ],
    fields: &[
        MOTION_TRANSLATION_FIELD,
        MOTION_VELOCITY_FIELD,
        MOTION_YAW_FIELD,
    ],
    dependencies: &[
        MOTION_TIMESTEP_DEPENDENCY,
        MOTION_INPUT_BUFFER_DEPENDENCY,
        MOTION_DECISIONS_DEPENDENCY,
    ],
    timestep: ReplayTimestep::Fixed,
    history_capacity: HISTORY_CAPACITY,
    side_effects: ReplaySideEffects::None,
};

/// `ServerOnly` 预测模型：位置与速度完全服从权威快照，仅允许预测本地 yaw。
#[cfg(feature = "net")]
pub const SERVER_ONLY_REPLAY_CONTRACT: ReplayContract = ReplayContract {
    model: "core.motion.server_only.v1",
    inputs: &[MOTION_LOOK_YAW_INPUT, MOTION_LOOK_PITCH_INPUT],
    fields: &[MOTION_YAW_FIELD],
    dependencies: &[
        MOTION_TIMESTEP_DEPENDENCY,
        MOTION_INPUT_BUFFER_DEPENDENCY,
        MOTION_DECISIONS_DEPENDENCY,
    ],
    timestep: ReplayTimestep::Fixed,
    history_capacity: HISTORY_CAPACITY,
    side_effects: ReplaySideEffects::None,
};

#[cfg(feature = "net")]
pub fn motion_replay_contract(motion: crate::net::AvatarMotion) -> Option<&'static ReplayContract> {
    match motion {
        crate::net::AvatarMotion::Planar => Some(&MOTION_REPLAY_CONTRACT),
        crate::net::AvatarMotion::ServerOnly => Some(&SERVER_ONLY_REPLAY_CONTRACT),
    }
}

/// 只把契约允许的字段从预测结果写回；未授权字段保持权威基线。
#[cfg(feature = "net")]
pub(crate) fn restrict_to_replay_fields(
    contract: &ReplayContract,
    baseline: Snapshot,
    predicted: Snapshot,
) -> Snapshot {
    Snapshot {
        translation: if contract.allows_field(MOTION_TRANSLATION_FIELD) {
            predicted.translation
        } else {
            baseline.translation
        },
        velocity: if contract.allows_field(MOTION_VELOCITY_FIELD) {
            predicted.velocity
        } else {
            baseline.velocity
        },
        yaw: if contract.allows_field(MOTION_YAW_FIELD) {
            predicted.yaw
        } else {
            baseline.yaw
        },
    }
}

fn finite_vec3(value: Vec3) -> Vec3 {
    if value.is_finite() {
        value
    } else {
        Vec3::ZERO
    }
}

impl Snapshot {
    pub fn is_finite(&self) -> bool {
        self.translation.is_finite() && self.velocity.is_finite() && self.yaw.is_finite()
    }

    pub(crate) fn sanitized(self) -> Self {
        Self {
            translation: finite_vec3(self.translation),
            velocity: finite_vec3(self.velocity),
            yaw: if self.yaw.is_finite() { self.yaw } else { 0.0 },
        }
    }

    /// 推进一个 tick：先按本 tick 的视角增量转 yaw，再用新 yaw 移动
    /// （与运行期 `facing_system`（Simulate）先于移动（Motion）的顺序一致）。
    pub fn advance(self, input: &PlayerInput, max_speed: f32, accel: f32, dt: f32) -> Self {
        if MOTION_REPLAY_CONTRACT.validate_timestep(dt).is_err()
            || !max_speed.is_finite()
            || !accel.is_finite()
        {
            return self.sanitized();
        }
        let yaw = self.with_look(input).yaw;
        let (translation, velocity) = apply_input(
            self.translation,
            self.velocity,
            yaw,
            *input,
            max_speed,
            accel,
            dt,
        );
        Self {
            translation,
            velocity,
            yaw,
        }
    }

    fn with_look(self, input: &PlayerInput) -> Self {
        self.with_delta(crate::actor::LookDelta {
            yaw: input.look_yaw,
            pitch: input.look_pitch,
        })
    }

    fn with_delta(mut self, look: crate::actor::LookDelta) -> Self {
        if !self.yaw.is_finite() {
            self.yaw = 0.0;
        }
        let d_yaw = look.yaw.to_num::<f32>();
        // 和 facing_system 一样，不在没有视角输入时折回 yaw。
        if d_yaw != 0.0 || look.pitch.to_bits() != 0 {
            let yaw = Facing {
                yaw: self.yaw,
                pitch: 0.0,
            }
            .turned(-d_yaw * LOOK_SENSITIVITY, 0.0)
            .yaw;
            if yaw.is_finite() {
                self.yaw = yaw;
            }
        }
        self
    }
}

/// 纯函数：把输入应用到状态（带动量的一阶移动模型）。
///
/// 移动在水平面（XZ）上，**相对朝向 `yaw`**：`move_y` = 向前，`move_x` = 向右。
/// yaw = 0 朝 -Z；yaw = +90° 朝 -X（与 `Facing` / Godot Camera3D 一致）。
/// 竖直方向（Y）目标速度恒为 0，不在这里处理跳跃 / 重力。
///
/// `velocity` 朝目标速度靠拢（带动量），再积分到 `translation`。
/// 抽成纯函数，便于脱离 Bevy 做回滚单测。
///
/// 注意：`look_yaw` / `look_pitch` 是增量，由朝向系统累加成 `yaw` 再传进来，
/// 本函数不直接读它们。`sin_cos` 是超越函数，确定性口径同 `drag_decay_factor`：
/// 同平台一致。
pub fn apply_input(
    translation: Vec3,
    velocity: Vec3,
    yaw: f32,
    input: PlayerInput,
    max_speed: f32,
    accel: f32,
    dt: f32,
) -> (Vec3, Vec3) {
    integrate_axis(
        translation,
        velocity,
        yaw,
        Vec2::new(input.move_x.to_num(), input.move_y.to_num()),
        max_speed,
        accel,
        dt,
    )
}

fn integrate_axis(
    translation: Vec3,
    velocity: Vec3,
    yaw: f32,
    axis: Vec2,
    max_speed: f32,
    accel: f32,
    dt: f32,
) -> (Vec3, Vec3) {
    let safe_translation = finite_vec3(translation);
    let safe_velocity = finite_vec3(velocity);
    if !translation.is_finite()
        || !velocity.is_finite()
        || !yaw.is_finite()
        || !axis.is_finite()
        || !max_speed.is_finite()
        || !accel.is_finite()
        || !dt.is_finite()
        || dt <= 0.0
    {
        return (safe_translation, safe_velocity);
    }
    let (sin, cos) = yaw.sin_cos();
    let forward = Vec3::new(-sin, 0.0, -cos);
    let right = Vec3::new(cos, 0.0, -sin);
    let target = (right * axis.x + forward * axis.y) * max_speed;
    let velocity = velocity + (target - velocity) * (accel * dt);
    let translation = translation + velocity * dt;
    if translation.is_finite() && velocity.is_finite() {
        (translation, velocity)
    } else {
        (safe_translation, safe_velocity)
    }
}

/// 从快照 + 输入历史重新模拟（回滚重演，L9 Reconciliation 的核心）。
#[allow(
    dead_code,
    reason = "L9 重演入口：纯函数只有单测覆盖，运行时回滚走 RollbackState::step"
)]
pub fn resimulate(
    start: Snapshot,
    inputs: impl Iterator<Item = (u32, PlayerInput)>,
    max_speed: f32,
    accel: f32,
    dt: f32,
) -> Snapshot {
    let mut state = start;
    for (_tick, input) in inputs {
        state = state.advance(&input, max_speed, accel, dt);
    }
    state
}

#[cfg(feature = "net")]
pub(crate) type LocalMotionFilter = (
    With<LocalPlayer>,
    Without<crate::net::NetworkPlayer>,
    Without<crate::net::ServerDrivenPlayer>,
);
#[cfg(not(feature = "net"))]
pub(crate) type LocalMotionFilter = With<LocalPlayer>;

type ControlledActors<'w, 's, F> = Query<
    'w,
    's,
    (
        &'static mut Transform,
        &'static mut Velocity,
        &'static ActorInstance,
        Option<&'static MoveDirection>,
        Option<&'static Facing>,
        Option<&'static crate::world::actor::ActorFootprint>,
        Option<&'static game_engine::residency::BodyRef>,
    ),
    (F, crate::gameplay::WithoutPlayerCapsule),
>;

/// Both roles consume the Actor movement intent after facing has advanced, once per fixed step.
pub(crate) fn move_controlled_player<F: bevy::ecs::query::QueryFilter>(
    time: Res<Time<Fixed>>,
    runtime: Option<Res<ActorRuntime>>,
    mut query: ControlledActors<F>,
    mut gate: crate::world::actor::ActorMotionGate,
) {
    let dt = time.timestep().as_secs_f32();
    let Some(runtime) = runtime else {
        return;
    };

    for (mut transform, mut velocity, actor, direction, facing, footprint, body) in &mut query {
        let (axis, speed) = actor_motion(actor, &runtime, direction);
        let (translation, new_velocity) = integrate_axis(
            transform.translation,
            velocity.linear,
            facing.map_or(0.0, |f| f.yaw),
            axis,
            speed,
            ACCEL,
            dt,
        );
        if gate.allows(footprint, body, transform.translation, translation) {
            transform.translation = translation;
            velocity.linear = new_velocity;
        } else {
            velocity.linear = Vec3::ZERO;
        }
    }
}

fn actor_motion(
    actor: &ActorInstance,
    runtime: &ActorRuntime,
    direction: Option<&MoveDirection>,
) -> (Vec2, f32) {
    let axis = if actor.fault().is_none()
        && !actor.is_dead(runtime)
        && matches!(
            actor.movement(),
            MovementIntent::Run | MovementIntent::Fly | MovementIntent::Swim
        ) {
        direction.map_or(Vec2::ZERO, |d| d.axis)
    } else {
        Vec2::ZERO
    };
    (axis, actor.modifiers().final_speed(MAX_SPEED))
}

/// 同时装配演示与网络时，只推进一次本地玩家。
pub(crate) struct LocalMotionPlugin;
impl LocalMotionPlugin {
    pub(crate) fn install(app: &mut App) {
        if !app.is_plugin_added::<Self>() {
            app.add_plugins(Self);
        }
    }
}
impl Plugin for LocalMotionPlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(
            FixedUpdate,
            move_controlled_player::<LocalMotionFilter>
                .in_set(crate::gameplay::GameplaySet::Motion),
        );
    }
}

/// 回滚历史容量（tick 数）。业务容量常量，属 game-core。
pub const HISTORY_CAPACITY: usize = 256;

/// 位移模型最大速度（与 demo 的本地玩家一致）。
pub const MAX_SPEED: f32 = 14.0;
/// 位移模型加速度。
pub const ACCEL: f32 = 8.0;

impl RollbackState for Snapshot {
    type Input = PlayerInput;
    type Sample = RenderTransform;

    /// 复用 [apply_input](crate::prediction::apply_input)：位置 f32，同平台确定。
    fn step(&self, input: &Self::Input, dt: f32) -> Self {
        self.advance(input, MAX_SPEED, ACCEL, dt)
    }

    fn sample(&self) -> Self::Sample {
        RenderTransform::from_translation(self.translation).with_yaw(self.yaw)
    }

    fn lerp(a: &Self::Sample, b: &Self::Sample, alpha: f32) -> Self::Sample {
        RenderTransform::lerp(a, b, alpha)
    }

    fn replay_contract() -> Option<&'static ReplayContract> {
        Some(&MOTION_REPLAY_CONTRACT)
    }
}

/// 每个逻辑 tick：从 Transform / Velocity 抽取本地实体的 Snapshot，
/// 写入其 RenderHistory。
///
/// 远端实体只记录收包历史，绝不能用本地 tick 覆盖。
pub fn record_local_history(
    tick: Res<SimulationTick>,
    mut query: Query<(
        &Transform,
        &Velocity,
        Option<&Facing>,
        &mut RenderHistory<Snapshot>,
    )>,
) {
    for (transform, velocity, facing, mut history) in &mut query {
        if history.policy != game_engine::rollback::RenderPolicy::Predicted {
            continue;
        }
        if MOTION_REPLAY_CONTRACT.validate_pure_replay().is_err()
            || MOTION_REPLAY_CONTRACT
                .validate_history_capacity(history.history.capacity())
                .is_err()
        {
            continue;
        }
        let snapshot = Snapshot {
            translation: transform.translation,
            velocity: velocity.linear,
            yaw: facing.map_or(0.0, |f| f.yaw),
        };
        if snapshot.is_finite() {
            history.history.insert(tick.0, snapshot);
        }
    }
}

/// 预测 / 回滚绑定的 core 装配。
///
/// 挂上引擎 RollbackPlugin（时钟 + 命名阶段），并把 Snapshot 的采样器与本地
/// 历史写入系统放进命名阶段。单人路径：全部 Predicted、delay 0、无重演。
pub struct PredictionPlugin;

impl Plugin for PredictionPlugin {
    fn build(&self, app: &mut App) {
        let record = record_local_history
            .before(RenderSampleSystems)
            .run_if(crate::simulation_rules::gate::healthy);
        #[cfg(feature = "physics")]
        let record = record.after(crate::gameplay::physics_player::PhysicsPlayerOutput);
        app.add_plugins(RollbackPlugin).add_systems(
            FixedPostUpdate,
            (
                record,
                sample_render_states::<Snapshot>
                    .in_set(RenderSampleSystems)
                    .run_if(crate::simulation_rules::gate::healthy),
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::snapshot::InputBuffer;
    use game_engine::math::FixedPoint;
    use game_engine::rng::RngState;

    fn sim(start: Snapshot, inputs: impl Iterator<Item = (u32, PlayerInput)>) -> Snapshot {
        let dt = 1.0 / 60.0;
        let max_speed = 10.0;
        let accel = 5.0;
        resimulate(start, inputs, max_speed, accel, dt)
    }

    #[test]
    fn rollback_resimulation_is_deterministic() {
        let dt = 1.0 / 60.0;
        let max_speed = 10.0;
        let accel = 5.0;

        // 用确定性 RNG 生成 100 tick 的输入序列。
        let mut rng = RngState::from_seed(123);
        let mut buffer = InputBuffer::new(256);
        let mut inputs = Vec::new();
        for tick in 0..100u32 {
            let input = PlayerInput {
                move_x: if rng.next_u32().is_multiple_of(2) {
                    FixedPoint::from_num(1)
                } else {
                    FixedPoint::from_num(-1)
                },
                ..PlayerInput::NONE
            };
            buffer.push(tick, input);
            inputs.push((tick, input));
        }

        // 正向模拟 0..100。
        let start = Snapshot {
            translation: Vec3::ZERO,
            velocity: Vec3::ZERO,
            yaw: 0.0,
        };
        let forward = sim(start, inputs.iter().copied());

        // 快照到 tick=50，再回滚重演 50..100。
        let state50 = sim(start, inputs.iter().copied().take(50));
        let rolled_back = resimulate(state50, buffer.inputs_from(50), max_speed, accel, dt);

        assert_eq!(forward, rolled_back, "回滚重演必须与正向模拟逐位一致");
    }

    #[test]
    fn input_buffer_keeps_ring_window() {
        let mut buffer = InputBuffer::new(4);
        for tick in 0..10u32 {
            buffer.push(tick, PlayerInput::NONE);
        }
        // 只保留最近 4 个 tick：6..=9
        let ticks: Vec<u32> = buffer.inputs_from(0).map(|(t, _)| t).collect();
        assert_eq!(ticks, vec![6, 7, 8, 9]);
    }

    #[test]
    fn look_delta_does_not_affect_translation() {
        let dt = 1.0 / 60.0;
        let max_speed = 10.0;
        let accel = 5.0;
        let start = Vec3::ZERO;
        let velocity = Vec3::ZERO;

        let without_look = apply_input(
            start,
            velocity,
            0.0,
            PlayerInput::NONE,
            max_speed,
            accel,
            dt,
        );
        let with_look = apply_input(
            start,
            velocity,
            0.0,
            PlayerInput {
                look_yaw: FixedPoint::from_num(1),
                look_pitch: FixedPoint::from_num(1),
                ..PlayerInput::NONE
            },
            max_speed,
            accel,
            dt,
        );
        assert_eq!(without_look, with_look, "视角输入不得影响位移模型");
    }

    fn forward_input() -> PlayerInput {
        PlayerInput {
            move_y: FixedPoint::from_num(1),
            ..PlayerInput::NONE
        }
    }

    /// 向前（move_y）沿朝向走：yaw=0 → -Z；yaw=+90° → -X。
    #[test]
    fn forward_follows_yaw() {
        let dt = 1.0 / 60.0;
        let (_, v0) = apply_input(Vec3::ZERO, Vec3::ZERO, 0.0, forward_input(), 10.0, 5.0, dt);
        assert!(
            v0.z < 0.0 && v0.x.abs() < 1e-6 && v0.y == 0.0,
            "yaw=0 应朝 -Z：{v0:?}"
        );

        let quarter = std::f32::consts::FRAC_PI_2;
        let (_, v90) = apply_input(
            Vec3::ZERO,
            Vec3::ZERO,
            quarter,
            forward_input(),
            10.0,
            5.0,
            dt,
        );
        assert!(
            v90.x < 0.0 && v90.z.abs() < 1e-5,
            "yaw=90° 应朝 -X：{v90:?}"
        );
    }

    /// 向右（move_x）：yaw=0 → +X；yaw=+90°（面朝 -X）→ -Z。
    #[test]
    fn strafe_right_follows_yaw() {
        let dt = 1.0 / 60.0;
        let right = PlayerInput {
            move_x: FixedPoint::from_num(1),
            ..PlayerInput::NONE
        };
        let (_, v0) = apply_input(Vec3::ZERO, Vec3::ZERO, 0.0, right, 10.0, 5.0, dt);
        assert!(v0.x > 0.0 && v0.z.abs() < 1e-6, "yaw=0 向右应为 +X：{v0:?}");

        let quarter = std::f32::consts::FRAC_PI_2;
        let (_, v90) = apply_input(Vec3::ZERO, Vec3::ZERO, quarter, right, 10.0, 5.0, dt);
        assert!(
            v90.z < 0.0 && v90.x.abs() < 1e-5,
            "yaw=90° 向右应为 -Z：{v90:?}"
        );
    }

    /// 回滚重演必须带上 yaw：先右转（look_yaw>0 → yaw 减小）再前进，
    /// 与「先前进再从中途快照重演」逐位一致，且位移确实偏离了 -Z。
    #[test]
    fn resimulation_with_turning_is_deterministic_and_actually_turns() {
        let dt = 1.0 / 60.0;
        let inputs: Vec<(u32, PlayerInput)> = (0..60u32)
            .map(|tick| {
                (
                    tick,
                    PlayerInput {
                        move_y: FixedPoint::from_num(1),
                        look_yaw: if tick < 20 {
                            FixedPoint::from_num(0.02)
                        } else {
                            FixedPoint::from_num(0)
                        },
                        ..PlayerInput::NONE
                    },
                )
            })
            .collect();
        let start = Snapshot {
            translation: Vec3::ZERO,
            velocity: Vec3::ZERO,
            yaw: 0.0,
        };
        let forward = resimulate(start, inputs.iter().copied(), 10.0, 5.0, dt);
        let mid = resimulate(start, inputs.iter().copied().take(30), 10.0, 5.0, dt);
        let replayed = resimulate(mid, inputs.iter().copied().skip(30), 10.0, 5.0, dt);
        assert_eq!(forward, replayed, "带转向的回滚重演必须逐位一致");
        assert!(forward.yaw < 0.0, "鼠标右移应使 yaw 减小：{}", forward.yaw);
        assert!(
            forward.translation.x > 0.0,
            "右转后前进应偏向 +X：{:?}",
            forward.translation
        );
    }

    #[test]
    fn owner_forward_step_matches_replay_when_motion_is_installed_twice() {
        use crate::gameplay::{CameraPlugin, GameplayPlugin};
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins((GameplayPlugin, CameraPlugin));
        LocalMotionPlugin::install(&mut app);
        LocalMotionPlugin::install(&mut app);
        app.insert_resource(Time::<Fixed>::from_hz(30.0));
        let dt = app
            .world()
            .resource::<Time<Fixed>>()
            .timestep()
            .as_secs_f32();
        let start = Snapshot {
            translation: Vec3::ZERO,
            velocity: Vec3::Z,
            yaw: 0.92,
        };
        let input = PlayerInput {
            move_y: FixedPoint::from_num(1),
            look_yaw: FixedPoint::from_num(0.1),
            ..PlayerInput::NONE
        };
        let owner = app
            .world_mut()
            .spawn((
                LocalPlayer,
                Transform::default(),
                Velocity {
                    linear: start.velocity,
                },
                Facing {
                    yaw: start.yaw,
                    pitch: 0.0,
                },
                crate::actor::MoveDirection {
                    axis: Vec2::new(0.0, 1.0),
                },
                crate::actor::LookDelta {
                    yaw: input.look_yaw,
                    pitch: input.look_pitch,
                },
            ))
            .id();
        let archetype = app
            .world()
            .resource::<game_engine::actor::ActorRuntime>()
            .archetype_id("player")
            .unwrap();
        crate::actor::attach_actor(app.world_mut(), owner, archetype).unwrap();
        {
            use game_engine::actor::{ActorMessage, ActorOrder};
            app.world_mut()
                .resource_mut::<bevy::ecs::message::Messages<ActorMessage>>()
                .write(ActorMessage {
                    target: owner,
                    order: ActorOrder {
                        producer: 0xFFFF_FFFC,
                        sequence: 1,
                    },
                    event: game_engine::actor::ActorEvent::Move,
                });
        }
        let mut replay = start;
        for _ in 0..6 {
            app.world_mut().run_schedule(FixedUpdate);
            replay = replay.step(&input, dt);
            assert_eq!(
                app.world().get::<Transform>(owner).unwrap().translation,
                replay.translation
            );
            assert_eq!(
                app.world().get::<Velocity>(owner).unwrap().linear,
                replay.velocity
            );
            assert_eq!(app.world().get::<Facing>(owner).unwrap().yaw, replay.yaw);
        }
    }

    #[test]
    fn recording_locally_does_not_fabricate_remote_samples() {
        let mut app = App::new();
        app.insert_resource(SimulationTick(9))
            .add_systems(FixedUpdate, record_local_history);
        let e = app
            .world_mut()
            .spawn((
                Transform::default(),
                Velocity { linear: Vec3::ZERO },
                RenderHistory::<Snapshot>::interpolated(5, 2),
            ))
            .id();
        app.world_mut().run_schedule(FixedUpdate);
        assert!(app
            .world()
            .get::<RenderHistory<Snapshot>>(e)
            .unwrap()
            .history
            .is_empty());
    }

    #[test]
    fn single_player_history_and_sampler_close_the_loop() {
        use crate::presentation::PresentedTransform;
        use game_engine::rollback::RenderClock;

        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.insert_resource(SimulationTick(1));
        app.insert_resource(RenderClock {
            tick: 1,
            ..Default::default()
        });
        app.add_systems(FixedUpdate, record_local_history);
        app.add_systems(FixedPostUpdate, sample_render_states::<Snapshot>);

        let entity = app
            .world_mut()
            .spawn((
                Transform::from_xyz(3.0, 0.0, 0.0),
                Facing {
                    yaw: 0.42,
                    pitch: 0.0,
                },
                Velocity {
                    linear: Vec3::new(1.0, 0.0, 0.0),
                },
                RenderHistory::<Snapshot>::predicted(HISTORY_CAPACITY),
                PresentedTransform::default(),
            ))
            .id();

        app.finish();
        app.cleanup();
        app.world_mut().run_schedule(FixedUpdate);
        app.world_mut().run_schedule(FixedPostUpdate);

        let history = app
            .world()
            .entity(entity)
            .get::<RenderHistory<Snapshot>>()
            .unwrap();
        assert_eq!(
            history.history.get(1).map(|s| s.translation),
            Some(Vec3::new(3.0, 0.0, 0.0)),
            "本地实体每个逻辑 tick 必须写一条 Snapshot"
        );

        let presented = app
            .world()
            .entity(entity)
            .get::<PresentedTransform>()
            .unwrap();
        assert_eq!(presented.curr.yaw, 0.42);
        assert_eq!(presented.prev.yaw, 0.42);
        assert_eq!(presented.curr.position, [3.0, 0.0, 0.0]);
        assert_eq!(presented.prev.position, [3.0, 0.0, 0.0]);
    }

    #[test]
    fn non_finite_motion_inputs_and_state_stay_finite() {
        let start = Snapshot {
            translation: Vec3::new(1.0, 2.0, 3.0),
            velocity: Vec3::new(0.5, 0.0, -0.5),
            yaw: 0.25,
        };
        for dt in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            let next = start.advance(&forward_input(), MAX_SPEED, ACCEL, dt);
            assert!(next.is_finite(), "dt={dt:?}");
        }
        let (translation, velocity) = apply_input(
            start.translation,
            start.velocity,
            f32::NAN,
            forward_input(),
            MAX_SPEED,
            ACCEL,
            1.0 / 60.0,
        );
        assert!(translation.is_finite() && velocity.is_finite());
        let poisoned = Snapshot {
            translation: Vec3::new(f32::NAN, 1.0, 2.0),
            velocity: Vec3::new(f32::INFINITY, 0.0, 0.0),
            yaw: f32::NEG_INFINITY,
        };
        let next = poisoned.advance(&forward_input(), MAX_SPEED, ACCEL, 1.0 / 60.0);
        assert!(next.is_finite());
        let next = resimulate(
            poisoned,
            [(0, forward_input())].into_iter(),
            MAX_SPEED,
            ACCEL,
            1.0 / 60.0,
        );
        assert!(next.is_finite());
    }

    #[test]
    fn record_local_history_skips_non_finite_snapshots() {
        let mut app = App::new();
        app.insert_resource(SimulationTick(7))
            .add_systems(FixedUpdate, record_local_history);
        let entity = app
            .world_mut()
            .spawn((
                Transform::from_translation(Vec3::new(f32::NAN, 0.0, 0.0)),
                Velocity { linear: Vec3::X },
                RenderHistory::<Snapshot>::predicted(HISTORY_CAPACITY),
            ))
            .id();
        app.world_mut().run_schedule(FixedUpdate);
        assert!(app
            .world()
            .get::<RenderHistory<Snapshot>>(entity)
            .unwrap()
            .history
            .is_empty());
    }

    #[test]
    fn snapshot_state_is_bound_to_the_planar_replay_contract() {
        assert_eq!(
            <Snapshot as RollbackState>::replay_contract(),
            Some(&MOTION_REPLAY_CONTRACT)
        );
        assert_eq!(MOTION_REPLAY_CONTRACT.history_capacity, HISTORY_CAPACITY);
        assert_eq!(MOTION_REPLAY_CONTRACT.side_effects, ReplaySideEffects::None);
        assert!(MOTION_REPLAY_CONTRACT.allows_field(MOTION_TRANSLATION_FIELD));
        assert!(MOTION_REPLAY_CONTRACT.requires_dependency(MOTION_DECISIONS_DEPENDENCY));
    }

    #[cfg(feature = "net")]
    #[test]
    fn motion_replay_contracts_declare_surface_and_authorize_only_known_models() {
        use crate::net::AvatarMotion;
        let planar = motion_replay_contract(AvatarMotion::Planar).unwrap();
        let server_only = motion_replay_contract(AvatarMotion::ServerOnly).unwrap();
        assert_eq!(planar, &MOTION_REPLAY_CONTRACT);
        assert_eq!(server_only, &SERVER_ONLY_REPLAY_CONTRACT);
        assert_eq!(planar.model, "core.motion.planar.v1");
        assert_eq!(server_only.model, "core.motion.server_only.v1");
        for field in [
            MOTION_TRANSLATION_FIELD,
            MOTION_VELOCITY_FIELD,
            MOTION_YAW_FIELD,
        ] {
            assert!(planar.allows_field(field));
        }
        assert!(!server_only.allows_field(MOTION_TRANSLATION_FIELD));
        assert!(!server_only.allows_field(MOTION_VELOCITY_FIELD));
        assert!(server_only.allows_field(MOTION_YAW_FIELD));
        assert!(server_only.allows_input(MOTION_LOOK_YAW_INPUT));
        assert!(!server_only.allows_input(MOTION_MOVE_Y_INPUT));
        for dep in [
            MOTION_TIMESTEP_DEPENDENCY,
            MOTION_INPUT_BUFFER_DEPENDENCY,
            MOTION_DECISIONS_DEPENDENCY,
        ] {
            assert!(planar.requires_dependency(dep));
            assert!(server_only.requires_dependency(dep));
        }
        assert_eq!(planar.validate(1.0 / 60.0, HISTORY_CAPACITY), Ok(()));
        assert!(planar.validate_timestep(f32::NAN).is_err());
        assert!(planar.validate_history_capacity(0).is_err());
    }
}
