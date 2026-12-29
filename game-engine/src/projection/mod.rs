//! RFC §9/§10 观察者、字段可见性与本地/远端共用的投影机制。
//!
//! 本模块只依赖冻结视图 [`FrozenViews`]、动态绑定 [`DynamicWorld`] 的只读访问和
//! 观察者显式订阅/所有权状态，为每个观察者生成仅含授权字段的有类型结果。它不实现
//! 网络字节协议、不创建 Bevy 系统，也不修改其他模块。
//!
//! 约束：
//! - 拒绝优先：未订阅、缺少或冲突的所有权一律隐藏受限字段（`server_only` 永不出现）；
//! - 视图与定义、定义与 World 的绑定在构造时校验，不能把外部视图与无关 World 混用；
//! - 每个观察者拥有独立基线、会话和实体可见性代次；刷新先事务式生成，全部成功后才
//!   提交基线与脏标记，失败不会吞掉撤权；
//! - 权限或组件/实体撤销即使数值未变也会生成新代次的完整快照或移除消息；帧携带
//!   会话与单调序号，[`ProjectedState`] 拒绝断线未重握手、跨会话、旧序号和旧代次；
//! - 远端交付将“已生成”和“已确认”分离，提供逐连接确认与重同步路径；
//! - 对外结果只含稳定 ID（[`StableEntityId`]、稳定组件/字段 ID），不暴露原生
//!   `Entity` 或整份定义。

mod wire;
pub use wire::{
    CatalogVersion, PublicFieldCatalog, PublicFieldDescriptor, PublicPresentationDescriptor,
    WireChunkReceive, WireError, WireReceive, WireReceiver, WireValueType, MAX_WIRE_BYTES,
    MAX_WIRE_CATALOG_FIELDS, MAX_WIRE_CHUNKED_BYTES, MAX_WIRE_CHUNKED_FIELDS,
    MAX_WIRE_CHUNKED_UPDATES, MAX_WIRE_CHUNKS, MAX_WIRE_COMPONENTS, MAX_WIRE_FIELDS_PER_COMPONENT,
    MAX_WIRE_STRING_BYTES, MAX_WIRE_UPDATES, WIRE_PROTOCOL_VERSION,
};
#[cfg(test)]
mod tests;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use bevy::ecs::entity::Entity;
use bevy::ecs::world::World;

use crate::definition::views::{
    visible_view, ComponentView, ConvertOp, FrozenViews, PresentationFieldView,
    ReplicationFieldView, SampleMethod,
};
use crate::definition::{
    Audience, CompiledSimulation, ComponentDefinition, FieldId, FieldValue, FrozenDefinition,
    StableTypeId, ValueType,
};
use crate::dynamic::{DynamicError, DynamicValue, DynamicWorld, ReadOnlyView};
use crate::identity::StableEntityId;

/// 观察者的稳定身份（连接/玩家在投影层的有类型标识，不复用原生 `Entity`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObserverId(u64);

impl ObserverId {
    /// 构造稳定观察者 ID。
    #[must_use]
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    /// 裸值。
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for ObserverId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// 一次连接/重连握手产生的稳定会话标识。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId(u64);

impl SessionId {
    /// 裸值。
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// 同一会话内的单调帧序号，用于拒绝乱序旧帧覆盖新值。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FrameSequence(u64);

impl FrameSequence {
    /// 裸值。
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for FrameSequence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// 单个观察者与实体之间的可见性代次；权限/结构变化时单调递增。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VisibilityGeneration(u64);

impl VisibilityGeneration {
    /// 裸值。
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// 投影后的复制字段值；只表达有类型公开值，不含定义或 World 句柄。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectedValue {
    /// `i32` 字段。
    I32(i32),
    /// `bool` 字段。
    Bool(bool),
    /// 稳定实体引用。
    StableEntityId(StableEntityId),
}

/// 一个已授权复制的字段。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectedReplicationField {
    /// 逻辑字段稳定 ID。
    pub field_id: FieldId,
    /// 复制视图声明的字段名。
    pub name: String,
    /// 有类型字段值。
    pub value: ProjectedValue,
}

/// 一个已授权展示的派生字段。
#[derive(Clone, Debug, PartialEq)]
pub struct ProjectedPresentationField {
    /// 已授权源字段的稳定 ID。
    pub source_field_id: FieldId,
    /// 展示别名。
    pub alias: String,
    /// 换算后的显示值。
    pub value: f32,
    /// 采样方式。
    pub sample: SampleMethod,
    /// 授权源字段的原始值；字节协议只传它，接收端按目录重建 `value`。
    pub raw_value: ProjectedValue,
}

/// 实体的一个已授权组件投影。
#[derive(Clone, Debug, PartialEq)]
pub struct ProjectedComponent {
    /// 稳定逻辑组件 ID。
    pub component: String,
    /// 仅含获授权字段的复制视图。
    pub replication: Vec<ProjectedReplicationField>,
    /// 仅含获授权字段的展示视图。
    pub presentation: Vec<ProjectedPresentationField>,
}

/// 对某个观察者完整可见的实体快照；隐藏字段从不进入此结果。
#[derive(Clone, Debug, PartialEq)]
pub struct ProjectedEntity {
    /// 稳定实体 ID。
    pub id: StableEntityId,
    /// 当前可见性代次。
    pub generation: VisibilityGeneration,
    /// 按稳定组件 ID 排序的已授权组件。
    pub components: Vec<ProjectedComponent>,
}

/// 实体撤销/不再可见的移除消息。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectedEntityRemoval {
    /// 稳定实体 ID。
    pub id: StableEntityId,
    /// 移除后的新代次；旧代次更新不再有效。
    pub generation: VisibilityGeneration,
}

/// 单个实体的投影更新。
#[derive(Clone, Debug, PartialEq)]
pub enum ProjectedEntityUpdate {
    /// 完整授权快照：新增、权限变化或数值变化都使用完整结果，避免残留旧字段。
    Full(ProjectedEntity),
    /// 实体被移除或不再对观察者可见。
    Removed(ProjectedEntityRemoval),
}

/// 帧的交付语义。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameKind {
    /// 普通增量帧：序号必须连续，跳号必须请求重同步。
    Incremental,
    /// 显式全量替换重同步帧：可跨序号间隙，并清除帧外旧状态。
    FullResync,
}

