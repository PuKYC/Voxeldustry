//! `ToPresentation` 的落地实现 + 组件→载荷同步表（synced_components）。
//!
//! **不实现 `ToPresentation` 的组件 = 不下发**。AI 黑板 / FSM / BT 节点
//! 一律不实现，于是「决策层状态永不外泄」是编译期保证而不是运行期约定。
//!
//! ## 组件注册表（B 表）
//!
//! `synced_components!` 把「组件 -> 载荷」与「注册进表现管线」收成一张表：
//! 加一行就同时得到 `impl ToPresentation` 与 `register_synced_components`。
//! 转换用「调用方自带参数的闭包」表达，宏只把 `self` 交给它，避免宏卫生问题。
//!
//! **本层不改善的失败模式**：组件没写进本表就不会被同步，且**无编译错误** ——
//! 这与现状「忘了 `present::<T>()`」相同。列进表就一定注册，转换由编译器约束。

use bevy::prelude::*;

use crate::privacy::ExactHealth;

use super::payload::{
    InteractionHint, PayloadKind, PresentationState, PresentedCamera, PresentedHealth,
    PresentedInputCaps, PresentedPrototype, RawVoxelGroupPayload, RawVoxelPayload, SyncPayload,
    ToPresentation, VoxelTarget,
};
use super::voxel_mesh::{VoxChunkGroupRaw, VoxChunkRaw};
use super::PresentationAppExt;
use super::PresentedTransform;
use super::RenderTransformSample;

/// 声明「哪些玩法组件同步、各自翻译成哪个载荷」，并生成注册函数。
///
/// 转换用闭包表达（调用方自带参数绑定），宏只把 `self` 交给闭包，
/// 避免宏卫生问题。
macro_rules! synced_components {
    ($( $kind:ident => $component:ty, $to:expr; )*) => {
        $(
            impl ToPresentation for $component {
                const KIND: PayloadKind = PayloadKind::$kind;

                fn to_presentation(&self) -> SyncPayload {
                    SyncPayload::$kind(($to)(self))
                }
            }
        )*

        /// 注册全部同步玩法组件（**不注册 = 不同步**）。
        ///
        /// 单一调用点：`bevy_backend.rs` 与测试都调它，不再各抄一份清单。
        pub fn register_synced_components(app: &mut bevy::prelude::App) {
            $( app.present::<$component>(); )*
            // 扩展袋：走自定义 collector（感知变化重发 + 空袋移除），不走 collect_component。
            app.init_resource::<crate::presentation::payload::ExtensionSchema>();
            // P3：Extension kind 的唯一写入者是 collect_extension_bag，注册期防重复。
            app.claim_payload_kind(
                crate::presentation::payload::PayloadKind::Extension,
                "collect_extension_bag",
            );
            app.add_systems(
                Update,
                crate::presentation::sync::collect_extension_bag
                    .in_set(game_engine::presentation::CollectPresentationSet),
            );
            // mod 自定义表现载荷：同样走自定义 collector（按 sub_kind 查表做可见性投影）。
            app.claim_payload_kind(
                crate::presentation::payload::PayloadKind::Custom,
                "collect_mod_presentation",
            );
            app.add_systems(
                Update,
                crate::presentation::sync::collect_mod_presentation
                    .in_set(game_engine::presentation::CollectPresentationSet),
            );
            // Debug 自检：schema 里 Required 字段必须声明非零 required_bits。
            #[cfg(debug_assertions)]
            app.add_systems(
                ::bevy::prelude::Startup,
                |schema: ::bevy::prelude::Res<crate::presentation::payload::ExtensionSchema>| {
                    let _ = schema.required_bits_violations();
                },
            );
        }
    };
}

synced_components! {
    // 位置用表现侧 `PresentedTransform`（插值端点，Godot 在渲染时刻采样），
    // 而不是逻辑侧 Bevy `Transform`：两者物理分离，回滚重放不污染插值状态。
    Transform => PresentedTransform,
        |c: &PresentedTransform| RenderTransformSample { prev: c.prev, curr: c.curr };
    // L5 精简表现状态。
    Presentation => PresentationState,
        |c: &PresentationState| c.clone();
    // 交互提示是**状态**：走 Add/Update/Remove，而不是会丢的事件队列。
    Interaction => InteractionHint,
        |c: &InteractionHint| *c;
    // 体素轮廓独立于文本交互；未命中下发 inactive，不依赖组件移除。
    VoxelTarget => VoxelTarget,
        |c: &VoxelTarget| *c;
    // 血量（唯一的逻辑真值，也是隐私门控载体）：注册后仍受
    // `CoreRequiredPerception` 的组件级可见性约束，判断真值与网络路径
    // 共用 `memory_path_component_visible`。逻辑侧整数 -> 线格式 f32。
    Health => ExactHealth,
        |c: &ExactHealth| PresentedHealth {
            current: c.current as f32,
            max: c.max as f32,
        };
    // 原型：普通整数组件，走 PROTOTYPE 载荷（不再由 Attach 携带）。
    Prototype => crate::static_data::prototype::Prototype,
        |c: &crate::static_data::prototype::Prototype| PresentedPrototype(c.0 .0);
    // 体素表现的唯一通道：一个 32³ 块 + halo 层（34³）的方块 id，走 RAWVOXELS
    // 载荷，由 Godot 侧自行贪婪 meshing。块原点由同一实体上的 Transform 载荷
    //（PresentedTransform）携带；skirt_mask 一并下发，Godot 侧按它加跨 LOD 裙边。
    RawVoxels => VoxChunkRaw,
        |c: &VoxChunkRaw| {
            RawVoxelPayload::from_halo_with_skirts(c.lod, c.blocks.clone(), c.skirt_mask)
        };
    // 体素分组：一个组件承载同一 LOD 的多块（每块 34³ halo），走 RAWVOXELGROUPS
    // 载荷；组内按 ChunkKey 升序序列化，Godot 物化「一个 LOD 分组一个节点」。
    // 本阶段只接同步通道，地形生产者后续接入。
    RawVoxelGroups => VoxChunkGroupRaw,
        |c: &VoxChunkGroupRaw| RawVoxelGroupPayload::from_chunks(c.lod, c.chunks.clone());
    // 相机视角：带 CameraFlag 的实体由 camera_system 写 CameraView，变更才重发。
    // 相机位置走同实体的 Transform 载荷（PresentedTransform），这里只有朝向。
    Camera => crate::gameplay::CameraView,
        |c: &crate::gameplay::CameraView| PresentedCamera { yaw: c.yaw, pitch: c.pitch };
    // 输入能力：present（能力组件并集）/ available（可用位）/ source / local /
    // look（视角轴）。逻辑侧 compute_input_availability 已做全字段比较后才写，
    // 故这里只会在能力 / 禁用 / 控制关系真正变化时收到 Changed，不会每 tick 重发。
    InputCaps => crate::input::capability::InputAvailability,
        |c: &crate::input::capability::InputAvailability| PresentedInputCaps {
            present: c.present,
            available: c.mask,
            source: c.source.0,
            local: c.local,
            look: c.look,
        };
}

// 逻辑侧 `Transform` **不直出**：真正注册的是表现侧 `PresentedTransform`
// （由 `advance_render_transforms` 每 tick 推进 prev/curr）。
