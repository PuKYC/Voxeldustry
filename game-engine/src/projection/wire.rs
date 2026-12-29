//! RFC §10.2 有界版本化逐连接字节协议（不接 Replicon）。
//!
//! 发送端先按观察者当前授权生成公共字段目录与数据帧，再编码字节；帧内只包含稳定实体/
//! 组件/字段 ID 与原始整数、布尔或稳定实体引用，不包含展示 float、私有字段、内部类型
//! 或整份定义。接收端先校验版本、预算、目录与类型，再按目录重建展示字段。

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};

use super::*;
use crate::definition::views::{
    field_visible, ConvertOp, PresentationFieldView, SampleMethod, ViewValueType,
};

/// 字节协议版本号。
pub const WIRE_PROTOCOL_VERSION: u16 = 2;
/// 每连接帧与目录的绝对字节上限（调用方预算更大时也会被此值封顶）。
pub const MAX_WIRE_BYTES: usize = 16 * 1024;
/// 单连接公共字段目录条目上限。
pub const MAX_WIRE_CATALOG_FIELDS: usize = 256;
/// 单帧/单分片实体更新数量上限。
pub const MAX_WIRE_UPDATES: usize = 128;
/// 单实体组件数量上限。
pub const MAX_WIRE_COMPONENTS: usize = 16;
/// 单组件字段数量上限。
pub const MAX_WIRE_FIELDS_PER_COMPONENT: usize = 32;
/// 单字符串（稳定 ID、字段名、别名）字节上限。
pub const MAX_WIRE_STRING_BYTES: usize = 256;
/// 单帧有界分片数量硬上限。
pub const MAX_WIRE_CHUNKS: usize = 16;
/// 单帧分片重组后的实体更新总量硬上限。
pub const MAX_WIRE_CHUNKED_UPDATES: usize = MAX_WIRE_UPDATES * MAX_WIRE_CHUNKS;
/// 单帧分片重组后的字段总量硬上限。
pub const MAX_WIRE_CHUNKED_FIELDS: usize = 65_536;
/// 单帧分片重组后的所有分片字节总量硬上限（含线上传输包装字节）。
pub const MAX_WIRE_CHUNKED_BYTES: usize = MAX_WIRE_BYTES * MAX_WIRE_CHUNKS;

const WIRE_MAGIC: u32 = 0x5658_5250; // "VXRP"

/// 逐连接公共字段目录版本。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CatalogVersion(u64);

impl CatalogVersion {
    /// 裸值。
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for CatalogVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// 字节协议允许的原始值类型；不含任何展示 float。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireValueType {
    /// `i32`。
    I32,
    /// `bool`。
    Bool,
    /// 稳定实体引用。
    StableEntityId,
}

impl WireValueType {
    fn from_definition(value_type: ValueType) -> Self {
        match value_type {
            ValueType::I32 => Self::I32,
            ValueType::Bool => Self::Bool,
            ValueType::StableEntityId => Self::StableEntityId,
        }
    }
}

/// 握手目录中的公开展示派生描述。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicPresentationDescriptor {
    /// 展示别名（公开表现目录的一部分）。
    pub alias: String,
    /// 缩放因子 `f64::to_bits()`，接收端按目录重建展示值。
    pub scale_bits: u64,
    /// 采样方式。
    pub sample: SampleMethod,
}

/// 握手目录中的一个已授权公开字段。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicFieldDescriptor {
    /// 稳定组件 ID。
    pub component: String,
    /// 该组件内稳定字段 ID。
    pub field_id: FieldId,
    /// 原始值类型。
    pub value_type: WireValueType,
    /// 若参与复制，则为公开复制字段名。
    pub replication: Option<String>,
    /// 若参与展示派生，则为公开展示描述。
    pub presentation: Option<PublicPresentationDescriptor>,
}

/// 逐连接公共字段目录；权限变化时版本递增并重新握手刷新。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicFieldCatalog {
    /// 目录版本。
    pub version: CatalogVersion,
    /// 仅含已授权公开字段，按组件/字段 ID 稳定排序。
    pub fields: Vec<PublicFieldDescriptor>,
}

/// 字节协议编解码/握手/重同步错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WireError {
    /// 投影层会话、确认或动态错误。
    Projection(ProjectionError),
    /// 结构/字段/编码严格校验错误。
    Malformed(String),
    /// 解码结束后存在多余字节。
    TrailingBytes(usize),
    /// 实际字节数超过连接预算。
    OverBudget {
        /// 实际或下界字节数。
        actual: usize,
        /// 生效上限。
        limit: usize,
    },
    /// 条目数量或字符串长度超过有界上限。
    LimitExceeded(&'static str),
    /// 协议版本不匹配。
    VersionMismatch {
        /// 支持版本。
        expected: u16,
        /// 收到版本。
        actual: u16,
    },
    /// 编码目标观察者与帧观察者不一致，或接收字节绑定了其他观察者。
    WrongObserver {
        /// 目标观察者。
        expected: ObserverId,
        /// 帧观察者。
        actual: ObserverId,
    },
    /// 帧/握手会话与当前连接不一致。
    SessionMismatch {
        /// 当前会话。
        expected: SessionId,
        /// 收到会话。
        actual: SessionId,
    },
    /// 尚未收到握手目录，拒绝帧。
    HandshakeRequired,
    /// 重放了旧会话握手，拒绝回退会话与目录。
    StaleSession {
        /// 收到会话。
        incoming: SessionId,
        /// 已见过的最高会话。
        highest: SessionId,
    },
    /// 帧目录版本与当前握手目录不一致，需要目录刷新/重同步。
    CatalogVersionMismatch {
        /// 当前目录版本。
        expected: CatalogVersion,
        /// 帧携带版本。
        actual: CatalogVersion,
    },
    /// 帧引用了目录未授权的字段。
    UnauthorizedField {
        /// 组件 ID。
        component: String,
        /// 字段 ID。
        field_id: FieldId,
    },
    /// 全量更新涉及当前未订阅实体。
    UnauthorizedEntity(StableEntityId),
    /// 原始值类型与目录不符。
    TypeMismatch {
        /// 组件 ID。
        component: String,
        /// 字段 ID。
        field_id: FieldId,
    },
    /// 帧内同一字段的复制/展示原始值不一致。
    InconsistentField {
        /// 组件 ID。
        component: String,
        /// 字段 ID。
        field_id: FieldId,
    },
    /// 帧内字段与目录/帧描述不一致。
    DescriptorMismatch {
        /// 组件 ID。
        component: String,
        /// 字段 ID。
        field_id: FieldId,
    },
    /// 帧内重复实体更新。
    DuplicateEntity(StableEntityId),
    /// 帧内重复组件。
    DuplicateComponent(String),
    /// 帧内重复字段。
    DuplicateField {
        /// 组件 ID。
        component: String,
        /// 字段 ID。
        field_id: FieldId,
    },
    /// 目录重复字段。
    DuplicateCatalogField {
        /// 组件 ID。
        component: String,
        /// 字段 ID。
        field_id: FieldId,
    },
    /// 目录版本/IPC 序号耗尽。
    CatalogVersionExhausted,
    /// 收到分片包但调用了只支持旧单包/握手的 [`WireReceiver::receive`]。
    ChunkedFrameRequired,
    /// 分片元数据与当前暂存帧不一致（混入其他帧/会话/目录/序号的分片）。
    ChunkMismatch {
        /// 当前暂存帧序号。
        expected_sequence: FrameSequence,
        /// 收到的分片帧序号。
        actual_sequence: FrameSequence,
    },
    /// 同一帧收到重复分片。
    DuplicateChunk {
        /// 分片所属帧序号。
        sequence: FrameSequence,
        /// 重复的分片下标。
        index: u32,
    },
    /// 分片重组后更新总数与声明不一致。
    ChunkUpdateCountMismatch {
        /// 声明的更新总数。
        declared: usize,
        /// 实际收到的更新总数。
        actual: usize,
    },
    /// 客户端应用解码帧失败。
    Apply(ApplyError),
}

impl From<ProjectionError> for WireError {
    fn from(error: ProjectionError) -> Self {
        Self::Projection(error)
    }
}

