//! 网络适配的 crate 根入口（feature = "net"）。
//!
//! 具体机制在 `perception::net` 与 `net::projection`；这里仅做再导出，便于
//! `game_engine::net::*` 访问。引擎默认不依赖 bevy_replicon。

mod projection;

pub use crate::perception::net::{AoiReplicationBridgePlugin, AoiVisibilityBit, NetworkPlayer};
pub use projection::{
    DeferProjectionUntilPostUpdate, ProjectionAuthority, ProjectionClient, ProjectionClientPlugin,
    ProjectionConnectionStatus, ProjectionDownstream, ProjectionNetConfig, ProjectionObserver,
    ProjectionProtocolIdentity, ProjectionPublish, ProjectionReplicaRole, ProjectionSample,
    ProjectionServerPlugin, ProjectionUpstream, MAX_PROJECTION_SAMPLES_PER_FRAME,
    PROJECTION_PROTOCOL_NAME,
};