/// 单个观察者的一帧投影；会话与序号在重同步后仍同一会话内单调递增。
#[derive(Clone, Debug, PartialEq)]
pub struct ObserverFrame {
    /// 目标观察者。
    pub observer: ObserverId,
    /// 帧所属连接会话。
    pub session: SessionId,
    /// 会话内单调帧序号。
    pub sequence: FrameSequence,
    /// 普通增量或显式全量替换。
    pub kind: FrameKind,
    /// 按稳定实体 ID 排序的更新。
    pub updates: Vec<ProjectedEntityUpdate>,
}

/// 逐连接交付状态：明确区分已生成与已确认帧。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeliveryStatus {
    /// 观察者。
    pub observer: ObserverId,
    /// 当前会话。
    pub session: SessionId,
    /// 已生成的最新帧序号。
    pub last_generated: Option<FrameSequence>,
    /// 已累计确认的最新帧序号。
    pub last_acknowledged: Option<FrameSequence>,
    /// 尚未确认的帧数量。
    pub unacknowledged_frames: usize,
}

/// 构造投影、刷新或确认时的校验/绑定错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProjectionError {
    /// 动态绑定/World 不匹配或已失效。
    Dynamic(DynamicError),
    /// 视图引用了定义中不存在的组件。
    MissingComponentView {
        /// 视图组件 ID。
        component: String,
    },
    /// 视图引用了定义中不存在的字段。
    MissingViewField {
        /// 视图组件 ID。
        component: String,
        /// 视图字段名。
        field: String,
    },
    /// 视图字段类型与定义不一致。
    ViewFieldTypeMismatch {
        /// 视图组件 ID。
        component: String,
        /// 视图字段名。
        field: String,
    },
    /// 视图字段受众与定义不一致（不能靠外部视图放宽权限）。
    ViewFieldAudienceMismatch {
        /// 视图组件 ID。
        component: String,
        /// 视图字段名。
        field: String,
    },
    /// World 中实际值类型与已校验视图不一致。
    ValueTypeMismatch {
        /// 组件 ID。
        component: String,
        /// 字段名。
        field: String,
        /// 期望类型。
        expected: ValueType,
        /// 实际值。
        actual: DynamicValue,
    },
    /// World 中存在重复稳定实体 ID，拒绝任意选择其一。
    DuplicateStableEntityId(StableEntityId),
    /// 可见性代次已耗尽，拒绝回绕。
    GenerationExhausted,
    /// 会话标识已耗尽，拒绝回绕。
    SessionExhausted,
    /// 帧序号已耗尽，拒绝回绕。
    FrameSequenceExhausted,
    /// 观察者尚未通过 [`Projection::connect`] 建立会话。
    NotConnected(ObserverId),
    /// 确认帧使用了当前连接以外的会话。
    SessionMismatch {
        /// 当前活跃会话。
        expected: SessionId,
        /// 收到的会话。
        actual: SessionId,
    },
    /// 确认了尚未生成的帧序号。
    AckBeyondGenerated {
        /// 当前已生成的最大序号（0 表示尚无帧）。
        generated: FrameSequence,
        /// 收到的确认序号。
        incoming: FrameSequence,
    },
}

impl From<DynamicError> for ProjectionError {
    fn from(error: DynamicError) -> Self {
        Self::Dynamic(error)
    }
}

impl fmt::Display for ProjectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Dynamic(error) => write!(f, "动态绑定错误：{error}"),
            Self::MissingComponentView { component } => {
                write!(f, "视图引用了未声明组件 {component}")
            }
            Self::MissingViewField { component, field } => {
                write!(f, "组件 {component} 的视图字段 {field} 未在定义中声明")
            }
            Self::ViewFieldTypeMismatch { component, field } => {
                write!(f, "组件 {component} 的视图字段 {field} 类型与定义不一致")
            }
            Self::ViewFieldAudienceMismatch { component, field } => {
                write!(f, "组件 {component} 的视图字段 {field} 受众与定义不一致")
            }
            Self::ValueTypeMismatch {
                component,
                field,
                expected,
                actual,
            } => write!(
                f,
                "组件 {component} 字段 {field} 期望 {expected:?}，实际读取到 {actual:?}"
            ),
            Self::DuplicateStableEntityId(id) => {
                write!(f, "World 中存在重复稳定实体 ID {}", id.0)
            }
            Self::GenerationExhausted => write!(f, "可见性代次已耗尽"),
            Self::SessionExhausted => write!(f, "会话标识已耗尽"),
            Self::FrameSequenceExhausted => write!(f, "帧序号已耗尽"),
            Self::NotConnected(observer) => write!(f, "观察者 {observer} 尚未建立会话"),
            Self::SessionMismatch { expected, actual } => {
                write!(f, "确认会话 {actual} 与当前会话 {expected} 不一致")
            }
            Self::AckBeyondGenerated {
                generated,
                incoming,
            } => write!(
                f,
                "确认帧序号 {} 超过已生成最大序号 {}",
                incoming.get(),
                generated.get()
            ),
        }
    }
}

impl std::error::Error for ProjectionError {}