impl From<ApplyError> for WireError {
    fn from(error: ApplyError) -> Self {
        Self::Apply(error)
    }
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Projection(error) => write!(f, "投影错误：{error}"),
            Self::Malformed(message) => write!(f, "协议格式错误：{message}"),
            Self::TrailingBytes(count) => write!(f, "协议帧尾部存在 {count} 个多余字节"),
            Self::OverBudget { actual, limit } => {
                write!(f, "协议字节超限：实际/下界 {actual}，上限 {limit}")
            }
            Self::LimitExceeded(what) => write!(f, "协议有界限制超限：{what}"),
            Self::VersionMismatch { expected, actual } => {
                write!(f, "协议版本 {actual} 不受支持，期望 {expected}")
            }
            Self::WrongObserver { expected, actual } => {
                write!(f, "观察者 {actual} 与目标观察者 {expected} 不一致")
            }
            Self::SessionMismatch { expected, actual } => {
                write!(f, "帧会话 {actual} 与当前会话 {expected} 不一致")
            }
            Self::HandshakeRequired => write!(f, "尚未收到握手公共字段目录"),
            Self::StaleSession { incoming, highest } => {
                write!(f, "重放旧握手会话 {incoming}（已见最高会话 {highest}）")
            }
            Self::CatalogVersionMismatch { expected, actual } => {
                write!(f, "目录版本 {actual} 与当前版本 {expected} 不一致")
            }
            Self::UnauthorizedField {
                component,
                field_id,
            } => write!(f, "组件 {component} 字段 {} 未在授权目录中", field_id.get()),
            Self::UnauthorizedEntity(entity) => {
                write!(f, "实体 {} 当前未对观察者授权", entity.0)
            }
            Self::TypeMismatch {
                component,
                field_id,
            } => write!(f, "组件 {component} 字段 {} 原始类型不匹配", field_id.get()),
            Self::InconsistentField {
                component,
                field_id,
            } => write!(f, "组件 {component} 字段 {} 原始值不一致", field_id.get()),
            Self::DescriptorMismatch {
                component,
                field_id,
            } => write!(
                f,
                "组件 {component} 字段 {} 与目录描述不一致",
                field_id.get()
            ),
            Self::DuplicateEntity(entity) => write!(f, "帧内重复实体 {}", entity.0),
            Self::DuplicateComponent(component) => write!(f, "帧内重复组件 {component}"),
            Self::DuplicateField {
                component,
                field_id,
            } => write!(f, "组件 {component} 帧内重复字段 {}", field_id.get()),
            Self::DuplicateCatalogField {
                component,
                field_id,
            } => write!(f, "目录重复字段 {component}.{}", field_id.get()),
            Self::CatalogVersionExhausted => write!(f, "目录版本已耗尽"),
            Self::ChunkedFrameRequired => {
                write!(f, "收到有界分片帧，请使用分片接收 API")
            }
            Self::ChunkMismatch {
                expected_sequence,
                actual_sequence,
            } => write!(
                f,
                "分片帧序号 {} 与当前暂存帧序号 {} 不一致或元数据混入",
                actual_sequence.get(),
                expected_sequence.get()
            ),
            Self::DuplicateChunk { sequence, index } => {
                write!(f, "帧 {} 收到重复分片 {index}", sequence.get())
            }
            Self::ChunkUpdateCountMismatch { declared, actual } => {
                write!(f, "分片帧声明 {} 条更新，实际收到 {} 条", declared, actual)
            }
            Self::Apply(error) => write!(f, "应用解码帧失败：{error}"),
        }
    }
}

impl std::error::Error for WireError {}

/// 接收一帧字节后的结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireReceive {
    /// 握手/目录刷新成功。
    Handshake {
        /// 生效会话。
        session: SessionId,
        /// 生效目录版本。
        catalog_version: CatalogVersion,
    },
    /// 数据帧解码并应用成功。
    Frame {
        /// 会话。
        session: SessionId,
        /// 帧序号。
        sequence: FrameSequence,
        /// 帧语义。
        kind: FrameKind,
        /// 应用更新数量。
        updates: usize,
    },
}

/// 有界分片接收 API 的结果：只有重组完整并原子应用后才返回一次 `Frame`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireChunkReceive {
    /// 握手/目录刷新成功。
    Handshake {
        /// 生效会话。
        session: SessionId,
        /// 生效目录版本。
        catalog_version: CatalogVersion,
    },
    /// 分片已暂存，整帧尚未完整；此时未提交本地状态，调用方不得确认。
    ChunkPending {
        /// 会话。
        session: SessionId,
        /// 帧序号。
        sequence: FrameSequence,
        /// 刚暂存的分片下标。
        chunk_index: u32,
        /// 已收到的不同分片数量。
        received_chunks: usize,
        /// 该帧声明的分片总数。
        total_chunks: usize,
    },
    /// 旧单包或全部分片重组完成，已原子应用并确认一次。
    Frame {
        /// 会话。
        session: SessionId,
        /// 帧序号。
        sequence: FrameSequence,
        /// 帧语义。
        kind: FrameKind,
        /// 应用更新数量。
        updates: usize,
    },
}

#[derive(Serialize, Deserialize)]
struct WirePacket {
    magic: u32,
    version: u16,
    observer: u64,
    body: WireBody,
}

#[derive(Serialize, Deserialize)]
enum WireBody {
    Handshake(WireHandshake),
    Frame(WireFrame),
    FrameChunk(WireFrameChunk),
}

#[derive(Serialize, Deserialize)]
struct WireHandshake {
    session: u64,
    catalog_version: u64,
    fields: Vec<WireFieldDescriptor>,
}

#[derive(Serialize, Deserialize)]
struct WireFieldDescriptor {
    component: String,
    field_id: u32,
    value_type: WireValueType,
    replication: Option<String>,
    presentation: Option<WirePresentationDescriptor>,
}

#[derive(Serialize, Deserialize)]
struct WirePresentationDescriptor {
    alias: String,
    scale_bits: u64,
    sample: WireSample,
}

#[derive(Serialize, Deserialize, Clone, Copy)]
enum WireSample {
    Linear,
    Step,
}

impl WireSample {
    fn from_sample(sample: SampleMethod) -> Self {
        match sample {
            SampleMethod::Linear => Self::Linear,
            SampleMethod::Step => Self::Step,
        }
    }

