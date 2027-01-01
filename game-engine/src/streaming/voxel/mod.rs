//! 体素流式插件的核心类型与具体内容态。
//!
//! 本子模块只做**体素专用数据模型**：区块内容态（`GenState`）、
//! 区块存档记录（`ChunkRecord`）、读档查询（`StoreLookup` / `ChunkStore`）。
//! 通用键控状态机（`KeyedStateTable` / `WorkState`）与空间 / 体素无关的
//! 分区需求聚合在父模块 [`super::keyed_state`] / [`super::demand`] 中。
//! 不做系统、不注册 `Plugin`、不碰渲染 / 网格 / 体素存储。
//!
//! 权威文档：
//!
//! - 《体素流式_实现文档》§4（生成状态）、§6（状态机与裁决）、§7（读档接口）；
//! - 《存档格式规格》§3（`ChunkRecord` 字段与语义）、§7（`lookup` 映射）。
//!
//! 确定性硬约束：表与集合一律 `BTreeMap` / `BTreeSet`（本模块只有 `BTreeMap`），
//! 判定路径没有 f32/f64，也没有 `HashMap`。
//!
//! 编译门：整个子模块由 `#[cfg(feature = "voxel")]` 门控（`ChunkKey` 来自可选依赖 `voxel`）。

mod gen_state;
mod types;

pub use gen_state::GenState;
pub use types::{
    ChunkPersistence, ChunkRecord, ChunkStore, EntityRecord, NoStore, ProposalRecord, RecordError,
    StoreLookup, MAX_PROPOSAL_EXTENT,
};
