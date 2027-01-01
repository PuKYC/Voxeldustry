//! 流式模块：通用分区需求聚合与可选的体素流式数据模型。
//!
//! 父模块本身不依赖 `voxel` feature，公开与坐标 / 体素无关的通用 API：
//! 分区需求聚合、持有者引用、优先级、脏集与请求代次（见 [`demand`]），
//! 通用键控状态表与工作状态（见 [`keyed_state`]），以及通用需求工作队列
//! （见 [`work_queue`]）。
//! 体素专用的具体内容态、区块存档记录与读档契约放在 `voxel` 子模块，
//! 仅在启用 `voxel` feature 时编译。

pub mod demand;
pub mod keyed_state;
pub mod parallel;
pub mod pending_unloads;
pub mod prefetch;
pub mod provider;
pub mod residency_budget;
pub mod work_queue;

pub use demand::{DemandRequest, DemandSlot, PartitionDemand, ProviderId, RequestGeneration};
pub use keyed_state::{ContentState, KeyedStateTable, StateError, StateSlot, WorkState};
pub use parallel::bounded_ordered_map;
pub use pending_unloads::{PendingUnloadCandidate, PendingUnloads};
pub use prefetch::{PrefetchBudget, PrefetchDiagnostics, PrefetchLimits};
pub use provider::{LoadResult, StreamProvider};
pub use residency_budget::{ResidencyBudget, ResidencyBudgetDiagnostics, ResidencyBudgetLimits};
pub use work_queue::DemandQueue;

/// 体素流式数据模型；仅 `feature = "voxel"` 时编译。
#[cfg(feature = "voxel")]
pub mod voxel;
