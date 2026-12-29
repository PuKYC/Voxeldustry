//! 新版宿主的固定步暂停/故障门控。
//!
//! 旧宿主由 `rules::fault` 按 `RuleFault` 冻结；新版宿主保留同一组权威阶段
//! 集合与 `Actor begin_tick` 注入点，但额外区分暂停边界：
//! - 固定步开始时已暂停：本步不启动，输入时钟与所有权威阶段都冻结；
//! - 步中暂停：本步已获准继续，余下阶段（含清理与物理收尾）完成后再冻结；
//! - 故障：每个阶段的动态条件立即看到故障，后续阶段同一步内即停止。
//!
//! Bevy 的 set `run_if` 每次调度最多求值一次，因此共享安装器逐集合挂条件，
//! 而不是把多个阶段放进一个带条件的匿名集合；故障检查始终读取实时状态。

use bevy::prelude::*;
use game_engine::actor::ActorSet;
use game_engine::input::InputSet;
use game_engine::residency::GameTickSet;
use game_engine::simulation::SimulationState;
use game_engine::voxel::VoxelSet;

use crate::gameplay::GameplaySet;
use crate::rules::fault::AuthorityGateInternal;
use crate::rules::RuleFault;

/// 当前固定步内已获准继续的暂停边界。
///
/// 仅由门控的开始/结束系统写入；运行条件只读。步中暂停不会清除已经打开的
/// 本步许可，下一步开始时才按实时暂停状态重新裁决。
#[derive(Resource, Default, Debug)]
pub(crate) struct AuthorityGate {
    pre_open: bool,
    update_open: bool,
    post_open: bool,
    pre_approved: bool,
    carry_to_post: bool,
}

impl AuthorityGate {
    fn allows_paused(&self) -> bool {
        self.pre_open || self.update_open || self.post_open || self.carry_to_post
    }
}

fn legacy_fault(fault: Option<&RuleFault>) -> bool {
    fault.is_none_or(|fault| fault.0.is_none())
}

fn no_fault(state: Option<&SimulationState>) -> bool {
    state.is_none_or(|state| state.fault().is_none())
}

fn admitted(state: Option<&SimulationState>) -> bool {
    state.is_none_or(|state| state.fault().is_none() && !state.is_paused())
}

fn phase_open(
    fault: Option<&RuleFault>,
    state: Option<&SimulationState>,
    gate: Option<&AuthorityGate>,
    open: fn(&AuthorityGate) -> bool,
) -> bool {
    if !legacy_fault(fault) || !no_fault(state) {
        return false;
    }
    let Some(state) = state else {
        return true;
    };
    if !state.is_paused() {
        return true;
    }
    state.in_step() || state.step_authorized() || gate.is_some_and(open)
}

fn pre_open(
    fault: Option<&RuleFault>,
    state: Option<&SimulationState>,
    gate: Option<&AuthorityGate>,
) -> bool {
    phase_open(fault, state, gate, |gate| gate.pre_open)
}

fn fixed_open(
    fault: Option<&RuleFault>,
    state: Option<&SimulationState>,
    gate: Option<&AuthorityGate>,
) -> bool {
    phase_open(fault, state, gate, |gate| {
        gate.update_open || gate.pre_approved
    })
}

fn post_open_phase(
    fault: Option<&RuleFault>,
    state: Option<&SimulationState>,
    gate: Option<&AuthorityGate>,
) -> bool {
    phase_open(fault, state, gate, |gate| {
        gate.post_open || gate.carry_to_post
    })
}

fn pre_healthy(
    fault: Option<Res<RuleFault>>,
    state: Option<Res<SimulationState>>,
    gate: Option<Res<AuthorityGate>>,
) -> bool {
    pre_open(fault.as_deref(), state.as_deref(), gate.as_deref())
}

fn fixed_healthy(
    fault: Option<Res<RuleFault>>,
    state: Option<Res<SimulationState>>,
    gate: Option<Res<AuthorityGate>>,
) -> bool {
    fixed_open(fault.as_deref(), state.as_deref(), gate.as_deref())
}

/// 仅新版宿主生效的固定步条件，用于不归属 `GameTickSet` 的流式过渡系统。
///
/// 旧宿主与只读会话没有 `SimulationState`，保持原流式行为不变。
pub(crate) fn new_host_fixed_healthy(
    state: Option<Res<SimulationState>>,
    gate: Option<Res<AuthorityGate>>,
) -> bool {
    let Some(state) = state.as_deref() else {
        return true;
    };
    fixed_open(None, Some(state), gate.as_deref())
}

fn post_healthy(
    fault: Option<Res<RuleFault>>,
    state: Option<Res<SimulationState>>,
    gate: Option<Res<AuthorityGate>>,
) -> bool {
    post_open_phase(fault.as_deref(), state.as_deref(), gate.as_deref())
}

