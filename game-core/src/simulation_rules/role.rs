//! 模拟角色：由会话入口选择，复制和只读世界不进行权威结算。

use bevy::prelude::Resource;

/// 由会话入口选择。复制和只读世界不进行权威结算。
#[derive(Resource, Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum SimulationRole {
    #[default]
    OfflineAuthority,
    ServerAuthority,
    ClientReplica,
    ReadOnly,
}