/// 客户端/本地状态应用投影帧时的错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApplyError {
    /// 帧属于另一个观察者，拒绝混用基线。
    WrongObserver {
        /// 当前状态绑定的观察者。
        expected: ObserverId,
        /// 帧中的观察者。
        actual: ObserverId,
    },
    /// 尚未握手或断线后尚未重握手，拒绝任何帧（包括携带未知更高代次的帧）。
    SessionNotEstablished {
        /// 当前观察者。
        observer: ObserverId,
    },
    /// 帧会话与本地握手会话不一致（旧会话或伪造会话）。
    SessionMismatch {
        /// 本地当前会话。
        expected: SessionId,
        /// 帧携带的会话。
        actual: SessionId,
    },
    /// 帧序号非单调（旧帧或重复帧），拒绝覆盖当前值。
    StaleFrameSequence {
        /// 已应用的最新序号。
        last_applied: Option<FrameSequence>,
        /// 收到的序号。
        incoming: FrameSequence,
    },
    /// 普通增量帧跳号，必须通过显式全量重同步恢复。
    ResyncRequired {
        /// 期望的下一个连续帧序号。
        expected: FrameSequence,
        /// 收到的帧序号。
        incoming: FrameSequence,
    },
    /// 更新代次旧于当前离线状态，拒绝重新显示已撤销/过期的数据。
    StaleGeneration {
        /// 实体 ID。
        entity: StableEntityId,
        /// 当前离线已知代次。
        current: Option<VisibilityGeneration>,
        /// 收到的代次。
        incoming: VisibilityGeneration,
    },
}

impl fmt::Display for ApplyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongObserver { expected, actual } => {
                write!(
                    f,
                    "投影帧观察者 {actual} 与本地状态观察者 {expected} 不一致"
                )
            }
            Self::SessionNotEstablished { observer } => {
                write!(f, "观察者 {observer} 尚未完成会话握手，拒绝帧")
            }
            Self::SessionMismatch { expected, actual } => write!(
                f,
                "帧会话 {} 与本地会话 {} 不一致",
                actual.get(),
                expected.get()
            ),
            Self::StaleFrameSequence {
                last_applied,
                incoming,
            } => write!(
                f,
                "帧序号 {} 非单调（当前 {:?}）",
                incoming.get(),
                last_applied.map(FrameSequence::get)
            ),
            Self::ResyncRequired { expected, incoming } => write!(
                f,
                "收到跳号增量帧 {}（期望 {}），需要显式全量重同步",
                incoming.get(),
                expected.get()
            ),
            Self::StaleGeneration {
                entity,
                current,
                incoming,
            } => write!(
                f,
                "实体 {} 的更新代次 {} 已过期（当前 {:?}）",
                entity.0,
                incoming.get(),
                current.map(VisibilityGeneration::get)
            ),
        }
    }
}

impl std::error::Error for ApplyError {}

#[derive(Clone, Debug)]
struct PlannedPresentation {
    alias: String,
    scale_factor: f64,
    sample: SampleMethod,
}

#[derive(Clone, Debug)]
struct PlannedField {
    field_id: FieldId,
    value_type: ValueType,
    audience: Audience,
    replication_name: Option<String>,
    presentation: Option<PlannedPresentation>,
}

#[derive(Clone, Debug)]
struct ComponentPlan {
    view: ComponentView,
    type_id: StableTypeId,
    field_ids: BTreeMap<String, FieldId>,
    planned_fields: Vec<PlannedField>,
}

#[derive(Clone, Debug)]
struct ProjectionCatalog {
    components: Vec<ComponentPlan>,
}

impl ProjectionCatalog {
    fn validate(
        definition: &FrozenDefinition,
        views: &FrozenViews,
    ) -> Result<Self, ProjectionError> {
        let mut components = Vec::new();
        for view in views.views() {
            let Some(component_def) = definition.component(&view.component) else {
                return Err(ProjectionError::MissingComponentView {
                    component: view.component.clone(),
                });
            };
            let mut field_ids = BTreeMap::new();
            let mut planned: BTreeMap<FieldId, PlannedField> = BTreeMap::new();
            if let Some(replication) = &view.replication {
                for field in &replication.fields {
                    let field_id = validate_view_field(
                        &view.component,
                        component_def,
                        &field.name,
                        field.value_type,
                        field.audience,
                    )?;
                    field_ids.insert(field.name.clone(), field_id);
                    planned
                        .entry(field_id)
                        .and_modify(|planned| {
                            planned.value_type = field.value_type;
                            planned.audience = field.audience;
                            planned.replication_name = Some(field.name.clone());
                        })
                        .or_insert_with(|| PlannedField {
                            field_id,
                            value_type: field.value_type,
                            audience: field.audience,
                            replication_name: Some(field.name.clone()),
                            presentation: None,
                        });
                }
            }
            if let Some(presentation) = &view.presentation {
                for field in &presentation.fields {
                    let field_id = validate_view_field(
                        &view.component,
                        component_def,
                        &field.source,
                        field.source_type,
                        field.audience,
                    )?;
                    field_ids.insert(field.source.clone(), field_id);
                    let ConvertOp::ScaleF32 { factor } = field.convert;
                    let planned_presentation = PlannedPresentation {
                        alias: field.alias.clone(),
                        scale_factor: factor,
                        sample: field.sample,
                    };
                    planned
                        .entry(field_id)
                        .and_modify(|planned| {
                            planned.presentation = Some(planned_presentation.clone());
                        })
                        .or_insert_with(|| PlannedField {
                            field_id,
                            value_type: field.source_type,
                            audience: field.audience,
                            replication_name: None,
                            presentation: Some(planned_presentation),
                        });
                }
            }
            components.push(ComponentPlan {
                view: view.clone(),
                type_id: component_def.type_id,
                field_ids,
                planned_fields: planned.into_values().collect(),
            });
        }
        Ok(Self { components })
    }
}