    fn to_sample(self) -> SampleMethod {
        match self {
            Self::Linear => SampleMethod::Linear,
            Self::Step => SampleMethod::Step,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct WireFrame {
    session: u64,
    sequence: u64,
    kind: WireFrameKind,
    catalog_version: u64,
    updates: Vec<WireEntityUpdate>,
}

/// 有界分片帧：每片独立携带会话/目录/序号/语义与分片元数据，重启整帧。
#[derive(Serialize, Deserialize)]
struct WireFrameChunk {
    session: u64,
    sequence: u64,
    kind: WireFrameKind,
    catalog_version: u64,
    chunk_index: u32,
    chunk_count: u32,
    total_updates: u32,
    updates: Vec<WireEntityUpdate>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
enum WireFrameKind {
    Incremental,
    FullResync,
}

impl WireFrameKind {
    fn from_kind(kind: FrameKind) -> Self {
        match kind {
            FrameKind::Incremental => Self::Incremental,
            FrameKind::FullResync => Self::FullResync,
        }
    }

    fn to_kind(self) -> FrameKind {
        match self {
            Self::Incremental => FrameKind::Incremental,
            Self::FullResync => FrameKind::FullResync,
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
enum WireEntityUpdate {
    Full(WireFullEntity),
    Removed(WireRemovedEntity),
}

#[derive(Serialize, Deserialize, Clone)]
struct WireFullEntity {
    entity: u64,
    generation: u64,
    components: Vec<WireComponent>,
}

#[derive(Serialize, Deserialize, Clone)]
struct WireRemovedEntity {
    entity: u64,
    generation: u64,
}

#[derive(Serialize, Deserialize, Clone)]
struct WireComponent {
    component: String,
    fields: Vec<WireField>,
}

#[derive(Serialize, Deserialize, Clone)]
struct WireField {
    field_id: u32,
    value: WireRawValue,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
enum WireRawValue {
    I32(i32),
    Bool(bool),
    StableEntityId(u64),
}

impl WireRawValue {
    fn from_projected(value: ProjectedValue) -> Result<Self, WireError> {
        match value {
            ProjectedValue::I32(value) => Ok(Self::I32(value)),
            ProjectedValue::Bool(value) => Ok(Self::Bool(value)),
            ProjectedValue::StableEntityId(id) => {
                if id.0 == 0 {
                    return Err(WireError::Malformed("稳定实体引用不能为 0".into()));
                }
                Ok(Self::StableEntityId(id.0))
            }
        }
    }

    fn wire_type(self) -> WireValueType {
        match self {
            Self::I32(_) => WireValueType::I32,
            Self::Bool(_) => WireValueType::Bool,
            Self::StableEntityId(_) => WireValueType::StableEntityId,
        }
    }

    fn to_projected(self) -> Result<ProjectedValue, WireError> {
        match self {
            Self::I32(value) => Ok(ProjectedValue::I32(value)),
            Self::Bool(value) => Ok(ProjectedValue::Bool(value)),
            Self::StableEntityId(value) => {
                if value == 0 {
                    return Err(WireError::Malformed("稳定实体引用不能为 0".into()));
                }
                Ok(ProjectedValue::StableEntityId(StableEntityId(value)))
            }
        }
    }
}

struct PreparedCatalog {
    catalog: PublicFieldCatalog,
    changed: bool,
}

fn effective_limit(max_bytes: usize) -> usize {
    max_bytes.min(MAX_WIRE_BYTES)
}

fn encode_packet(packet: &WirePacket, max_bytes: usize) -> Result<Vec<u8>, WireError> {
    let limit = effective_limit(max_bytes);
    let actual = postcard::experimental::serialized_size(packet)
        .map_err(|_| WireError::Malformed("postcard 尺寸计算失败".into()))?;
    if actual > limit {
        return Err(WireError::OverBudget { actual, limit });
    }
    // actual <= limit <= MAX_WIRE_BYTES，分配严格有界。
    let mut buffer = vec![0u8; actual];
    let used = postcard::to_slice(packet, &mut buffer)
        .map_err(|_| WireError::Malformed("postcard 编码失败".into()))?;
    if used.len() != actual {
        return Err(WireError::Malformed("postcard 编码尺寸不一致".into()));
    }
    Ok(buffer)
}

fn decode_packet(bytes: &[u8], max_bytes: usize) -> Result<WirePacket, WireError> {
    let limit = effective_limit(max_bytes);
    if bytes.len() > limit {
        return Err(WireError::OverBudget {
            actual: bytes.len(),
            limit,
        });
    }
    // 先做字节预算门，再交给 postcard；输入长度有界，反序列化分配受输入上界约束。
    let (packet, remaining) = postcard::take_from_bytes::<WirePacket>(bytes)
        .map_err(|_| WireError::Malformed("postcard 解码失败".into()))?;
    if !remaining.is_empty() {
        return Err(WireError::TrailingBytes(remaining.len()));
    }
    if packet.magic != WIRE_MAGIC {
        return Err(WireError::Malformed("协议魔数不正确".into()));
    }
    if packet.version != WIRE_PROTOCOL_VERSION {
        return Err(WireError::VersionMismatch {
            expected: WIRE_PROTOCOL_VERSION,
            actual: packet.version,
        });
    }
    Ok(packet)
}

fn validate_wire_string(value: &str, what: &'static str) -> Result<(), WireError> {
    if value.is_empty() || value.len() > MAX_WIRE_STRING_BYTES {
        return Err(WireError::Malformed(format!(
            "{what} 为空或超过 {MAX_WIRE_STRING_BYTES} 字节"
        )));
    }
    Ok(())
}

fn validate_public_fields(fields: &[PublicFieldDescriptor]) -> Result<(), WireError> {
    if fields.len() > MAX_WIRE_CATALOG_FIELDS {
        return Err(WireError::LimitExceeded("catalog fields"));
    }
    for (index, field) in fields.iter().enumerate() {
        validate_wire_string(&field.component, "component")?;
        if field.field_id.get() == 0 {
            return Err(WireError::Malformed("field_id 不能为 0".into()));
        }
        if let Some(replication) = &field.replication {
            validate_wire_string(replication, "replication")?;
        }
        if let Some(presentation) = &field.presentation {
            validate_wire_string(&presentation.alias, "presentation alias")?;
            if field.value_type != WireValueType::I32 {
                return Err(WireError::Malformed(
                    "展示派生字段必须使用 i32 原始源".into(),
                ));
            }
            let factor = f64::from_bits(presentation.scale_bits);
            if !factor.is_finite() {
                return Err(WireError::Malformed("展示缩放因子必须有限".into()));
            }
        }
        if field.replication.is_none() && field.presentation.is_none() {
            return Err(WireError::Malformed(
                "目录字段必须至少参与复制或展示".into(),
            ));
        }
        if fields[..index]
            .iter()
            .any(|prior| prior.component == field.component && prior.field_id == field.field_id)
        {
            return Err(WireError::DuplicateCatalogField {
                component: field.component.clone(),
                field_id: field.field_id,
            });
        }
    }
    Ok(())
}

fn public_catalog_from_wire(
    session_version: u64,
    version: u64,
    fields: Vec<WireFieldDescriptor>,
) -> Result<PublicFieldCatalog, WireError> {
    if session_version == 0 {
        return Err(WireError::Malformed("session 不能为 0".into()));
    }
    if version == 0 {
        return Err(WireError::Malformed("catalog_version 不能为 0".into()));
    }
    if fields.len() > MAX_WIRE_CATALOG_FIELDS {
        return Err(WireError::LimitExceeded("catalog fields"));
    }
    let mut converted = Vec::with_capacity(fields.len());
    for field in fields {
        let presentation = field
            .presentation
            .map(|presentation| PublicPresentationDescriptor {
                alias: presentation.alias,
                scale_bits: presentation.scale_bits,
                sample: presentation.sample.to_sample(),
            });
        converted.push(PublicFieldDescriptor {
            component: field.component,
            field_id: FieldId::new(field.field_id),
            value_type: field.value_type,
            replication: field.replication,
            presentation,
        });
    }
    validate_public_fields(&converted)?;
    Ok(PublicFieldCatalog {
        version: CatalogVersion(version),
        fields: converted,
    })
}

fn wire_handshake_from_catalog(session: SessionId, catalog: &PublicFieldCatalog) -> WireHandshake {
    let fields = catalog
        .fields
        .iter()
        .map(|field| WireFieldDescriptor {
            component: field.component.clone(),
            field_id: field.field_id.get(),
            value_type: field.value_type,
            replication: field.replication.clone(),
            presentation: field.presentation.as_ref().map(|presentation| {
                WirePresentationDescriptor {
                    alias: presentation.alias.clone(),
                    scale_bits: presentation.scale_bits,
                    sample: WireSample::from_sample(presentation.sample),
                }
            }),
        })
        .collect();
    WireHandshake {
        session: session.get(),
        catalog_version: catalog.version.get(),
        fields,
    }
}

fn find_descriptor<'a>(
    catalog: &'a PublicFieldCatalog,
    component: &str,
    field_id: FieldId,
) -> Option<&'a PublicFieldDescriptor> {
    catalog
        .fields
        .iter()
        .find(|field| field.component == component && field.field_id == field_id)
}

fn find_component_plan<'a>(
    catalog: &'a ProjectionCatalog,
    component: &str,
) -> Option<&'a ComponentPlan> {
    catalog
        .components
        .iter()
        .find(|plan| plan.view.component == component)
}

fn planned_field(plan: &ComponentPlan, field_id: FieldId) -> Option<&PlannedField> {
    plan.planned_fields
        .iter()
        .find(|field| field.field_id == field_id)
}

fn authorize_planned_field<'a>(
    plan: &'a ComponentPlan,
    descriptor_catalog: &PublicFieldCatalog,
    field_id: FieldId,
    subscribed: bool,
    owner: bool,
) -> Result<&'a PlannedField, WireError> {
    let Some(planned) = planned_field(plan, field_id) else {
        return Err(WireError::UnauthorizedField {
            component: plan.view.component.clone(),
            field_id,
        });
    };
    if !field_visible(planned.audience, subscribed, owner) {
        return Err(WireError::UnauthorizedField {
            component: plan.view.component.clone(),
            field_id,
        });
    }
    if find_descriptor(descriptor_catalog, &plan.view.component, field_id).is_none() {
        return Err(WireError::UnauthorizedField {
            component: plan.view.component.clone(),
            field_id,
        });
    }
    Ok(planned)
}

#[allow(
    clippy::too_many_arguments,
    reason = "编码时独立借用目录、授权和帧元数据"
)]
fn build_wire_frame(
    catalog: &ProjectionCatalog,
    owners: &BTreeMap<u64, BTreeSet<ObserverId>>,
    state: &ObserverState,
    observer: ObserverId,
    frame: &ObserverFrame,
    descriptor_catalog: &PublicFieldCatalog,
    max_updates: usize,
    max_total_fields: usize,
) -> Result<WireFrame, WireError> {
    if frame.updates.len() > max_updates {
        return Err(WireError::LimitExceeded("updates"));
    }
    let mut updates = Vec::with_capacity(frame.updates.len());
    let mut total_fields: usize = 0;
    for update in &frame.updates {
        match update {
            ProjectedEntityUpdate::Full(entity) => {
                if !state.subscriptions.contains(&entity.id.0) {
                    return Err(WireError::UnauthorizedEntity(entity.id));
                }
                if entity.components.len() > MAX_WIRE_COMPONENTS {
                    return Err(WireError::LimitExceeded("components"));
                }
                let owner = owners
                    .get(&entity.id.0)
                    .is_some_and(|set| set.len() == 1 && set.contains(&observer));
                let mut components = Vec::with_capacity(entity.components.len());
                for component in &entity.components {
                    validate_wire_string(&component.component, "component")?;
                    let Some(plan) = find_component_plan(catalog, &component.component) else {
                        return Err(WireError::UnauthorizedField {
                            component: component.component.clone(),
                            field_id: FieldId::new(0),
                        });
                    };
                    if component.replication.len() > MAX_WIRE_FIELDS_PER_COMPONENT
                        || component.presentation.len() > MAX_WIRE_FIELDS_PER_COMPONENT
                    {
                        return Err(WireError::LimitExceeded("fields"));
                    }
                    let mut raw_fields: BTreeMap<FieldId, ProjectedValue> = BTreeMap::new();
                    for field in &component.replication {
                        let planned = authorize_planned_field(
                            plan,
                            descriptor_catalog,
                            field.field_id,
                            true,
                            owner,
                        )?;
                        let Some(descriptor) = find_descriptor(
                            descriptor_catalog,
                            &component.component,
                            field.field_id,
                        ) else {
                            return Err(WireError::UnauthorizedField {
                                component: component.component.clone(),
                                field_id: field.field_id,
                            });
                        };
                        if descriptor.value_type
                            != WireValueType::from_definition(planned.value_type)
                            || descriptor.value_type
                                != match field.value {
                                    ProjectedValue::I32(_) => WireValueType::I32,
                                    ProjectedValue::Bool(_) => WireValueType::Bool,
                                    ProjectedValue::StableEntityId(_) => {
                                        WireValueType::StableEntityId
                                    }
                                }
                        {
                            return Err(WireError::TypeMismatch {
                                component: component.component.clone(),
                                field_id: field.field_id,
                            });
                        }
                        if descriptor.replication.as_deref() != Some(field.name.as_str()) {
                            return Err(WireError::DescriptorMismatch {
                                component: component.component.clone(),
                                field_id: field.field_id,
                            });
                        }
                        if let Some(previous) = raw_fields.insert(field.field_id, field.value) {
                            if previous != field.value {
                                return Err(WireError::InconsistentField {
                                    component: component.component.clone(),
                                    field_id: field.field_id,
                                });
                            }
                        }
                    }
                    for field in &component.presentation {
                        let planned = authorize_planned_field(
                            plan,
                            descriptor_catalog,
                            field.source_field_id,
                            true,
                            owner,
                        )?;
                        let Some(descriptor) = find_descriptor(
                            descriptor_catalog,
                            &component.component,
                            field.source_field_id,
                        ) else {
                            return Err(WireError::UnauthorizedField {
                                component: component.component.clone(),
                                field_id: field.source_field_id,
                            });
                        };
                        if descriptor.value_type
                            != WireValueType::from_definition(planned.value_type)
                            || descriptor.value_type
                                != match field.raw_value {
                                    ProjectedValue::I32(_) => WireValueType::I32,
                                    ProjectedValue::Bool(_) => WireValueType::Bool,
                                    ProjectedValue::StableEntityId(_) => {
                                        WireValueType::StableEntityId
                                    }
                                }
                        {
                            return Err(WireError::TypeMismatch {
                                component: component.component.clone(),
                                field_id: field.source_field_id,
                            });
                        }
                        let Some(presentation) = &descriptor.presentation else {
                            return Err(WireError::DescriptorMismatch {
                                component: component.component.clone(),
                                field_id: field.source_field_id,
                            });
                        };
                        if presentation.alias != field.alias || presentation.sample != field.sample
                        {
                            return Err(WireError::DescriptorMismatch {
                                component: component.component.clone(),
                                field_id: field.source_field_id,
                            });
                        }
                        if let Some(previous) =
                            raw_fields.insert(field.source_field_id, field.raw_value)
                        {
                            if previous != field.raw_value {
                                return Err(WireError::InconsistentField {
                                    component: component.component.clone(),
                                    field_id: field.source_field_id,
                                });
                            }
                        }
                    }
                    if raw_fields.len() > MAX_WIRE_FIELDS_PER_COMPONENT {
                        return Err(WireError::LimitExceeded("fields"));
                    }
                    if raw_fields.is_empty() {
                        continue;
                    }
                    let fields = raw_fields
                        .into_iter()
                        .map(|(field_id, value)| {
                            Ok(WireField {
                                field_id: field_id.get(),
                                value: WireRawValue::from_projected(value)?,
                            })
                        })
                        .collect::<Result<Vec<_>, WireError>>()?;
                    total_fields = total_fields
                        .checked_add(fields.len())
                        .ok_or(WireError::LimitExceeded("fields"))?;
                    if total_fields > max_total_fields {
                        return Err(WireError::LimitExceeded("fields"));
                    }
                    components.push(WireComponent {
                        component: component.component.clone(),
                        fields,
                    });
                }
                updates.push(WireEntityUpdate::Full(WireFullEntity {
                    entity: entity.id.0,
                    generation: entity.generation.get(),
                    components,
                }));
            }
            ProjectedEntityUpdate::Removed(removal) => {
                if removal.id.0 == 0 || removal.generation.get() == 0 {
                    return Err(WireError::Malformed(
                        "移除消息的实体 ID/代次不能为 0".into(),
                    ));
                }
                updates.push(WireEntityUpdate::Removed(WireRemovedEntity {
                    entity: removal.id.0,
                    generation: removal.generation.get(),
                }));
            }
        }
    }
    Ok(WireFrame {
        session: frame.session.get(),
        sequence: frame.sequence.get(),
        kind: WireFrameKind::from_kind(frame.kind),
        catalog_version: descriptor_catalog.version.get(),
        updates,
    })
}

