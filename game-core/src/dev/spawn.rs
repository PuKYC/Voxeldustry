//! 玩法实体装配样板收口。
//!
//! 「本地玩家」需要稳定身份 / 表现基础 / 角色状态机实例 / 输入适配组件等多项，
//! 且受 Bevy 元组 Bundle 的 15 元素上限约束，必须分多次 insert；`dev/demo.rs`
//! 与 `dev/perf.rs` 曾各抄一份，这里用宏收口。
//!
//! 生成一个「本地玩家 + 输入源」装配，返回 `(Entity, StableEntityId)`：
//! - `spawn_stable` 建立身份 / 空间 / 表现基础组件与输入控制关系；
//! - `attach_actor` 挂上 `player` 原型的 `ActorInstance`（能力与动作决策的唯一来源）；
//! - 补 `PlayerInput`、表现插值端点、逻辑速度与调用方额外组件；
//! - 生成 `InputSource` 指向玩家并刷新稳定 ID 索引。
//!
//! `extra` 放场景特有组件；当前调用方都传空元组 `()`。

use bevy::prelude::*;
use game_engine::identity::{StableEntityId, StableEntityIndex};

use crate::input::control::{ControlsEntity, InputSource, InputSourceId};

/// 只装配可重建的辅助组件，生成和读档共用；不触碰角色实例与存档状态。
pub(super) fn local_player_support(observer: f32) -> impl Bundle {
    (
        game_engine::spatial::Size(None),
        crate::static_data::prototype::Prototype::new(
            crate::static_data::prototype::PROTOTYPE_PLAYER,
        ),
        crate::presentation::payload::PresentationState::idle(),
        crate::privacy::PerceptionMask(0b0001),
        game_engine::aoi::AoiObserver::new(observer),
        crate::actor::MoveDirection::default(),
        crate::actor::LookDelta::default(),
        crate::input::snapshot::InputBuffer::default(),
        crate::input::ActorInputCaps::default(),
        game_engine::rollback::RenderHistory::<crate::prediction::Snapshot>::predicted(
            crate::prediction::HISTORY_CAPACITY,
        ),
    )
}

pub(super) fn bind_local_player(
    world: &mut World,
    entity: Entity,
    id: StableEntityId,
    source: InputSourceId,
) {
    world.spawn((InputSource { id: source }, ControlsEntity { target: id }));
    world.resource_mut::<StableEntityIndex>().insert(id, entity);
}

macro_rules! spawn_local_player {
    (
        $world:expr,
        position = $position:expr,
        source = $source:expr,
        observer = $observer:expr,
        extra = ($($extra:expr),* $(,)?),
    ) => {{
        let position: Vec3 = $position;

        let (entity, id) = $world.spawn_stable((
            Transform::from_translation(position),
            crate::dev::spawn::local_player_support($observer),
            crate::input::control::LocalPlayer,
            crate::input::control::ControlledBy { source: $source },
        ));

        // 角色状态机实例：原型能力决定可执行的动作/移动意图。
        let archetype = $world
            .get_resource::<game_engine::actor::ActorRuntime>()
            .and_then(|runtime| runtime.archetype_id("player"))
            .expect("player archetype requires ActorRuntime (GameplayPlugin)");
        crate::actor::attach_actor($world, entity, archetype)
            .expect("attach player actor instance");

        $world.entity_mut(entity).insert((
            crate::input::snapshot::PlayerInput::default(),
            // 表现侧：位置插值端点（每 tick 推进，Godot 在渲染时刻采样）。
            crate::presentation::PresentedTransform::default(),
            // 逻辑速度。
            crate::gameplay::Velocity { linear: Vec3::ZERO },
            $($extra,)*
        ));
        crate::gameplay::survival::attach_survival_if_enabled($world, entity);

        crate::dev::spawn::bind_local_player($world, entity, id, $source);

        (entity, id)
    }};
}

pub(crate) use spawn_local_player;

#[cfg(test)]
mod tests {
    use bevy::prelude::*;
    use game_engine::identity::{StableIdPlugin, StableIdWorldExt};

    use crate::{
        gameplay::survival::{Hunger, SurvivalDefaults},
        input::control::InputSourceId,
        privacy::ExactHealth,
    };

    #[test]
    fn local_player_survival_preserves_extra_health() {
        let mut app = App::new();
        app.add_plugins(StableIdPlugin);
        crate::actor::ensure_actor_plugin(&mut app);
        let world = app.world_mut();
        world.init_resource::<SurvivalDefaults>();
        let health = ExactHealth { current: 2, max: 5 };
        let (player, _) = spawn_local_player!(
            world,
            position = Vec3::ZERO,
            source = InputSourceId(1),
            observer = 70.0,
            extra = (health,),
        );
        assert_eq!(world.get::<ExactHealth>(player), Some(&health));
        assert!(world.get::<Hunger>(player).unwrap().current() > 0);
    }
}