fn validate_view_field(
    component_id: &str,
    component: &ComponentDefinition,
    field_name: &str,
    value_type: ValueType,
    audience: crate::definition::Audience,
) -> Result<FieldId, ProjectionError> {
    let Some(field) = component.field(field_name) else {
        return Err(ProjectionError::MissingViewField {
            component: component_id.to_string(),
            field: field_name.to_string(),
        });
    };
    if field.value_type != value_type {
        return Err(ProjectionError::ViewFieldTypeMismatch {
            component: component_id.to_string(),
            field: field_name.to_string(),
        });
    }
    if field.audience != audience {
        return Err(ProjectionError::ViewFieldAudienceMismatch {
            component: component_id.to_string(),
            field: field_name.to_string(),
        });
    }
    Ok(field.id)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ComponentAuthKey {
    component: String,
    replication: Vec<FieldId>,
    presentation: Vec<(FieldId, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct EntityAuthKey {
    owner: bool,
    present_components: Vec<String>,
    visible_components: Vec<ComponentAuthKey>,
}

#[derive(Clone, Default)]
struct ObserverState {
    session: Option<SessionId>,
    subscriptions: BTreeSet<u64>,
    baseline: BTreeMap<u64, ProjectedEntity>,
    auth_keys: BTreeMap<u64, EntityAuthKey>,
    generations: BTreeMap<u64, VisibilityGeneration>,
    dirty: BTreeSet<u64>,
    /// 对端可能持有的实体；`None` 表示当前基线仍可见，
    /// `Some(seq)` 表示已撤销且待确认边界覆盖的移除帧序号。
    possible_remote: BTreeMap<u64, Option<u64>>,
    generation_counter: u64,
    generated_seq: u64,
    acked_seq: u64,
    wire_catalog_version: u64,
    wire_catalog_fields: Option<Vec<PublicFieldDescriptor>>,
}

impl ObserverState {
    fn next_generation(&mut self, entity: u64) -> Result<VisibilityGeneration, ProjectionError> {
        let next = self
            .generation_counter
            .checked_add(1)
            .ok_or(ProjectionError::GenerationExhausted)?;
        self.generation_counter = next;
        let generation = VisibilityGeneration(next);
        self.generations.insert(entity, generation);
        Ok(generation)
    }

    fn next_sequence(&mut self) -> Result<FrameSequence, ProjectionError> {
        let next = self
            .generated_seq
            .checked_add(1)
            .ok_or(ProjectionError::FrameSequenceExhausted)?;
        self.generated_seq = next;
        Ok(FrameSequence(next))
    }

    /// 确认边界已覆盖的撤销历史可以回收：仍存活的基线实体保留，
    /// 不再可见且最后一次通知已被确认的实体的移除记录与代次墓碑删除。
    fn prune_acked_history(&mut self) {
        let acked = self.acked_seq;
        let baseline = &self.baseline;
        self.possible_remote.retain(|key, revoked_at| {
            baseline.contains_key(key) || revoked_at.is_none_or(|removed_at| removed_at > acked)
        });
        let possible_remote = &self.possible_remote;
        self.generations
            .retain(|key, _| baseline.contains_key(key) || possible_remote.contains_key(key));
    }
}

fn record_possible_remote(
    state: &mut ObserverState,
    updates: &[ProjectedEntityUpdate],
    sequence: FrameSequence,
) {
    let sequence = sequence.get();
    for update in updates {
        match update {
            ProjectedEntityUpdate::Full(entity) => {
                state.possible_remote.insert(entity.id.0, None);
            }
            ProjectedEntityUpdate::Removed(removal) => {
                // 保留最早的未确认移除序号：后续重复重同步不会推迟确认回收。
                state
                    .possible_remote
                    .entry(removal.id.0)
                    .and_modify(|revoked_at| {
                        if revoked_at.is_none() {
                            *revoked_at = Some(sequence);
                        }
                    })
                    .or_insert(Some(sequence));
            }
        }
    }
}

/// 逐观察者投影器：本地与远端共用同一份授权/字段过滤结果。
///
/// 构造时校验视图与定义、定义与目标 World 的绑定；刷新只读访问 World，并按观察者
/// 保存独立基线、连接会话、帧序号与交付确认状态。自身不发送任何网络消息。
pub struct Projection {
    catalog: ProjectionCatalog,
    dynamic: DynamicWorld,
    observers: BTreeMap<ObserverId, ObserverState>,
    owners: BTreeMap<u64, BTreeSet<ObserverId>>,
    next_session_id: u64,
}

impl Projection {
    /// 校验视图/定义/World 归属后创建投影器。
    ///
    /// 这里只用 [`DynamicWorld`] 既有接口核对活跃绑定；后续刷新均通过只读访问。
    pub fn new(
        world: &mut World,
        definition: &FrozenDefinition,
        views: &FrozenViews,
        dynamic: &DynamicWorld,
    ) -> Result<Self, ProjectionError> {
        let catalog = ProjectionCatalog::validate(definition, views)?;
        {
            let _ = dynamic.read_only(world).map_err(ProjectionError::Dynamic)?;
        }
        let _ = DynamicWorld::bind(world, definition).map_err(ProjectionError::Dynamic)?;
        {
            let _ = dynamic.read_only(world).map_err(ProjectionError::Dynamic)?;
        }
        Ok(Self {
            catalog,
            dynamic: dynamic.clone(),
            observers: BTreeMap::new(),
            owners: BTreeMap::new(),
            next_session_id: 1,
        })
    }

    /// 直接从已冻结的模拟装配结果创建投影器。
    pub fn from_compiled(
        world: &mut World,
        compiled: &CompiledSimulation,
        dynamic: &DynamicWorld,
    ) -> Result<Self, ProjectionError> {
        Self::new(world, compiled.definition(), compiled.views(), dynamic)
    }

    /// 建立/重连握手，返回新会话标识。
    ///
    /// 重连不会继承旧订阅、基线或所有权：新会话从空权限开始，需调用者重新授予。
    pub fn connect(&mut self, observer: ObserverId) -> Result<SessionId, ProjectionError> {
        if let Some(state) = self.observers.get(&observer) {
            if let Some(session) = state.session {
                return Ok(session);
            }
        }
        let raw = self.next_session_id;
        let next = raw
            .checked_add(1)
            .ok_or(ProjectionError::SessionExhausted)?;
        self.next_session_id = next;
        let session = SessionId(raw);
        self.remove_owner_everywhere(observer);
        let state = self.observers.entry(observer).or_default();
        state.session = Some(session);
        state.subscriptions.clear();
        state.baseline.clear();
        state.auth_keys.clear();
        state.generations.clear();
        state.dirty.clear();
        state.possible_remote.clear();
        state.generation_counter = 0;
        state.generated_seq = 0;
        state.acked_seq = 0;
        state.wire_catalog_version = 0;
        state.wire_catalog_fields = None;
        Ok(session)
    }

    /// 观察者是否已建立活跃会话。
    #[must_use]
    pub fn is_connected(&self, observer: ObserverId) -> bool {
        self.observers
            .get(&observer)
            .is_some_and(|state| state.session.is_some())
    }

    /// 模拟断线：清除会话、订阅、基线、旧代次墓碑、交付状态与所有权，并回收观察者状态。
    pub fn disconnect(&mut self, observer: ObserverId) {
        self.remove_owner_everywhere(observer);
        self.observers.remove(&observer);
    }

    /// 显式订阅实体；未连接、重复订阅或观察者不存在时返回 `false`。
    pub fn subscribe(&mut self, observer: ObserverId, entity: StableEntityId) -> bool {
        let Some(state) = self.observers.get_mut(&observer) else {
            return false;
        };
        if state.session.is_none() {
            return false;
        }
        let inserted = state.subscriptions.insert(entity.0);
        if inserted {
            state.dirty.insert(entity.0);
        }
        inserted
    }

    /// 取消订阅；不存在或未连接时返回 `false`。
    pub fn unsubscribe(&mut self, observer: ObserverId, entity: StableEntityId) -> bool {
        match self.observers.get_mut(&observer) {
            Some(state) if state.session.is_some() => {
                let removed = state.subscriptions.remove(&entity.0);
                if removed {
                    state.dirty.insert(entity.0);
                }
                removed
            }
            _ => false,
        }
    }

    /// 授权单一所有者；`None` 清除所有权。
    ///
    /// 目标观察者必须已连接；转移所有权时同时更新可见性代次（即使数值不变）。
    pub fn set_owner(&mut self, entity: StableEntityId, owner: Option<ObserverId>) -> bool {
        if let Some(owner) = owner {
            if !self.is_connected(owner) {
                return false;
            }
        }
        let before = self.effective_owner(entity.0);
        match owner {
            Some(owner) => {
                let mut owners = BTreeSet::new();
                owners.insert(owner);
                self.owners.insert(entity.0, owners);
            }
            None => {
                self.owners.remove(&entity.0);
            }
        }
        let after = self.effective_owner(entity.0);
        if before != after {
            self.mark_owner_change(entity.0, before, after);
        }
        true
    }

    /// 追加所有者授权；未连接时返回 `false`。
    ///
    /// 若最终出现多个所有者，受限字段按默认收紧全部隐藏。
    pub fn grant_owner(&mut self, entity: StableEntityId, observer: ObserverId) -> bool {
        if !self.is_connected(observer) {
            return false;
        }
        let before = self.effective_owner(entity.0);
        let inserted = self.owners.entry(entity.0).or_default().insert(observer);
        if inserted {
            let after = self.effective_owner(entity.0);
            if before != after {
                self.mark_owner_change(entity.0, before, after);
            }
        }
        inserted
    }

    /// 撤销一名所有者授权。
    pub fn revoke_owner(&mut self, entity: StableEntityId, observer: ObserverId) -> bool {
        let before = self.effective_owner(entity.0);
        let removed = self
            .owners
            .get_mut(&entity.0)
            .is_some_and(|owners| owners.remove(&observer));
        if !removed {
            return false;
        }
        if self.owners.get(&entity.0).is_some_and(BTreeSet::is_empty) {
            self.owners.remove(&entity.0);
        }
        let after = self.effective_owner(entity.0);
        if before != after {
            self.mark_owner_change(entity.0, before, after);
        }
        true
    }

    /// 刷新单个观察者的投影；只读访问 `world`，不推进模拟或发送协议消息。
    ///
    /// 刷新在克隆的暂存状态上事务式完成：任一实体出错都不会提交前面实体的基线、
    /// 代次、脏标记或帧序号。
    pub fn refresh_observer(
        &mut self,
        world: &World,
        observer: ObserverId,
    ) -> Result<ObserverFrame, ProjectionError> {
        let Self {
            catalog,
            dynamic,
            observers,
            owners,
            ..
        } = self;
        let read_only = dynamic.read_only(world).map_err(ProjectionError::Dynamic)?;
        let Some(state) = observers.get_mut(&observer) else {
            return Err(ProjectionError::NotConnected(observer));
        };
        let Some(session) = state.session else {
            return Err(ProjectionError::NotConnected(observer));
        };
        let mut staged = state.clone();
        let updates =
            compute_projection_updates(&read_only, world, catalog, owners, observer, &mut staged)?;
        let sequence = staged.next_sequence()?;
        record_possible_remote(&mut staged, &updates, sequence);
        *state = staged;
        Ok(ObserverFrame {
            observer,
            session,
            sequence,
            kind: FrameKind::Incremental,
            updates,
        })
    }

    /// 逐连接重同步：基于当前授权生成新帧，覆盖此前可能丢失的帧。
    ///
    /// 仍在可见集内的实体发送完整授权状态；当前会话曾生成过但已不可见的实体只发送
    /// 移除消息，绝不会重发已撤销字段。新帧使用同一会话的下一个单调序号。
    pub fn resync_observer(
        &mut self,
        world: &World,
        observer: ObserverId,
    ) -> Result<ObserverFrame, ProjectionError> {
        let Self {
            catalog,
            dynamic,
            observers,
            owners,
            ..
        } = self;
        let read_only = dynamic.read_only(world).map_err(ProjectionError::Dynamic)?;
        let Some(state) = observers.get_mut(&observer) else {
            return Err(ProjectionError::NotConnected(observer));
        };
        let Some(session) = state.session else {
            return Err(ProjectionError::NotConnected(observer));
        };
        let mut staged = state.clone();
        let _ =
            compute_projection_updates(&read_only, world, catalog, owners, observer, &mut staged)?;

        let mut keys: BTreeSet<u64> = staged.baseline.keys().copied().collect();
        keys.extend(staged.possible_remote.keys().copied());
        let mut updates = Vec::new();
        for key in keys {
            if let Some(entity) = staged.baseline.get(&key).cloned() {
                updates.push(ProjectedEntityUpdate::Full(entity));
            } else if staged.possible_remote.contains_key(&key) {
                let generation = match staged.generations.get(&key).copied() {
                    Some(generation) => generation,
                    None => staged.next_generation(key)?,
                };
                updates.push(ProjectedEntityUpdate::Removed(ProjectedEntityRemoval {
                    id: StableEntityId(key),
                    generation,
                }));
            }
        }
        let sequence = staged.next_sequence()?;
        record_possible_remote(&mut staged, &updates, sequence);
        *state = staged;
        Ok(ObserverFrame {
            observer,
            session,
            sequence,
            kind: FrameKind::FullResync,
            updates,
        })
    }

    /// 逐连接累计确认：确认某会话帧序号及之前所有帧。
    pub fn acknowledge(
        &mut self,
        observer: ObserverId,
        session: SessionId,
        sequence: FrameSequence,
    ) -> Result<(), ProjectionError> {
        let Some(state) = self.observers.get_mut(&observer) else {
            return Err(ProjectionError::NotConnected(observer));
        };
        let Some(active) = state.session else {
            return Err(ProjectionError::NotConnected(observer));
        };
        if session != active {
            return Err(ProjectionError::SessionMismatch {
                expected: active,
                actual: session,
            });
        }
        if sequence.get() == 0 || sequence.get() > state.generated_seq {
            return Err(ProjectionError::AckBeyondGenerated {
                generated: FrameSequence(state.generated_seq),
                incoming: sequence,
            });
        }
        if sequence.get() > state.acked_seq {
            state.acked_seq = sequence.get();
            state.prune_acked_history();
        }
        Ok(())
    }

    /// 查询逐连接交付状态；未连接时返回 `None`。
    #[must_use]
    pub fn delivery_status(&self, observer: ObserverId) -> Option<DeliveryStatus> {
        let state = self.observers.get(&observer)?;
        let session = state.session?;
        let unacknowledged = state.generated_seq.saturating_sub(state.acked_seq);
        Some(DeliveryStatus {
            observer,
            session,
            last_generated: (state.generated_seq > 0).then_some(FrameSequence(state.generated_seq)),
            last_acknowledged: (state.acked_seq > 0).then_some(FrameSequence(state.acked_seq)),
            unacknowledged_frames: usize::try_from(unacknowledged).unwrap_or(usize::MAX),
        })
    }

    fn effective_owner(&self, entity: u64) -> Option<ObserverId> {
        let owners = self.owners.get(&entity)?;
        if owners.len() != 1 {
            return None;
        }
        owners.iter().next().copied()
    }

    fn remove_owner_everywhere(&mut self, observer: ObserverId) {
        let entities: Vec<u64> = self
            .owners
            .iter()
            .filter(|(_, owners)| owners.contains(&observer))
            .map(|(entity, _)| *entity)
            .collect();
        for entity in entities {
            let before = self.effective_owner(entity);
            let empty = self.owners.get_mut(&entity).is_some_and(|owners| {
                owners.remove(&observer);
                owners.is_empty()
            });
            if empty {
                self.owners.remove(&entity);
            }
            let after = self.effective_owner(entity);
            if before != after {
                self.mark_owner_change(entity, before, after);
            }
        }
    }

    fn mark_owner_change(
        &mut self,
        entity: u64,
        before: Option<ObserverId>,
        after: Option<ObserverId>,
    ) {
        for observer in [before, after].into_iter().flatten() {
            if let Some(state) = self.observers.get_mut(&observer) {
                if state.subscriptions.contains(&entity) {
                    state.dirty.insert(entity);
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum EntityLookup {
    One(Entity),
    Duplicate,
}

fn compute_projection_updates(
    read_only: &ReadOnlyView<'_>,
    world: &World,
    catalog: &ProjectionCatalog,
    owners: &BTreeMap<u64, BTreeSet<ObserverId>>,
    observer: ObserverId,
    state: &mut ObserverState,
) -> Result<Vec<ProjectedEntityUpdate>, ProjectionError> {
    let mut by_stable: BTreeMap<u64, EntityLookup> = BTreeMap::new();
    if !state.subscriptions.is_empty() {
        for entity_ref in world.iter_entities() {
            let entity = entity_ref.id();
            match read_only.stable_entity_id(entity) {
                Ok(stable) => match by_stable.entry(stable.0) {
                    Entry::Vacant(entry) => {
                        entry.insert(EntityLookup::One(entity));
                    }
                    Entry::Occupied(mut entry) => {
                        entry.insert(EntityLookup::Duplicate);
                    }
                },
                Err(DynamicError::MissingComponent { .. }) => {}
                Err(error) => return Err(ProjectionError::Dynamic(error)),
            }
        }
    }

    let mut candidates: BTreeSet<u64> = state.subscriptions.iter().copied().collect();
    candidates.extend(state.baseline.keys().copied());
    candidates.extend(state.auth_keys.keys().copied());
    candidates.extend(state.dirty.iter().copied());

    let mut updates = Vec::new();
    for stable_key in candidates {
        let stable = StableEntityId(stable_key);
        let dirty = state.dirty.remove(&stable_key);
        let raw = if state.subscriptions.contains(&stable_key) {
            match by_stable.get(&stable_key) {
                Some(EntityLookup::One(entity)) => Some(*entity),
                Some(EntityLookup::Duplicate) => {
                    return Err(ProjectionError::DuplicateStableEntityId(stable));
                }
                None => None,
            }
        } else {
            None
        };
        let computed = match raw {
            Some(entity) => {
                let owner = owners
                    .get(&stable_key)
                    .is_some_and(|set| set.len() == 1 && set.contains(&observer));
                Some(read_entity_projection(read_only, catalog, entity, owner)?)
            }
            None => None,
        };

        match computed {
            Some((components, key)) => {
                state.possible_remote.insert(stable_key, None);
                let same_auth = !dirty && state.auth_keys.get(&stable_key) == Some(&key);
                if same_auth {
                    if let Some(previous) = state.baseline.get_mut(&stable_key) {
                        if previous.components == components {
                            continue;
                        }
                        let replacement = ProjectedEntity {
                            id: stable,
                            generation: previous.generation,
                            components,
                        };
                        *previous = replacement.clone();
                        updates.push(ProjectedEntityUpdate::Full(replacement));
                        continue;
                    }
                }
                let generation = state.next_generation(stable_key)?;
                let projected = ProjectedEntity {
                    id: stable,
                    generation,
                    components,
                };
                state.auth_keys.insert(stable_key, key);
                state.baseline.insert(stable_key, projected.clone());
                updates.push(ProjectedEntityUpdate::Full(projected));
            }
            None => {
                let had_baseline = state.baseline.remove(&stable_key).is_some();
                state.auth_keys.remove(&stable_key);
                if had_baseline {
                    let generation = state.next_generation(stable_key)?;
                    state.possible_remote.entry(stable_key).or_insert(None);
                    updates.push(ProjectedEntityUpdate::Removed(ProjectedEntityRemoval {
                        id: stable,
                        generation,
                    }));
                }
            }
        }
    }
    Ok(updates)
}

fn read_entity_projection(
    read_only: &ReadOnlyView<'_>,
    catalog: &ProjectionCatalog,
    entity: Entity,
    owner: bool,
) -> Result<(Vec<ProjectedComponent>, EntityAuthKey), ProjectionError> {
    let mut components = Vec::new();
    let mut present_components = Vec::new();
    let mut visible_components = Vec::new();

    for plan in &catalog.components {
        if !read_only
            .has_component(entity, plan.type_id)
            .map_err(ProjectionError::Dynamic)?
        {
            continue;
        }
        present_components.push(plan.view.component.clone());
        let Ok(visible) = visible_view(&plan.view, true, owner) else {
            continue;
        };

        let mut replication = Vec::new();
        let mut presentation = Vec::new();
        let mut replication_ids = Vec::new();
        let mut presentation_keys = Vec::new();

        for field in visible.replication {
            let Some(field_id) = plan.field_ids.get(&field.name).copied() else {
                return Err(ProjectionError::MissingViewField {
                    component: plan.view.component.clone(),
                    field: field.name.clone(),
                });
            };
            let raw = read_only
                .read_field(entity, plan.type_id, field_id)
                .map_err(ProjectionError::Dynamic)?;
            let value = replication_value(&plan.view.component, field, raw)?;
            replication.push(ProjectedReplicationField {
                field_id,
                name: field.name.clone(),
                value,
            });
            replication_ids.push(field_id);
        }

        for field in visible.presentation {
            let Some(field_id) = plan.field_ids.get(&field.source).copied() else {
                return Err(ProjectionError::MissingViewField {
                    component: plan.view.component.clone(),
                    field: field.source.clone(),
                });
            };
            let raw = read_only
                .read_field(entity, plan.type_id, field_id)
                .map_err(ProjectionError::Dynamic)?;
            let source = source_field_value(&plan.view.component, field, raw)?;
            let raw_value =
                projected_raw_value(&plan.view.component, field.source_type, &field.source, raw)?;
            let Some(value) = field.display_value(source) else {
                continue;
            };
            presentation.push(ProjectedPresentationField {
                source_field_id: field_id,
                alias: field.alias.clone(),
                value,
                sample: field.sample,
                raw_value,
            });
            presentation_keys.push((field_id, field.alias.clone()));
        }

        if !replication.is_empty() || !presentation.is_empty() {
            visible_components.push(ComponentAuthKey {
                component: plan.view.component.clone(),
                replication: replication_ids,
                presentation: presentation_keys,
            });
            components.push(ProjectedComponent {
                component: plan.view.component.clone(),
                replication,
                presentation,
            });
        }
    }

    Ok((
        components,
        EntityAuthKey {
            owner,
            present_components,
            visible_components,
        },
    ))
}

fn projected_raw_value(
    component: &str,
    expected: ValueType,
    field_name: &str,
    actual: DynamicValue,
) -> Result<ProjectedValue, ProjectionError> {
    match (expected, actual) {
        (ValueType::I32, DynamicValue::I32(value)) => Ok(ProjectedValue::I32(value)),
        (ValueType::Bool, DynamicValue::Bool(value)) => Ok(ProjectedValue::Bool(value)),
        (ValueType::StableEntityId, DynamicValue::StableEntityId(value)) => {
            Ok(ProjectedValue::StableEntityId(value))
        }
        (expected, actual) => Err(ProjectionError::ValueTypeMismatch {
            component: component.to_string(),
            field: field_name.to_string(),
            expected,
            actual,
        }),
    }
}

fn replication_value(
    component: &str,
    field: &ReplicationFieldView,
    actual: DynamicValue,
) -> Result<ProjectedValue, ProjectionError> {
    projected_raw_value(component, field.value_type, &field.name, actual)
}

fn source_field_value(
    component: &str,
    field: &PresentationFieldView,
    actual: DynamicValue,
) -> Result<FieldValue, ProjectionError> {
    match (field.source_type, actual) {
        (ValueType::I32, DynamicValue::I32(value)) => Ok(FieldValue::I32(value)),
        (ValueType::Bool, DynamicValue::Bool(value)) => Ok(FieldValue::Bool(value)),
        (expected, actual) => Err(ProjectionError::ValueTypeMismatch {
            component: component.to_string(),
            field: field.source.clone(),
            expected,
            actual,
        }),
    }
}

/// 本地/客户端侧的一份观察者投影基线；通过握手绑定观察者与会话。
#[derive(Clone, Debug, PartialEq)]
pub struct ProjectedState {
    observer: ObserverId,
    session: Option<SessionId>,
    last_sequence: u64,
    entities: BTreeMap<u64, ProjectedEntity>,
    generations: BTreeMap<u64, VisibilityGeneration>,
}

impl ProjectedState {
    /// 为指定观察者创建尚未握手、尚未绑定会话的空基线。
    #[must_use]
    pub fn new(observer: ObserverId) -> Self {
        Self {
            observer,
            session: None,
            last_sequence: 0,
            entities: BTreeMap::new(),
            generations: BTreeMap::new(),
        }
    }

    /// 本状态绑定的观察者。
    #[must_use]
    pub fn observer(&self) -> ObserverId {
        self.observer
    }

    /// 当前已握手会话；断线或未握手时为 `None`。
    #[must_use]
    pub fn session(&self) -> Option<SessionId> {
        self.session
    }

    /// 完成/重连握手：绑定新会话并丢弃当前实体、旧代次墓碑与旧序号。
    ///
    /// 在调用本方法前，[`Self::apply_frame`] 会拒绝所有帧，包括携带未知更高代次的帧。
    pub fn establish_session(&mut self, session: SessionId) {
        self.session = Some(session);
        self.last_sequence = 0;
        self.entities.clear();
        self.generations.clear();
    }

    /// 标记断线：清除当前实体、旧代次墓碑与活跃会话，并拒绝旧帧直到重新握手。
    pub fn disconnect(&mut self) {
        self.session = None;
        self.last_sequence = 0;
        self.entities.clear();
        self.generations.clear();
    }

    /// 当前可见实体（按稳定 ID 排序）。
    pub fn entities(&self) -> impl Iterator<Item = &ProjectedEntity> {
        self.entities.values()
    }

    /// 按稳定 ID 取当前实体投影。
    #[must_use]
    pub fn entity(&self, id: StableEntityId) -> Option<&ProjectedEntity> {
        self.entities.get(&id.0)
    }

    /// 实体当前（含已移除墓碑）的最高可见性代次。
    #[must_use]
    pub fn generation(&self, id: StableEntityId) -> Option<VisibilityGeneration> {
        self.generations.get(&id.0).copied()
    }

    /// 原子地应用一整帧。
    ///
    /// 顺序校验：观察者绑定、会话已握手、会话一致、帧序号严格递增、全部实体代次；
    /// 任一项失败都不修改本地状态。
    pub fn apply_frame(&mut self, frame: &ObserverFrame) -> Result<(), ApplyError> {
        if frame.observer != self.observer {
            return Err(ApplyError::WrongObserver {
                expected: self.observer,
                actual: frame.observer,
            });
        }
        let Some(active_session) = self.session else {
            return Err(ApplyError::SessionNotEstablished {
                observer: self.observer,
            });
        };
        if frame.session != active_session {
            return Err(ApplyError::SessionMismatch {
                expected: active_session,
                actual: frame.session,
            });
        }
        self.validate_sequence(frame.kind, frame.sequence)?;
        let mut generations = self.generations.clone();
        let mut present: BTreeSet<u64> = self.entities.keys().copied().collect();
        for update in &frame.updates {
            validate_update(&mut generations, &mut present, update)?;
        }
        for update in &frame.updates {
            self.commit_update(update);
        }
        if frame.kind == FrameKind::FullResync {
            let full_ids: BTreeSet<u64> = frame
                .updates
                .iter()
                .filter_map(|update| match update {
                    ProjectedEntityUpdate::Full(entity) => Some(entity.id.0),
                    ProjectedEntityUpdate::Removed(_) => None,
                })
                .collect();
            self.entities.retain(|key, _| full_ids.contains(key));
        }
        self.last_sequence = frame.sequence.get();
        Ok(())
    }

    fn validate_sequence(
        &self,
        kind: FrameKind,
        sequence: FrameSequence,
    ) -> Result<(), ApplyError> {
        if sequence.get() == 0 || sequence.get() <= self.last_sequence {
            return Err(ApplyError::StaleFrameSequence {
                last_applied: (self.last_sequence > 0).then_some(FrameSequence(self.last_sequence)),
                incoming: sequence,
            });
        }
        if kind == FrameKind::Incremental {
            let expected = FrameSequence(self.last_sequence.saturating_add(1));
            if sequence > expected {
                return Err(ApplyError::ResyncRequired {
                    expected,
                    incoming: sequence,
                });
            }
        }
        Ok(())
    }

    fn commit_update(&mut self, update: &ProjectedEntityUpdate) {
        match update {
            ProjectedEntityUpdate::Full(entity) => {
                self.generations.insert(entity.id.0, entity.generation);
                self.entities.insert(entity.id.0, entity.clone());
            }
            ProjectedEntityUpdate::Removed(removal) => {
                self.generations.insert(removal.id.0, removal.generation);
                self.entities.remove(&removal.id.0);
            }
        }
    }
}

fn validate_update(
    generations: &mut BTreeMap<u64, VisibilityGeneration>,
    present: &mut BTreeSet<u64>,
    update: &ProjectedEntityUpdate,
) -> Result<(), ApplyError> {
    match update {
        ProjectedEntityUpdate::Full(entity) => {
            let incoming = entity.generation;
            let key = entity.id.0;
            let current = generations.get(&key).copied();
            if incoming.get() == 0 {
                return Err(ApplyError::StaleGeneration {
                    entity: entity.id,
                    current,
                    incoming,
                });
            }
            if let Some(current_generation) = current {
                if incoming < current_generation
                    || (incoming == current_generation && !present.contains(&key))
                {
                    return Err(ApplyError::StaleGeneration {
                        entity: entity.id,
                        current,
                        incoming,
                    });
                }
            }
            generations.insert(key, incoming);
            present.insert(key);
        }
        ProjectedEntityUpdate::Removed(removal) => {
            let incoming = removal.generation;
            let key = removal.id.0;
            let current = generations.get(&key).copied();
            if incoming.get() == 0 {
                return Err(ApplyError::StaleGeneration {
                    entity: removal.id,
                    current,
                    incoming,
                });
            }
            if let Some(current_generation) = current {
                if incoming < current_generation
                    || (incoming == current_generation && present.contains(&key))
                {
                    return Err(ApplyError::StaleGeneration {
                        entity: removal.id,
                        current,
                        incoming,
                    });
                }
            }
            generations.insert(key, incoming);
            present.remove(&key);
        }
    }
    Ok(())
}
