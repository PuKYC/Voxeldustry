//! game-core：确定性 ECS 模拟核心（无渲染）。
//!
//! - 单人模式：本地权威直跑（无网络）。
//! - 网络模式（可选 `net` 功能）：权威服务器 + 客户端预测副本，复用同一套系统。
//!
//! **边界铁律**：本 crate 不依赖 `godot` crate。跨边界类型要么在本 crate
//! 定义（业务内容 / 载荷实例 / 组件），要么从 `game_engine` 取出（机制）；
//! `godot-client-ext` 只做 `Variant ↔ game_core 类型` 的机械搬运。
//!
//! # 模块地图
//!
//! | 模块 | 职责 |
//! | --- | --- |
//! | [`app`] / [`spec`] / [`mods`] | 引擎绑定：`CoreGame` 装配 / `CoreSpec` + [`spec::ClientBridge`] / mod 集合 |
//! | [`bevy_backend`] | 后台 Bevy 线程入口（FFI） |
//! | [`diagnostics`] | 流式 / 驻留诊断快照（跨线程只读） |
//! | `gameplay` | 玩法层（阶段集 + movement / death） |
//! | [`simulation_rules`] | 新版规则独立模块（RFC §7.4：可信 core 声明/转换冻结与新版宿主） |
//! | [`input`] | 动作表与能力通道 |
//! | [`privacy`] | 隐私组件与 `CorePrivacyScope` |
//! | `prediction` | 预测 / 回滚与权威校正 |
//! | [`param_schema`] | 装配前参数 schema（编译期 mod + 目录包合并，供 Godot 面板） |
//! | [`presentation`] | 表现通道（payload / synced_components / sync / semantics / event） |
//! | [`static_data`] | 静态数据（prototype / item / voxel 数值 + WorldTables） |
//! | `voxel` | 体素世界层（Body / 停靠 / LOD / 地形；GameVoxelPlugin + TerrainPlugin） |
//! | `world` | 世界确定性状态（Island / WorldSeed / WorldRng） |
//! | `net`（`feature = "net"`） | Replicon 输入、快照、可见性和客户端角色装配 |
//! | `dev` | 仅开发 / 演示场景（生产可整体删除） |

/// 游戏版本字符串（取自 `Cargo.toml` 的 workspace 版本）。
///
/// 写进 `world.meta` 的 [`SavedWith`](game_engine::save::SavedWith)，只用于展示与诊断，
/// 不参与放行 / 拒绝存档，也不按大小比较。
pub const GAME_VERSION: &str = env!("CARGO_PKG_VERSION");

pub mod actor;
pub mod app;
pub mod bevy_backend;
mod dev;
/// 流式 / 驻留诊断快照（Bevy 每帧抄一份，Godot 另一线程读取）。
pub mod diagnostics;
mod gameplay;
pub mod input;
/// 中立扩展字段袋（逻辑侧容器，见模块文档的分层说明）。
pub mod logic_ext;
pub mod mods;
/// 目录式 mod 包解析（Godot 读盘 → Rust 解析 → Mods）。
pub mod package;
/// 装配前参数 schema：编译期 mod 与目录包参数合并成只读表，供 UI 读取。
pub mod param_schema;
mod prediction;
pub mod presentation;
pub mod privacy;
pub mod rules;
/// BMS 脚本层（feature = "scripting"）：Lua 脚本作为 ECS 附件。
#[cfg(feature = "scripting")]
pub mod scripting;
/// 新版模拟规则：JSONC 声明、旧组件只读绑定、旧生存定义转换冻结与新版宿主。
pub mod simulation_rules;
pub mod spec;
pub mod static_data;
/// 世界校验和：确定性验证与回滚等价。
pub mod verify;
/// 目录式 mod 包的导入验证（包哈希 / 无头双跑 / 回滚等价 / 缓存）。
pub mod verify_mod;
/// 体素世界层（游戏内容）：Body / 停靠 / LOD / 地形；装配 GameVoxelPlugin + TerrainPlugin。
pub mod voxel;
/// 游戏世界语义：Island / WorldSeed / WorldRng（极简确定性状态）。
pub mod world;

/// 网络适配（replicon VisibilityFilter / AOI 桥）；仅 feature = "net" 编译。
#[cfg(feature = "net")]
pub mod net;
