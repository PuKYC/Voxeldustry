//! game-engine：通用确定性 ECS 引擎（无业务、无 godot、默认无网络）。
//!
//! 分层：`godot-client-ext` → `game-core` → `game-engine`。
//! 本 crate 只拥有「怎么做」的机制，不包含任何本游戏的字符串 / 数值 / 策略。
//!
//! ## 开发期 API（E07：不承诺只增不改）
//!
//! 开发期间允许破坏性调整 Rust API；调用方、契约测试与文档随改动同步更新，
//! 首次发布前再确定稳定 API 范围。跨 crate 只公开实际调用方需要的接口，
//! 内部实现优先私有或 `pub(crate)`，子模块重导出的入口需保持可命名。
//!
//! 主要跨 crate 入口：
//! - 类型绑定：GameSpec、DefaultSpec；
//! - 调度锚点：EngineSet、InputSet；
//! - 装配：InputPlugin、EnginePresentationPlugin、GameModule / GameModulePlugin / run_headless；
//! - Mod：Mod / ModContext / Mods / ModManifest / Registry；
//! - 表现：PayloadKindTrait / PresentationPayload / define_payloads!、
//!   PresentationCommand / PresentationFrame / PresentationSlot、ClientBridge；
//! - 数据：ids 分区工具、identity、math、spatial、aoi、perception。

#[cfg(feature = "actor")]
pub mod actor;
pub mod admission;
pub mod aoi;
pub mod backend;
pub mod body_key;
pub mod bridge;
pub mod definition;
pub mod dynamic;
pub mod identity;
pub mod ids;
pub mod input;
pub mod layout_report;
pub mod math;
pub mod modding;
pub mod modules;
/// 网络适配的 crate 根入口；具体机制在 `perception::net`。仅 feature = "net" 编译。
#[cfg(feature = "net")]
pub mod net;
pub mod partition_demand;
pub mod perception;
pub mod presentation;
pub mod projection;
#[cfg(feature = "voxel")]
pub mod residency;
pub mod rng;
pub mod rollback;
pub mod rules;
#[cfg(feature = "voxel")]
pub mod save;
pub mod save_modules;
pub mod sim;
pub mod simulation;
pub mod snapshot;
pub mod spatial;
pub mod spec;
pub mod strategy;
#[cfg(feature = "voxel")]
pub mod streaming;
/// 体素世界层；仅 feature = "voxel" 编译。
#[cfg(feature = "voxel")]
pub mod voxel;