#[derive(Clone, Copy)]
struct WireChunkMeta {
    session: u64,
    sequence: u64,
    kind: WireFrameKind,
    catalog_version: u64,
    chunk_index: u32,
    chunk_count: u32,
    total_updates: u32,
}

fn wire_chunk_packet(
    observer: ObserverId,
    meta: WireChunkMeta,
    updates: Vec<WireEntityUpdate>,
) -> WirePacket {
    WirePacket {
        magic: WIRE_MAGIC,
        version: WIRE_PROTOCOL_VERSION,
        observer: observer.get(),
        body: WireBody::FrameChunk(WireFrameChunk {
            session: meta.session,
            sequence: meta.sequence,
            kind: meta.kind,
            catalog_version: meta.catalog_version,
            chunk_index: meta.chunk_index,
            chunk_count: meta.chunk_count,
            total_updates: meta.total_updates,
            updates,
        }),
    }
}

/// 借用式分片尺寸探针：字段顺序与 `WirePacket`/`WireBody`/`WireFrameChunk` 完全一致，
/// 仅将 `updates` 改为切片借用，避免二分试算时反复克隆嵌套 Vec。
#[derive(Serialize)]
struct WireChunkSizeProbe<'a> {
    magic: u32,
    version: u16,
    observer: u64,
    body: WireChunkSizeBody<'a>,
}

#[derive(Serialize)]
#[allow(dead_code)]
enum WireChunkSizeBody<'a> {
    Handshake,
    Frame,
    FrameChunk(WireChunkSizeProbeBody<'a>),
}

#[derive(Serialize)]
struct WireChunkSizeProbeBody<'a> {
    session: u64,
    sequence: u64,
    kind: WireFrameKind,
    catalog_version: u64,
    chunk_index: u32,
    chunk_count: u32,
    total_updates: u32,
    updates: &'a [WireEntityUpdate],
}

fn encoded_chunk_packet_size(
    observer: ObserverId,
    meta: WireChunkMeta,
    updates: &[WireEntityUpdate],
) -> Result<usize, WireError> {
    let packet = WireChunkSizeProbe {
        magic: WIRE_MAGIC,
        version: WIRE_PROTOCOL_VERSION,
        observer: observer.get(),
        body: WireChunkSizeBody::FrameChunk(WireChunkSizeProbeBody {
            session: meta.session,
            sequence: meta.sequence,
            kind: meta.kind,
            catalog_version: meta.catalog_version,
            chunk_index: meta.chunk_index,
            chunk_count: meta.chunk_count,
            total_updates: meta.total_updates,
            updates,
        }),
    };
    postcard::experimental::serialized_size(&packet)
        .map_err(|_| WireError::Malformed("postcard 尺寸计算失败".into()))
}