/// 单个系统（物理收尾、Actor 输入能力、预测采样、网络输入等）的宿主门控。
///
/// 旧宿主没有 `SimulationState`/`AuthorityGate`，只按 `RuleFault` 判断，
/// 与原有 `simulation_healthy` 行为一致。
pub(crate) fn healthy(
    fault: Option<Res<RuleFault>>,
    state: Option<Res<SimulationState>>,
    gate: Option<Res<AuthorityGate>>,
) -> bool {
    if !legacy_fault(fault.as_deref()) || !no_fault(state.as_deref()) {
        return false;
    }
    let Some(state) = state.as_deref() else {
        return true;
    };
    if !state.is_paused() {
        return true;
    }
    state.in_step()
        || state.step_authorized()
        || gate.as_deref().is_some_and(AuthorityGate::allows_paused)
}

fn begin_pre(mut state: Option<ResMut<SimulationState>>, mut gate: ResMut<AuthorityGate>) {
    let approved = admitted(state.as_deref());
    if let Some(state) = state.as_mut() {
        state.set_step_authorized(approved);
    }
    gate.pre_open = approved;
    gate.pre_approved = approved;
    gate.update_open = false;
    gate.post_open = false;
    gate.carry_to_post = false;
}

fn begin_fixed(mut state: Option<ResMut<SimulationState>>, mut gate: ResMut<AuthorityGate>) {
    let approved = no_fault(state.as_deref()) && (admitted(state.as_deref()) || gate.pre_approved);
    if let Some(state) = state.as_mut() {
        state.set_step_authorized(approved);
    }
    gate.pre_open = false;
    gate.pre_approved = false;
    gate.update_open = approved;
    gate.post_open = approved;
    gate.carry_to_post = approved;
}

fn finish_fixed(mut state: Option<ResMut<SimulationState>>, mut gate: ResMut<AuthorityGate>) {
    gate.update_open = false;
    if let Some(state) = state.as_mut() {
        state.set_step_authorized(false);
    }
}

fn begin_post(state: Option<Res<SimulationState>>, mut gate: ResMut<AuthorityGate>) {
    let carry = gate.carry_to_post;
    gate.pre_open = false;
    gate.pre_approved = false;
    gate.update_open = false;
    gate.carry_to_post = false;
    let healthy = admitted(state.as_deref());
    let faultless = no_fault(state.as_deref());
    gate.post_open = faultless && (carry || healthy);
}

fn finish_post(mut state: Option<ResMut<SimulationState>>, mut gate: ResMut<AuthorityGate>) {
    *gate = AuthorityGate::default();
    if let Some(state) = state.as_mut() {
        state.set_step_authorized(false);
    }
}

/// 安装新版宿主门控，并复用旧宿主相同的集合/`begin_tick` 门控安装逻辑。
pub(crate) fn install(app: &mut App) {
    app.init_resource::<AuthorityGate>()
        .add_systems(
            FixedPreUpdate,
            begin_pre
                .in_set(AuthorityGateInternal)
                .before(InputSet::Collect),
        )
        .add_systems(
            FixedUpdate,
            begin_fixed
                .in_set(AuthorityGateInternal)
                .before(GameplaySet::Input)
                .before(ActorSet::PreCollect)
                .before(GameTickSet::Residency)
                .before(GameTickSet::Streaming)
                .before(GameTickSet::WorldChunk)
                .before(GameTickSet::Gameplay)
                .before(crate::world::actor::ActorAdmissionSet)
                .before(VoxelSet::Apply)
                .before(VoxelSet::Collision)
                .before(VoxelSet::Mesh),
        )
        .add_systems(
            FixedUpdate,
            finish_fixed
                .in_set(AuthorityGateInternal)
                .after(GameplaySet::Cleanup)
                .after(ActorSet::PostSimulate)
                .after(GameTickSet::Residency)
                .after(GameTickSet::Streaming)
                .after(GameTickSet::WorldChunk)
                .after(GameTickSet::Gameplay)
                .after(crate::world::actor::ActorAdmissionSet)
                .after(VoxelSet::Apply)
                .after(VoxelSet::Collision)
                .after(VoxelSet::Mesh),
        );

    let begin_post = begin_post
        .in_set(AuthorityGateInternal)
        .before(crate::input::adapter::update_actor_input_caps)
        .before(game_engine::rollback::RenderSampleSystems);
    #[cfg(feature = "physics")]
    let begin_post = begin_post
        .before(game_engine::voxel::PhysicsSystems::First)
        .before(crate::gameplay::physics_player::PhysicsPlayerOutput);
    app.add_systems(FixedPostUpdate, begin_post);

    let finish_post = finish_post
        .in_set(AuthorityGateInternal)
        .after(crate::input::adapter::update_actor_input_caps)
        .after(game_engine::rollback::RenderSampleSystems);
    #[cfg(feature = "physics")]
    let finish_post = finish_post
        .after(game_engine::voxel::PhysicsSystems::Last)
        .after(crate::gameplay::physics_player::PhysicsPlayerOutput);
    app.add_systems(FixedPostUpdate, finish_post);

    crate::rules::fault::install_authority_gate(app, pre_healthy, fixed_healthy, post_healthy);
}