fn encode_chunked_wire_frame(
    observer: ObserverId,
    frame: WireFrame,
    max_bytes: usize,
) -> Result<Vec<Vec<u8>>, WireError> {
    let limit = effective_limit(max_bytes);
    let WireFrame {
        session,
        sequence,
        kind,
        catalog_version,
        updates,
    } = frame;
    let total_updates = updates.len();
    if total_updates == 0 || total_updates > MAX_WIRE_CHUNKED_UPDATES {
        return Err(if total_updates > MAX_WIRE_CHUNKED_UPDATES {
            WireError::LimitExceeded("updates")
        } else {
            WireError::Malformed("空帧不能分片".into())
        });
    }
    validate_wire_updates_structure(&updates, MAX_WIRE_CHUNKED_UPDATES)?;
    let total_updates_u32 =
        u32::try_from(total_updates).map_err(|_| WireError::LimitExceeded("updates"))?;
    let placeholder_count =
        u32::try_from(MAX_WIRE_CHUNKS).map_err(|_| WireError::LimitExceeded("chunks"))?;
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut start = 0usize;
    while start < total_updates {
        if ranges.len() >= MAX_WIRE_CHUNKS {
            return Err(WireError::LimitExceeded("chunks"));
        }
        let chunk_index =
            u32::try_from(ranges.len()).map_err(|_| WireError::LimitExceeded("chunks"))?;
        let max_take = (total_updates - start).min(MAX_WIRE_UPDATES);
        let meta = WireChunkMeta {
            session,
            sequence,
            kind,
            catalog_version,
            chunk_index,
            chunk_count: placeholder_count,
            total_updates: total_updates_u32,
        };
        let size_for = |take: usize| -> Result<usize, WireError> {
            encoded_chunk_packet_size(observer, meta, &updates[start..start + take])
        };
        let first_size = size_for(1)?;
        if first_size > limit {
            return Err(WireError::OverBudget {
                actual: first_size,
                limit,
            });
        }
        let mut lo = 1usize;
        let mut hi = max_take;
        while lo < hi {
            let mid = lo + (hi - lo).div_ceil(2);
            if size_for(mid)? <= limit {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        ranges.push((start, start + lo));
        start += lo;
    }
    let chunk_count = ranges.len();
    if chunk_count == 0 || chunk_count > MAX_WIRE_CHUNKS {
        return Err(WireError::LimitExceeded("chunks"));
    }
    let chunk_count_u32 =
        u32::try_from(chunk_count).map_err(|_| WireError::LimitExceeded("chunks"))?;
    let max_total_bytes = MAX_WIRE_CHUNKED_BYTES.min(limit.saturating_mul(MAX_WIRE_CHUNKS));
    let mut remaining_updates = updates.into_iter();
    let mut packets = Vec::with_capacity(chunk_count);
    let mut total_bytes = 0usize;
    for (index, (range_start, range_end)) in ranges.into_iter().enumerate() {
        let chunk_updates: Vec<WireEntityUpdate> = remaining_updates
            .by_ref()
            .take(range_end - range_start)
            .collect();
        let meta = WireChunkMeta {
            session,
            sequence,
            kind,
            catalog_version,
            chunk_index: u32::try_from(index).map_err(|_| WireError::LimitExceeded("chunks"))?,
            chunk_count: chunk_count_u32,
            total_updates: total_updates_u32,
        };
        let packet = wire_chunk_packet(observer, meta, chunk_updates);
        let bytes = encode_packet(&packet, max_bytes)?;
        total_bytes = total_bytes
            .checked_add(bytes.len())
            .ok_or(WireError::LimitExceeded("chunked bytes"))?;
        if total_bytes > max_total_bytes {
            return Err(WireError::LimitExceeded("chunked bytes"));
        }
        packets.push(bytes);
    }
    Ok(packets)
}

impl Projection {
    fn prepare_wire_catalog(&self, observer: ObserverId) -> Result<PreparedCatalog, WireError> {
        let state = self
            .observers
            .get(&observer)
            .ok_or(ProjectionError::NotConnected(observer))?;
        if state.session.is_none() {
            return Err(ProjectionError::NotConnected(observer).into());
        }
        let subscribed = !state.subscriptions.is_empty();
        let owner_any = subscribed
            && state.subscriptions.iter().any(|key| {
                self.owners
                    .get(key)
                    .is_some_and(|owners| owners.len() == 1 && owners.contains(&observer))
            });
        let mut fields = Vec::new();
        for plan in &self.catalog.components {
            for planned in &plan.planned_fields {
                if !field_visible(planned.audience, subscribed, owner_any) {
                    continue;
                }
                if fields.len() >= MAX_WIRE_CATALOG_FIELDS {
                    return Err(WireError::LimitExceeded("catalog fields"));
                }
                let presentation = planned.presentation.as_ref().map(|presentation| {
                    PublicPresentationDescriptor {
                        alias: presentation.alias.clone(),
                        scale_bits: presentation.scale_factor.to_bits(),
                        sample: presentation.sample,
                    }
                });
                fields.push(PublicFieldDescriptor {
                    component: plan.view.component.clone(),
                    field_id: planned.field_id,
                    value_type: WireValueType::from_definition(planned.value_type),
                    replication: planned.replication_name.clone(),
                    presentation,
                });
            }
        }
        validate_public_fields(&fields)?;
        let existing_same = state.wire_catalog_fields.as_deref() == Some(fields.as_slice());
        let (version, changed) = if existing_same && state.wire_catalog_version > 0 {
            (CatalogVersion(state.wire_catalog_version), false)
        } else {
            let next = state
                .wire_catalog_version
                .checked_add(1)
                .ok_or(WireError::CatalogVersionExhausted)?;
            (CatalogVersion(next), true)
        };
        Ok(PreparedCatalog {
            catalog: PublicFieldCatalog { version, fields },
            changed,
        })
    }

    fn commit_wire_catalog(&mut self, observer: ObserverId, prepared: PreparedCatalog) {
        if !prepared.changed {
            return;
        }
        if let Some(state) = self.observers.get_mut(&observer) {
            state.wire_catalog_version = prepared.catalog.version.get();
            state.wire_catalog_fields = Some(prepared.catalog.fields);
        }
    }

    /// 刷新并返回观察者当前授权公共字段目录（权限变化时版本递增）。
    pub fn refresh_public_catalog(
        &mut self,
        observer: ObserverId,
    ) -> Result<PublicFieldCatalog, WireError> {
        let prepared = self.prepare_wire_catalog(observer)?;
        let catalog = prepared.catalog.clone();
        self.commit_wire_catalog(observer, prepared);
        Ok(catalog)
    }

    /// 生成带版本、会话与公共字段目录的握手字节。
    pub fn encode_handshake(
        &mut self,
        observer: ObserverId,
        max_bytes: usize,
    ) -> Result<Vec<u8>, WireError> {
        let prepared = self.prepare_wire_catalog(observer)?;
        let session = self
            .observers
            .get(&observer)
            .and_then(|state| state.session)
            .ok_or(ProjectionError::NotConnected(observer))?;
        let packet = WirePacket {
            magic: WIRE_MAGIC,
            version: WIRE_PROTOCOL_VERSION,
            observer: observer.get(),
            body: WireBody::Handshake(wire_handshake_from_catalog(session, &prepared.catalog)),
        };
        let bytes = encode_packet(&packet, max_bytes)?;
        self.commit_wire_catalog(observer, prepared);
        Ok(bytes)
    }

    /// 发送前先按当前授权核对字段，再编码一帧字节。
    ///
    /// 超限或校验失败不修改观察者确认/基线/目录状态，调用方可用新的重同步帧恢复。
    pub fn encode_frame_bytes(
        &mut self,
        observer: ObserverId,
        frame: &ObserverFrame,
        max_bytes: usize,
    ) -> Result<Vec<u8>, WireError> {
        if frame.observer != observer {
            return Err(WireError::WrongObserver {
                expected: observer,
                actual: frame.observer,
            });
        }
        let prepared = self.prepare_wire_catalog(observer)?;
        let active_session = self
            .observers
            .get(&observer)
            .and_then(|state| state.session)
            .ok_or(ProjectionError::NotConnected(observer))?;
        if frame.session != active_session {
            return Err(WireError::SessionMismatch {
                expected: active_session,
                actual: frame.session,
            });
        }
        let packet = {
            let state = self
                .observers
                .get(&observer)
                .ok_or(ProjectionError::NotConnected(observer))?;
            let wire_frame = build_wire_frame(
                &self.catalog,
                &self.owners,
                state,
                observer,
                frame,
                &prepared.catalog,
                MAX_WIRE_UPDATES,
                MAX_WIRE_CHUNKED_FIELDS,
            )?;
            WirePacket {
                magic: WIRE_MAGIC,
                version: WIRE_PROTOCOL_VERSION,
                observer: observer.get(),
                body: WireBody::Frame(wire_frame),
            }
        };
        let bytes = encode_packet(&packet, max_bytes)?;
        self.commit_wire_catalog(observer, prepared);
        Ok(bytes)
    }

    /// 可选有界分片编码：合法全量/增量帧若单包可容纳则仍返回一个旧格式单包；
    /// 超过 128 条更新或单包字节预算时按更新边界切分为有界分片。
    ///
    /// 每片刻独立解码并有单包字节上限；分片元数据绑定观察者、会话、目录版本、
    /// 帧序号、帧语义、分片总数与更新总数；总更新数、分片数、字段数及总字节数
    /// 均受硬上限约束。任意校验/编码失败都不会提交目录版本，也不会吞掉投影器
    /// 中已生成的撤权/待确认信息。
    pub fn encode_frame_chunks(
        &mut self,
        observer: ObserverId,
        frame: &ObserverFrame,
        max_bytes: usize,
    ) -> Result<Vec<Vec<u8>>, WireError> {
        if frame.observer != observer {
            return Err(WireError::WrongObserver {
                expected: observer,
                actual: frame.observer,
            });
        }
        let prepared = self.prepare_wire_catalog(observer)?;
        let active_session = self
            .observers
            .get(&observer)
            .and_then(|state| state.session)
            .ok_or(ProjectionError::NotConnected(observer))?;
        if frame.session != active_session {
            return Err(WireError::SessionMismatch {
                expected: active_session,
                actual: frame.session,
            });
        }
        let wire_frame = {
            let state = self
                .observers
                .get(&observer)
                .ok_or(ProjectionError::NotConnected(observer))?;
            build_wire_frame(
                &self.catalog,
                &self.owners,
                state,
                observer,
                frame,
                &prepared.catalog,
                MAX_WIRE_CHUNKED_UPDATES,
                MAX_WIRE_CHUNKED_FIELDS,
            )?
        };
        if wire_frame.updates.len() <= MAX_WIRE_UPDATES {
            let packet = WirePacket {
                magic: WIRE_MAGIC,
                version: WIRE_PROTOCOL_VERSION,
                observer: observer.get(),
                body: WireBody::Frame(wire_frame),
            };
            match encode_packet(&packet, max_bytes) {
                Ok(bytes) => {
                    self.commit_wire_catalog(observer, prepared);
                    return Ok(vec![bytes]);
                }
                Err(WireError::OverBudget { actual, limit }) => {
                    let WireBody::Frame(wire_frame) = packet.body else {
                        unreachable!("刚构造的数据帧包");
                    };
                    if wire_frame.updates.is_empty() {
                        return Err(WireError::OverBudget { actual, limit });
                    }
                    let packets = encode_chunked_wire_frame(observer, wire_frame, max_bytes)?;
                    self.commit_wire_catalog(observer, prepared);
                    return Ok(packets);
                }
                Err(error) => return Err(error),
            }
        }
        let packets = encode_chunked_wire_frame(observer, wire_frame, max_bytes)?;
        self.commit_wire_catalog(observer, prepared);
        Ok(packets)
    }
}

fn validate_wire_frame_header(
    session: u64,
    sequence: u64,
    catalog_version: u64,
) -> Result<(), WireError> {
    if session == 0 {
        return Err(WireError::Malformed("session 不能为 0".into()));
    }
    if sequence == 0 {
        return Err(WireError::Malformed("sequence 不能为 0".into()));
    }
    if catalog_version == 0 {
        return Err(WireError::Malformed("catalog_version 不能为 0".into()));
    }
    Ok(())
}

fn validate_wire_updates_structure(
    updates: &[WireEntityUpdate],
    max_updates: usize,
) -> Result<usize, WireError> {
    if updates.len() > max_updates {
        return Err(WireError::LimitExceeded("updates"));
    }
    let mut entities = BTreeSet::new();
    let mut total_fields: usize = 0;
    for update in updates {
        match update {
            WireEntityUpdate::Full(entity) => {
                if entity.entity == 0 || entity.generation == 0 {
                    return Err(WireError::Malformed("实体 ID/代次不能为 0".into()));
                }
                if !entities.insert(entity.entity) {
                    return Err(WireError::DuplicateEntity(StableEntityId(entity.entity)));
                }
                if entity.components.len() > MAX_WIRE_COMPONENTS {
                    return Err(WireError::LimitExceeded("components"));
                }
                let mut components = BTreeSet::new();
                for component in &entity.components {
                    validate_wire_string(&component.component, "component")?;
                    if !components.insert(component.component.as_str()) {
                        return Err(WireError::DuplicateComponent(component.component.clone()));
                    }
                    if component.fields.is_empty() {
                        return Err(WireError::Malformed("数据帧组件不能没有字段".into()));
                    }
                    if component.fields.len() > MAX_WIRE_FIELDS_PER_COMPONENT {
                        return Err(WireError::LimitExceeded("fields"));
                    }
                    total_fields = total_fields
                        .checked_add(component.fields.len())
                        .ok_or(WireError::LimitExceeded("fields"))?;
                    if total_fields > MAX_WIRE_CHUNKED_FIELDS {
                        return Err(WireError::LimitExceeded("fields"));
                    }
                    let mut fields = BTreeSet::new();
                    for field in &component.fields {
                        if field.field_id == 0 {
                            return Err(WireError::Malformed("field_id 不能为 0".into()));
                        }
                        if !fields.insert(field.field_id) {
                            return Err(WireError::DuplicateField {
                                component: component.component.clone(),
                                field_id: FieldId::new(field.field_id),
                            });
                        }
                        if let WireRawValue::StableEntityId(0) = field.value {
                            return Err(WireError::Malformed("稳定实体引用不能为 0".into()));
                        }
                    }
                }
            }
            WireEntityUpdate::Removed(removal) => {
                if removal.entity == 0 || removal.generation == 0 {
                    return Err(WireError::Malformed(
                        "移除消息的实体 ID/代次不能为 0".into(),
                    ));
                }
                if !entities.insert(removal.entity) {
                    return Err(WireError::DuplicateEntity(StableEntityId(removal.entity)));
                }
            }
        }
    }
    Ok(total_fields)
}

fn validate_wire_frame_structure(frame: &WireFrame) -> Result<(), WireError> {
    validate_wire_frame_header(frame.session, frame.sequence, frame.catalog_version)?;
    let _ = validate_wire_updates_structure(&frame.updates, MAX_WIRE_UPDATES)?;
    Ok(())
}

fn validate_wire_chunk_structure(chunk: &WireFrameChunk) -> Result<usize, WireError> {
    validate_wire_frame_header(chunk.session, chunk.sequence, chunk.catalog_version)?;
    let chunk_count =
        usize::try_from(chunk.chunk_count).map_err(|_| WireError::LimitExceeded("chunks"))?;
    if chunk_count == 0 || chunk_count > MAX_WIRE_CHUNKS {
        return Err(WireError::LimitExceeded("chunks"));
    }
    let chunk_index =
        usize::try_from(chunk.chunk_index).map_err(|_| WireError::LimitExceeded("chunks"))?;
    if chunk_index >= chunk_count {
        return Err(WireError::Malformed("分片下标越界".into()));
    }
    let total_updates =
        usize::try_from(chunk.total_updates).map_err(|_| WireError::LimitExceeded("updates"))?;
    if total_updates == 0 || total_updates > MAX_WIRE_CHUNKED_UPDATES {
        return Err(WireError::LimitExceeded("updates"));
    }
    if total_updates < chunk_count {
        return Err(WireError::Malformed("分片总数超过更新总数".into()));
    }
    if chunk.updates.is_empty() {
        return Err(WireError::Malformed("分片不能为空".into()));
    }
    if chunk.updates.len() > MAX_WIRE_UPDATES || chunk.updates.len() > total_updates {
        return Err(WireError::LimitExceeded("updates"));
    }
    let fields = validate_wire_updates_structure(&chunk.updates, MAX_WIRE_UPDATES)?;
    if fields > MAX_WIRE_CHUNKED_FIELDS {
        return Err(WireError::LimitExceeded("fields"));
    }
    Ok(fields)
}

fn wire_update_entity_id(update: &WireEntityUpdate) -> u64 {
    match update {
        WireEntityUpdate::Full(entity) => entity.entity,
        WireEntityUpdate::Removed(removal) => removal.entity,
    }
}

fn decode_wire_updates(
    frame: &WireFrame,
    catalog: &PublicFieldCatalog,
) -> Result<Vec<ProjectedEntityUpdate>, WireError> {
    decode_wire_update_slice(&frame.updates, catalog)
}

fn decode_wire_update_slice(
    wire_updates: &[WireEntityUpdate],
    catalog: &PublicFieldCatalog,
) -> Result<Vec<ProjectedEntityUpdate>, WireError> {
    let mut updates = Vec::with_capacity(wire_updates.len());
    for update in wire_updates {
        match update {
            WireEntityUpdate::Full(entity) => {
                let mut components = Vec::with_capacity(entity.components.len());
                for component in &entity.components {
                    let mut replication = Vec::new();
                    let mut presentation = Vec::new();
                    for field in &component.fields {
                        let field_id = FieldId::new(field.field_id);
                        let Some(descriptor) =
                            find_descriptor(catalog, &component.component, field_id)
                        else {
                            return Err(WireError::UnauthorizedField {
                                component: component.component.clone(),
                                field_id,
                            });
                        };
                        if field.value.wire_type() != descriptor.value_type {
                            return Err(WireError::TypeMismatch {
                                component: component.component.clone(),
                                field_id,
                            });
                        }
                        let projected = field.value.to_projected()?;
                        if let Some(name) = &descriptor.replication {
                            replication.push(ProjectedReplicationField {
                                field_id,
                                name: name.clone(),
                                value: projected,
                            });
                        }
                        if let Some(presentation_desc) = &descriptor.presentation {
                            let raw_field = match projected {
                                ProjectedValue::I32(value) => FieldValue::I32(value),
                                _ => {
                                    return Err(WireError::TypeMismatch {
                                        component: component.component.clone(),
                                        field_id,
                                    });
                                }
                            };
                            let presentation_view = PresentationFieldView {
                                source: String::new(),
                                alias: presentation_desc.alias.clone(),
                                source_type: ValueType::I32,
                                display_type: ViewValueType::F32,
                                audience: Audience::Subscribers,
                                convert: ConvertOp::ScaleF32 {
                                    factor: f64::from_bits(presentation_desc.scale_bits),
                                },
                                sample: presentation_desc.sample,
                            };
                            if let Some(value) = presentation_view.display_value(raw_field) {
                                presentation.push(ProjectedPresentationField {
                                    source_field_id: field_id,
                                    alias: presentation_desc.alias.clone(),
                                    value,
                                    sample: presentation_desc.sample,
                                    raw_value: projected,
                                });
                            }
                        }
                    }
                    if !replication.is_empty() || !presentation.is_empty() {
                        components.push(ProjectedComponent {
                            component: component.component.clone(),
                            replication,
                            presentation,
                        });
                    }
                }
                updates.push(ProjectedEntityUpdate::Full(ProjectedEntity {
                    id: StableEntityId(entity.entity),
                    generation: VisibilityGeneration(entity.generation),
                    components,
                }));
            }
            WireEntityUpdate::Removed(removal) => {
                updates.push(ProjectedEntityUpdate::Removed(ProjectedEntityRemoval {
                    id: StableEntityId(removal.entity),
                    generation: VisibilityGeneration(removal.generation),
                }));
            }
        }
    }
    Ok(updates)
}

fn projected_value_wire_type(value: ProjectedValue) -> WireValueType {
    match value {
        ProjectedValue::I32(_) => WireValueType::I32,
        ProjectedValue::Bool(_) => WireValueType::Bool,
        ProjectedValue::StableEntityId(_) => WireValueType::StableEntityId,
    }
}

/// 同会话目录刷新后立即清除已撤销字段及其依赖的展示派生。
///
/// 不改变实体存在性与代次，因此随后到达的同代次更新仍可正常应用。
fn retain_authorized_fields(state: &mut ProjectedState, catalog: &PublicFieldCatalog) {
    for entity in state.entities.values_mut() {
        entity.components.retain_mut(|component| {
            let name = component.component.as_str();
            component.replication.retain(|field| {
                find_descriptor(catalog, name, field.field_id).is_some_and(|descriptor| {
                    descriptor.replication.as_deref() == Some(field.name.as_str())
                        && descriptor.value_type == projected_value_wire_type(field.value)
                })
            });
            component.presentation.retain(|field| {
                find_descriptor(catalog, name, field.source_field_id).is_some_and(|descriptor| {
                    descriptor.value_type == projected_value_wire_type(field.raw_value)
                        && descriptor
                            .presentation
                            .as_ref()
                            .is_some_and(|presentation| {
                                presentation.alias == field.alias
                                    && presentation.sample == field.sample
                            })
                })
            });
            !component.replication.is_empty() || !component.presentation.is_empty()
        });
    }
}

#[derive(Clone, Debug)]
struct PendingChunkedFrame {
    session: u64,
    sequence: u64,
    kind: WireFrameKind,
    catalog_version: u64,
    chunk_count: usize,
    total_updates: usize,
    chunks: Vec<Option<Vec<ProjectedEntityUpdate>>>,
    seen_entities: BTreeSet<u64>,
    received_updates: usize,
    received_fields: usize,
    received_bytes: usize,
}

impl PendingChunkedFrame {
    fn received_chunks(&self) -> usize {
        self.chunks.iter().filter(|chunk| chunk.is_some()).count()
    }
}

/// 客户端/本地接收连接：持有会话、目录与应用后的投影状态。
///
/// 接收握手会建立/更新会话与目录；断线重连使用新会话时清空旧实体与旧墓碑。
/// 分片帧只在内存中暂存并通过 [`Self::receive_chunked`] 接收；断线、目录变更
/// 和任意接收失败都会立即丢弃全部暂存分片，未完整重组前绝不提交状态。
#[derive(Clone, Debug)]
pub struct WireReceiver {
    observer: ObserverId,
    max_bytes: usize,
    state: ProjectedState,
    catalog: Option<PublicFieldCatalog>,
    highest_session: u64,
    chunks: Option<PendingChunkedFrame>,
}

impl WireReceiver {
    /// 创建尚未握手的接收连接。
    #[must_use]
    pub fn new(observer: ObserverId, max_bytes: usize) -> Self {
        Self {
            observer,
            max_bytes,
            state: ProjectedState::new(observer),
            catalog: None,
            highest_session: 0,
            chunks: None,
        }
    }

    /// 当前本地投影状态。
    #[must_use]
    pub fn state(&self) -> &ProjectedState {
        &self.state
    }

    /// 当前已握手公共字段目录。
    #[must_use]
    pub fn catalog(&self) -> Option<&PublicFieldCatalog> {
        self.catalog.as_ref()
    }

    /// 当前暂存但尚未完整重组的分片数量；没有暂存帧时为 0。
    #[must_use]
    pub fn pending_chunk_count(&self) -> usize {
        self.chunks
            .as_ref()
            .map_or(0, PendingChunkedFrame::received_chunks)
    }

    /// 当前暂存但尚未完整重组的分片帧序号。
    #[must_use]
    pub fn pending_chunk_sequence(&self) -> Option<FrameSequence> {
        self.chunks
            .as_ref()
            .map(|pending| FrameSequence(pending.sequence))
    }

    /// 模拟断线：清除暂存分片、会话/目录/实体，但保留已见最高会话以拒绝旧握手重放。
    pub fn disconnect(&mut self) {
        self.chunks = None;
        self.state.disconnect();
        self.catalog = None;
    }

    /// 接收并严格校验旧单包/握手字节；失败不修改本地状态/目录/序号并清理暂存分片。
    ///
    /// 该既有 API 只接受旧单包与握手；收到分片包会返回
    /// [`WireError::ChunkedFrameRequired`]，调用方应改用 [`Self::receive_chunked`]。
    pub fn receive(&mut self, bytes: &[u8]) -> Result<WireReceive, WireError> {
        let result = self.receive_single_packet(bytes);
        if result.is_err() {
            self.chunks = None;
        }
        result
    }

    fn receive_single_packet(&mut self, bytes: &[u8]) -> Result<WireReceive, WireError> {
        let packet = decode_packet(bytes, self.max_bytes)?;
        if packet.observer != self.observer.get() {
            return Err(WireError::WrongObserver {
                expected: self.observer,
                actual: ObserverId(packet.observer),
            });
        }
        match packet.body {
            WireBody::Handshake(handshake) => {
                let result = self.receive_handshake(handshake)?;
                self.chunks = None;
                Ok(result)
            }
            WireBody::Frame(frame) => {
                let result = self.receive_frame(frame)?;
                self.chunks = None;
                Ok(result)
            }
            WireBody::FrameChunk(_) => Err(WireError::ChunkedFrameRequired),
        }
    }

    /// 接收旧单包、握手或有界分片帧；分片未齐时返回 [`WireChunkReceive::ChunkPending`]。
    ///
    /// 每片先独立按连接字节预算与结构/目录校验，再绑定到同一观察者、会话、目录版本、
    /// 序号、帧语义与分片总数；乱序分片可暂存，重复/混入/损坏分片立即失败并清理全部
    /// 暂存分片。只有最后一片到齐且完整重组通过后，才原子应用整帧并只返回一次
    /// [`WireChunkReceive::Frame`] 供调用方确认一次。
    pub fn receive_chunked(&mut self, bytes: &[u8]) -> Result<WireChunkReceive, WireError> {
        let result = self.receive_chunked_packet(bytes);
        if result.is_err() {
            self.chunks = None;
        }
        result
    }

    fn receive_chunked_packet(&mut self, bytes: &[u8]) -> Result<WireChunkReceive, WireError> {
        let packet = decode_packet(bytes, self.max_bytes)?;
        if packet.observer != self.observer.get() {
            return Err(WireError::WrongObserver {
                expected: self.observer,
                actual: ObserverId(packet.observer),
            });
        }
        match packet.body {
            WireBody::Handshake(handshake) => {
                let result = self.receive_handshake(handshake)?;
                self.chunks = None;
                let WireReceive::Handshake {
                    session,
                    catalog_version,
                } = result
                else {
                    unreachable!("握手处理只返回 Handshake");
                };
                Ok(WireChunkReceive::Handshake {
                    session,
                    catalog_version,
                })
            }
            WireBody::Frame(frame) => {
                let result = self.receive_frame(frame)?;
                self.chunks = None;
                let WireReceive::Frame {
                    session,
                    sequence,
                    kind,
                    updates,
                } = result
                else {
                    unreachable!("单帧处理只返回 Frame");
                };
                Ok(WireChunkReceive::Frame {
                    session,
                    sequence,
                    kind,
                    updates,
                })
            }
            WireBody::FrameChunk(chunk) => self.receive_chunk(chunk, bytes.len()),
        }
    }

    fn receive_handshake(&mut self, handshake: WireHandshake) -> Result<WireReceive, WireError> {
        let WireHandshake {
            session,
            catalog_version,
            fields,
        } = handshake;
        let catalog = public_catalog_from_wire(session, catalog_version, fields)?;
        let incoming = SessionId(session);
        if let Some(current) = self.state.session() {
            if incoming == current {
                let Some(previous) = self.catalog.as_ref() else {
                    return Err(WireError::HandshakeRequired);
                };
                if catalog.version < previous.version {
                    return Err(WireError::CatalogVersionMismatch {
                        expected: previous.version,
                        actual: catalog.version,
                    });
                }
                if catalog.version == previous.version && catalog != *previous {
                    return Err(WireError::Malformed("目录内容变化但版本未递增".into()));
                }
                retain_authorized_fields(&mut self.state, &catalog);
                self.catalog = Some(catalog.clone());
                return Ok(WireReceive::Handshake {
                    session: current,
                    catalog_version: catalog.version,
                });
            }
            if incoming.get() <= self.highest_session {
                return Err(WireError::StaleSession {
                    incoming,
                    highest: SessionId(self.highest_session),
                });
            }
            self.state.establish_session(incoming);
            self.highest_session = incoming.get();
            self.catalog = Some(catalog.clone());
            return Ok(WireReceive::Handshake {
                session: incoming,
                catalog_version: catalog.version,
            });
        }
        if incoming.get() <= self.highest_session {
            return Err(WireError::StaleSession {
                incoming,
                highest: SessionId(self.highest_session),
            });
        }
        self.state.establish_session(incoming);
        self.highest_session = incoming.get();
        self.catalog = Some(catalog.clone());
        Ok(WireReceive::Handshake {
            session: incoming,
            catalog_version: catalog.version,
        })
    }

    fn receive_frame(&mut self, frame: WireFrame) -> Result<WireReceive, WireError> {
        validate_wire_frame_structure(&frame)?;
        let Some(active_session) = self.state.session() else {
            return Err(WireError::HandshakeRequired);
        };
        if frame.session != active_session.get() {
            return Err(WireError::SessionMismatch {
                expected: active_session,
                actual: SessionId(frame.session),
            });
        }
        let Some(catalog) = self.catalog.as_ref() else {
            return Err(WireError::HandshakeRequired);
        };
        if frame.catalog_version != catalog.version.get() {
            return Err(WireError::CatalogVersionMismatch {
                expected: catalog.version,
                actual: CatalogVersion(frame.catalog_version),
            });
        }
        let kind = frame.kind.to_kind();
        let sequence = FrameSequence(frame.sequence);
        let updates = decode_wire_updates(&frame, catalog)?;
        let observer_frame = ObserverFrame {
            observer: self.observer,
            session: active_session,
            sequence,
            kind,
            updates,
        };
        self.state.apply_frame(&observer_frame)?;
        Ok(WireReceive::Frame {
            session: active_session,
            sequence,
            kind,
            updates: observer_frame.updates.len(),
        })
    }

    fn receive_chunk(
        &mut self,
        chunk: WireFrameChunk,
        wire_bytes: usize,
    ) -> Result<WireChunkReceive, WireError> {
        let field_count = validate_wire_chunk_structure(&chunk)?;
        let Some(active_session) = self.state.session() else {
            return Err(WireError::HandshakeRequired);
        };
        if chunk.session != active_session.get() {
            return Err(WireError::SessionMismatch {
                expected: active_session,
                actual: SessionId(chunk.session),
            });
        }
        {
            let Some(catalog) = self.catalog.as_ref() else {
                return Err(WireError::HandshakeRequired);
            };
            if chunk.catalog_version != catalog.version.get() {
                return Err(WireError::CatalogVersionMismatch {
                    expected: catalog.version,
                    actual: CatalogVersion(chunk.catalog_version),
                });
            }
        }
        let kind = chunk.kind.to_kind();
        let sequence = FrameSequence(chunk.sequence);
        let chunk_count =
            usize::try_from(chunk.chunk_count).map_err(|_| WireError::LimitExceeded("chunks"))?;
        let chunk_index =
            usize::try_from(chunk.chunk_index).map_err(|_| WireError::LimitExceeded("chunks"))?;
        let total_updates = usize::try_from(chunk.total_updates)
            .map_err(|_| WireError::LimitExceeded("updates"))?;
        if let Some(pending) = &self.chunks {
            if pending.session != chunk.session
                || pending.sequence != chunk.sequence
                || pending.kind != chunk.kind
                || pending.catalog_version != chunk.catalog_version
                || pending.chunk_count != chunk_count
                || pending.total_updates != total_updates
            {
                return Err(WireError::ChunkMismatch {
                    expected_sequence: FrameSequence(pending.sequence),
                    actual_sequence: sequence,
                });
            }
            if pending.chunks[chunk_index].is_some() {
                return Err(WireError::DuplicateChunk {
                    sequence,
                    index: chunk.chunk_index,
                });
            }
        }
        // 先按暂存帧元数据拒绝混入的其他帧分片，再校验新帧序号连续性。
        self.state
            .validate_sequence(kind, sequence)
            .map_err(WireError::Apply)?;
        let updates = {
            let catalog = self.catalog.as_ref().ok_or(WireError::HandshakeRequired)?;
            decode_wire_update_slice(&chunk.updates, catalog)?
        };
        let updates_len = updates.len();
        let entity_ids: Vec<u64> = chunk.updates.iter().map(wire_update_entity_id).collect();
        if self.chunks.is_none() {
            self.chunks = Some(PendingChunkedFrame {
                session: chunk.session,
                sequence: chunk.sequence,
                kind: chunk.kind,
                catalog_version: chunk.catalog_version,
                chunk_count,
                total_updates,
                chunks: vec![None; chunk_count],
                seen_entities: BTreeSet::new(),
                received_updates: 0,
                received_fields: 0,
                received_bytes: 0,
            });
        }
        let limit = effective_limit(self.max_bytes);
        let max_total_bytes = MAX_WIRE_CHUNKED_BYTES.min(limit.saturating_mul(MAX_WIRE_CHUNKS));
        let pending = self
            .chunks
            .as_mut()
            .ok_or_else(|| WireError::Malformed("分片暂存状态丢失".into()))?;
        let new_updates = pending
            .received_updates
            .checked_add(updates_len)
            .ok_or(WireError::LimitExceeded("updates"))?;
        if new_updates > total_updates || new_updates > MAX_WIRE_CHUNKED_UPDATES {
            return Err(WireError::LimitExceeded("updates"));
        }
        let new_fields = pending
            .received_fields
            .checked_add(field_count)
            .ok_or(WireError::LimitExceeded("fields"))?;
        if new_fields > MAX_WIRE_CHUNKED_FIELDS {
            return Err(WireError::LimitExceeded("fields"));
        }
        let new_bytes = pending
            .received_bytes
            .checked_add(wire_bytes)
            .ok_or(WireError::LimitExceeded("chunked bytes"))?;
        if new_bytes > max_total_bytes {
            return Err(WireError::LimitExceeded("chunked bytes"));
        }
        for id in &entity_ids {
            if !pending.seen_entities.insert(*id) {
                return Err(WireError::DuplicateEntity(StableEntityId(*id)));
            }
        }
        pending.chunks[chunk_index] = Some(updates);
        pending.received_updates = new_updates;
        pending.received_fields = new_fields;
        pending.received_bytes = new_bytes;
        let received_chunks = pending.received_chunks();
        if received_chunks < pending.chunk_count {
            return Ok(WireChunkReceive::ChunkPending {
                session: active_session,
                sequence,
                chunk_index: chunk.chunk_index,
                received_chunks,
                total_chunks: pending.chunk_count,
            });
        }
        let pending = self
            .chunks
            .take()
            .ok_or_else(|| WireError::Malformed("分片暂存状态丢失".into()))?;
        if pending.received_updates != pending.total_updates {
            return Err(WireError::ChunkUpdateCountMismatch {
                declared: pending.total_updates,
                actual: pending.received_updates,
            });
        }
        let mut updates = Vec::with_capacity(pending.total_updates);
        for part in pending.chunks {
            let Some(mut part_updates) = part else {
                return Err(WireError::Malformed("分片帧不完整".into()));
            };
            updates.append(&mut part_updates);
        }
        let observer_frame = ObserverFrame {
            observer: self.observer,
            session: active_session,
            sequence,
            kind,
            updates,
        };
        self.state.apply_frame(&observer_frame)?;
        Ok(WireChunkReceive::Frame {
            session: active_session,
            sequence,
            kind,
            updates: observer_frame.updates.len(),
        })
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    #[derive(Clone, Debug)]
    pub(crate) enum TestValue {
        I32(i32),
        Bool(bool),
    }

    impl TestValue {
        fn into_wire(self) -> WireRawValue {
            match self {
                Self::I32(value) => WireRawValue::I32(value),
                Self::Bool(value) => WireRawValue::Bool(value),
            }
        }
    }

    #[derive(Clone, Debug)]
    pub(crate) struct TestField {
        pub field_id: u32,
        pub value: TestValue,
    }

    #[derive(Clone, Debug)]
    pub(crate) struct TestComponent {
        pub component: String,
        pub fields: Vec<TestField>,
    }

    #[derive(Clone, Debug)]
    pub(crate) enum TestUpdate {
        Full {
            entity: u64,
            generation: u64,
            components: Vec<TestComponent>,
        },
    }

    #[derive(Clone, Debug)]
    pub(crate) struct TestCatalogField {
        pub component: String,
        pub field_id: u32,
        pub value_type: WireValueType,
        pub replication: Option<String>,
        pub presentation: Option<(String, u64, SampleMethod)>,
    }

    pub(crate) const MAGIC: u32 = WIRE_MAGIC;
    pub(crate) const VERSION: u16 = WIRE_PROTOCOL_VERSION;

    pub(crate) fn encode_test_handshake(
        observer: u64,
        session: u64,
        catalog_version: u64,
        fields: Vec<TestCatalogField>,
    ) -> Vec<u8> {
        encode_test_handshake_with(observer, session, catalog_version, fields, VERSION, MAGIC)
    }

    pub(crate) fn encode_test_handshake_with(
        observer: u64,
        session: u64,
        catalog_version: u64,
        fields: Vec<TestCatalogField>,
        version: u16,
        magic: u32,
    ) -> Vec<u8> {
        let fields = fields
            .into_iter()
            .map(|field| WireFieldDescriptor {
                component: field.component,
                field_id: field.field_id,
                value_type: field.value_type,
                replication: field.replication,
                presentation: field.presentation.map(|(alias, scale_bits, sample)| {
                    WirePresentationDescriptor {
                        alias,
                        scale_bits,
                        sample: WireSample::from_sample(sample),
                    }
                }),
            })
            .collect();
        let packet = WirePacket {
            magic,
            version,
            observer,
            body: WireBody::Handshake(WireHandshake {
                session,
                catalog_version,
                fields,
            }),
        };
        encode_packet(&packet, MAX_WIRE_BYTES).expect("测试握手编码")
    }

    pub(crate) fn encode_test_frame(
        observer: u64,
        session: u64,
        sequence: u64,
        kind: FrameKind,
        catalog_version: u64,
        updates: Vec<TestUpdate>,
    ) -> Vec<u8> {
        encode_test_frame_with(
            observer,
            session,
            sequence,
            kind,
            catalog_version,
            updates,
            VERSION,
            MAGIC,
        )
    }

    #[allow(clippy::too_many_arguments, reason = "测试需要独立构造每个协议字段")]
    pub(crate) fn encode_test_frame_with(
        observer: u64,
        session: u64,
        sequence: u64,
        kind: FrameKind,
        catalog_version: u64,
        updates: Vec<TestUpdate>,
        version: u16,
        magic: u32,
    ) -> Vec<u8> {
        let updates = test_updates_into_wire(updates);
        let packet = WirePacket {
            magic,
            version,
            observer,
            body: WireBody::Frame(WireFrame {
                session,
                sequence,
                kind: WireFrameKind::from_kind(kind),
                catalog_version,
                updates,
            }),
        };
        encode_packet(&packet, MAX_WIRE_BYTES).expect("测试帧编码")
    }

    fn test_updates_into_wire(updates: Vec<TestUpdate>) -> Vec<WireEntityUpdate> {
        updates
            .into_iter()
            .map(|update| match update {
                TestUpdate::Full {
                    entity,
                    generation,
                    components,
                } => WireEntityUpdate::Full(WireFullEntity {
                    entity,
                    generation,
                    components: components
                        .into_iter()
                        .map(|component| WireComponent {
                            component: component.component,
                            fields: component
                                .fields
                                .into_iter()
                                .map(|field| WireField {
                                    field_id: field.field_id,
                                    value: field.value.into_wire(),
                                })
                                .collect(),
                        })
                        .collect(),
                }),
            })
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn encode_test_chunk(
        observer: u64,
        session: u64,
        sequence: u64,
        kind: FrameKind,
        catalog_version: u64,
        chunk_index: u32,
        chunk_count: u32,
        total_updates: u32,
        updates: Vec<TestUpdate>,
    ) -> Vec<u8> {
        encode_test_chunk_with(
            observer,
            session,
            sequence,
            kind,
            catalog_version,
            chunk_index,
            chunk_count,
            total_updates,
            updates,
            VERSION,
            MAGIC,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn encode_test_chunk_with(
        observer: u64,
        session: u64,
        sequence: u64,
        kind: FrameKind,
        catalog_version: u64,
        chunk_index: u32,
        chunk_count: u32,
        total_updates: u32,
        updates: Vec<TestUpdate>,
        version: u16,
        magic: u32,
    ) -> Vec<u8> {
        let updates = test_updates_into_wire(updates);
        let packet = WirePacket {
            magic,
            version,
            observer,
            body: WireBody::FrameChunk(WireFrameChunk {
                session,
                sequence,
                kind: WireFrameKind::from_kind(kind),
                catalog_version,
                chunk_index,
                chunk_count,
                total_updates,
                updates,
            }),
        };
        encode_packet(&packet, MAX_WIRE_BYTES).expect("测试分片编码")
    }
}
