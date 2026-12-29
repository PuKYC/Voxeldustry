//! RFC §11.2/§11.4 本地与远端共用的表现字段目录和按 tick 采样历史。
//!
//! 本模块只消费已经完成会话/授权校验的 [`ProjectedState`] 与冻结视图
//! [`crate::definition::views::FrozenViews`]，不重新实现权限判断，也不读取或
//! 写回权威 World：
//!
//! - [`FieldCatalog`] 把视图中的表现字段按稳定顺序分配非零短 ID，并生成确定性的
//!   目录版本；目录有最大字段数上限；
//! - [`FieldSampler`] 在每次固定步结束时批量采集当前可见实体/字段，历史按字段
//!   使用有界环形队列保存；
//! - 字段值直接使用投影已换算好的显示值（`ProjectedPresentationField::value`），
//!   不再读取 [`crate::definition::views::ConvertOp`] 重复缩放；
//! - 渲染时刻通过 [`FieldSampler::sample_at`] 批量采样：`linear` 在相邻样本间
//!   线性插值，`step` 保持前一个样本，永不在最新样本之后外推；
//! - 断线、会话变化、观察者变化、实体移除、可见性代次变化或字段撤销都会立即
//!   删除不再有效的历史，而不是等下一次固定步；
//! - 历史只服务表现，不提供任何写回模拟或预测重放的入口；本模块也不扩展已有
//!   运动预测，只保留当前已经验证过的运动路径。
//!
//! ## 时间与边界语义
//!
//! - 固定步样本的 `tick` 表示该固定步**完成后**的逻辑 tick；`sample_at(t)` 的
//!   `t` 使用同一固定步单位的浮点坐标（例如 tick 5 与 6 之间的渲染时刻为 `5.5`）。
//! - **零固定步**：渲染帧之间没有调用 [`FieldSampler::sample_tick`] 时，已有区间
//!   仍可反复采样；同一 tick 再次采样只刷新该 tick 的最新样本，不追加重复点。
//! - **多固定步 / 低帧率**：一个渲染帧之前完成多个固定步时，每个固定步各记录一次
//!   样本；渲染只按实际时刻采样，不把渲染帧率当成逻辑频率，也不跳过中间样本。
//! - **跳跃**：历史只对保留窗口内的时间坐标插值；时间坐标早于最旧样本或晚于最新
//!   样本超过 `max_sample_age_ticks` 时视为过期样本，不插值也不外推。模拟传送、
//!   重生或轮次切换等不连续应由调用方显式调用 [`FieldSampler::reset`] 或
//!   [`FieldSampler::reset_entity`] 切断旧历史；仅 tick 稀疏但连续（例如远端稀疏
//!   快照）仍按保留样本的时间跨度插值。
//! - **过期样本**：超过时间窗或容量上限的旧样本会被移除；采样时无法由保留区间
//!   覆盖的字段会进入 [`SampleBatch::expired`]，不会产生伪造值。

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;

use crate::definition::views::{FrozenViews, SampleMethod, ViewValueType};
use crate::definition::{Audience, FieldId, FrozenDefinition, StableTypeId, ValueType};
use crate::identity::StableEntityId;
use crate::ids::fnv1a32;
use crate::projection::{
    CatalogVersion, ObserverId, ProjectedState, PublicFieldCatalog, SessionId,
    VisibilityGeneration, WireValueType,
};

/// 目录编码/哈希格式版本；目录内容变化时版本也会变化。
pub const FIELD_CATALOG_FORMAT_VERSION: u32 = 1;
/// 默认最多允许的表现字段目录条目数。
pub const DEFAULT_MAX_CATALOG_FIELDS: usize = 1024;
/// 默认每个实体字段保留的历史样本数。
pub const DEFAULT_HISTORY_CAPACITY: usize = 64;
/// 默认允许同时跟踪的、带表现字段的实体数。
pub const DEFAULT_MAX_TRACKED_ENTITIES: usize = 1024;
/// 默认样本最大有效时间跨度（固定步数）。
pub const DEFAULT_MAX_SAMPLE_AGE_TICKS: u64 = 64;

/// 目录中的短字段 ID。`0` 保留给“无字段”，分配从 `1` 开始。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FieldShortId(u16);

impl FieldShortId {
    /// 由线格式/外部裸值构造；`0` 无效。
    #[must_use]
    pub const fn new(raw: u16) -> Option<Self> {
        if raw == 0 {
            None
        } else {
            Some(Self(raw))
        }
    }

    /// 裸值，非零。
    #[must_use]
    pub const fn get(self) -> u16 {
        self.0
    }
}

impl fmt::Display for FieldShortId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// 表现字段目录的确定性版本。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FieldCatalogVersion(u32);

impl FieldCatalogVersion {
    /// 裸值。
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }
}

impl fmt::Display for FieldCatalogVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// 一个表现字段的目录条目；只描述元数据，不含授权后的字段值。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldCatalogEntry {
    /// 会话/协议中的短字段 ID（非零、目录内唯一）。
    pub short_id: FieldShortId,
    /// 稳定逻辑组件 ID。
    pub component: String,
    /// 组件稳定类型 ID。
    pub component_type_id: StableTypeId,
    /// 源字段稳定 ID。
    pub source_field_id: FieldId,
    /// 源字段名。
    pub source_name: String,
    /// 表现别名。
    pub alias: String,
    /// 源字段逻辑类型。
    pub source_type: ValueType,
    /// 显示值类型（当前固定为 f32）。
    pub display_type: ViewValueType,
    /// 源字段单位；视图换算后的输出单位不在当前视图格式中声明。
    pub source_unit: Option<String>,
    /// 视图声明的受众上限；实际可见性由 [`ProjectedState`] 负责过滤。
    pub audience: Audience,
    /// 显示值采样方式。
    pub sample: SampleMethod,
}

/// 构造表现字段目录时的校验错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FieldCatalogError {
    /// 视图引用了定义中不存在的组件。
    MissingComponent { component: String },
    /// 视图引用了定义中不存在的源字段。
    MissingSourceField { component: String, field: String },
    /// 视图产生重复的 `(component, source_field_id, alias)` 键。
    DuplicateField {
        component: String,
        source_field_id: FieldId,
        alias: String,
    },
    /// 目录条目数超过配置上限。
    TooManyFields { count: usize, limit: usize },
    /// 短 ID 超过 `u16::MAX` 可分配范围。
    ShortIdExhausted,
    /// 公共目录中的字段缺少必要元数据或元数据非法。
    InvalidPublicField {
        /// 组件 ID。
        component: String,
        /// 字段 ID。
        field_id: FieldId,
        /// 拒绝原因。
        reason: &'static str,
    },
}

impl fmt::Display for FieldCatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingComponent { component } => {
                write!(f, "表现视图引用了未声明组件 {component}")
            }
            Self::MissingSourceField { component, field } => {
                write!(f, "组件 {component} 的表现视图引用了未知源字段 {field}")
            }
            Self::DuplicateField {
                component,
                source_field_id,
                alias,
            } => write!(
                f,
                "组件 {component} 字段 {source_field_id} 的别名 {alias} 在表现目录中重复"
            ),
            Self::TooManyFields { count, limit } => {
                write!(f, "表现字段目录有 {count} 项，超过上限 {limit}")
            }
            Self::ShortIdExhausted => write!(f, "表现字段短 ID 已耗尽"),
            Self::InvalidPublicField {
                component,
                field_id,
                reason,
            } => write!(
                f,
                "公共表现目录字段 {component}.{} 非法：{reason}",
                field_id.get()
            ),
        }
    }
}

impl std::error::Error for FieldCatalogError {}

/// 本地与远端共用的有界表现字段目录。
///
/// 条目按 `(component, source_field_id, alias)` 稳定排序，短 ID 从 `1` 连续分配；
/// 相同的冻结定义/视图必然得到相同短 ID 与 [`FieldCatalogVersion`]。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldCatalog {
    version: FieldCatalogVersion,
    entries: Vec<FieldCatalogEntry>,
    max_fields: usize,
    public_version: Option<CatalogVersion>,
}

impl FieldCatalog {
    /// 用默认上限从冻结定义和视图构造目录。
    pub fn from_views(
        definition: &FrozenDefinition,
        views: &FrozenViews,
    ) -> Result<Self, FieldCatalogError> {
        Self::from_views_bounded(definition, views, DEFAULT_MAX_CATALOG_FIELDS)
    }

    /// 用显式条目上限构造目录；超过上限直接报错，不静默截断。
    pub fn from_views_bounded(
        definition: &FrozenDefinition,
        views: &FrozenViews,
        max_fields: usize,
    ) -> Result<Self, FieldCatalogError> {
        let mut entries = Vec::new();
        for view in views.views() {
            let Some(component_def) = definition.component(&view.component) else {
                return Err(FieldCatalogError::MissingComponent {
                    component: view.component.clone(),
                });
            };
            let Some(presentation) = &view.presentation else {
                continue;
            };
            for field in &presentation.fields {
                let Some(source_def) = component_def.field(&field.source) else {
                    return Err(FieldCatalogError::MissingSourceField {
                        component: view.component.clone(),
                        field: field.source.clone(),
                    });
                };
                entries.push(FieldCatalogEntry {
                    short_id: FieldShortId(0),
                    component: view.component.clone(),
                    component_type_id: component_def.type_id,
                    source_field_id: source_def.id,
                    source_name: field.source.clone(),
                    alias: field.alias.clone(),
                    source_type: field.source_type,
                    display_type: field.display_type,
                    source_unit: source_def.unit.clone(),
                    audience: field.audience,
                    sample: field.sample,
                });
            }
        }

        entries.sort_by(|left, right| {
            (
                left.component.as_str(),
                left.source_field_id,
                left.alias.as_str(),
            )
                .cmp(&(
                    right.component.as_str(),
                    right.source_field_id,
                    right.alias.as_str(),
                ))
        });
        for pair in entries.windows(2) {
            if (
                pair[0].component.as_str(),
                pair[0].source_field_id,
                pair[0].alias.as_str(),
            ) == (
                pair[1].component.as_str(),
                pair[1].source_field_id,
                pair[1].alias.as_str(),
            ) {
                return Err(FieldCatalogError::DuplicateField {
                    component: pair[1].component.clone(),
                    source_field_id: pair[1].source_field_id,
                    alias: pair[1].alias.clone(),
                });
            }
        }
        if entries.len() > max_fields {
            return Err(FieldCatalogError::TooManyFields {
                count: entries.len(),
                limit: max_fields,
            });
        }
        for (index, entry) in entries.iter_mut().enumerate() {
            let raw = u16::try_from(index + 1).map_err(|_| FieldCatalogError::ShortIdExhausted)?;
            entry.short_id = FieldShortId(raw);
        }

        let version = compute_catalog_version(&entries, None);
        Ok(Self {
            version,
            entries,
            max_fields,
            public_version: None,
        })
    }

    /// 从观察者已授权的 [`PublicFieldCatalog`] 构造短目录。
    ///
    /// 只接收公共目录中带有展示描述符的字段，绝不经由冻结全目录补入未授权项；
    /// 公共目录不携带的组件类型 ID/单位/声明受众只保留安全占位值，授权边界以
    /// 公共目录本身为准。短 ID 按 `(component, field_id, alias)` 稳定分配。
    pub fn from_public_catalog(public: &PublicFieldCatalog) -> Result<Self, FieldCatalogError> {
        Self::from_public_catalog_bounded(public, DEFAULT_MAX_CATALOG_FIELDS)
    }

    /// 从授权公共目录构造短目录，并显式限制条目数。
    pub fn from_public_catalog_bounded(
        public: &PublicFieldCatalog,
        max_fields: usize,
    ) -> Result<Self, FieldCatalogError> {
        let mut entries = Vec::new();
        let mut seen_fields = BTreeSet::new();
        for descriptor in &public.fields {
            let Some(presentation) = &descriptor.presentation else {
                continue;
            };
            if descriptor.component.is_empty() {
                return Err(FieldCatalogError::InvalidPublicField {
                    component: descriptor.component.clone(),
                    field_id: descriptor.field_id,
                    reason: "组件 ID 为空",
                });
            }
            if descriptor.field_id.get() == 0 {
                return Err(FieldCatalogError::InvalidPublicField {
                    component: descriptor.component.clone(),
                    field_id: descriptor.field_id,
                    reason: "字段 ID 不能为 0",
                });
            }
            if presentation.alias.is_empty() {
                return Err(FieldCatalogError::InvalidPublicField {
                    component: descriptor.component.clone(),
                    field_id: descriptor.field_id,
                    reason: "展示别名不能为空",
                });
            }
            if !f64::from_bits(presentation.scale_bits).is_finite() {
                return Err(FieldCatalogError::InvalidPublicField {
                    component: descriptor.component.clone(),
                    field_id: descriptor.field_id,
                    reason: "展示缩放因子必须有限",
                });
            }
            if !seen_fields.insert((descriptor.component.as_str(), descriptor.field_id)) {
                return Err(FieldCatalogError::DuplicateField {
                    component: descriptor.component.clone(),
                    source_field_id: descriptor.field_id,
                    alias: presentation.alias.clone(),
                });
            }
            let source_type = match descriptor.value_type {
                WireValueType::I32 => ValueType::I32,
                WireValueType::Bool => ValueType::Bool,
                WireValueType::StableEntityId => ValueType::StableEntityId,
            };
            entries.push(FieldCatalogEntry {
                short_id: FieldShortId(0),
                component: descriptor.component.clone(),
                // 公共目录不暴露冻结定义的组件类型 ID；0 表示未知，不伪造身份。
                component_type_id: StableTypeId::INVALID,
                source_field_id: descriptor.field_id,
                source_name: descriptor.replication.clone().unwrap_or_default(),
                alias: presentation.alias.clone(),
                source_type,
                display_type: ViewValueType::F32,
                source_unit: None,
                audience: Audience::Subscribers,
                sample: presentation.sample,
            });
        }

        entries.sort_by(|left, right| {
            (
                left.component.as_str(),
                left.source_field_id,
                left.alias.as_str(),
            )
                .cmp(&(
                    right.component.as_str(),
                    right.source_field_id,
                    right.alias.as_str(),
                ))
        });
        if entries.len() > max_fields {
            return Err(FieldCatalogError::TooManyFields {
                count: entries.len(),
                limit: max_fields,
            });
        }
        for (index, entry) in entries.iter_mut().enumerate() {
            let raw = u16::try_from(index + 1).map_err(|_| FieldCatalogError::ShortIdExhausted)?;
            entry.short_id = FieldShortId(raw);
        }
        let version = compute_catalog_version(&entries, Some(public.version));
        Ok(Self {
            version,
            entries,
            max_fields,
            public_version: Some(public.version),
        })
    }

    /// 从公共目录构造的便捷别名。
    pub fn from_public(public: &PublicFieldCatalog) -> Result<Self, FieldCatalogError> {
        Self::from_public_catalog(public)
    }

    /// 空目录（失败关闭时用于替换旧授权目录）。
    #[must_use]
    pub fn empty() -> Self {
        Self {
            version: compute_catalog_version(&[], None),
            entries: Vec::new(),
            max_fields: DEFAULT_MAX_CATALOG_FIELDS,
            public_version: None,
        }
    }

    /// 目录版本。
    #[must_use]
    pub const fn version(&self) -> FieldCatalogVersion {
        self.version
    }

    /// 构造来源的逐连接公共目录版本；由冻结视图构造时为 `None`。
    #[must_use]
    pub const fn public_catalog_version(&self) -> Option<CatalogVersion> {
        self.public_version
    }

    /// 构造时允许的最大条目数。
    #[must_use]
    pub const fn max_fields(&self) -> usize {
        self.max_fields
    }

    /// 目录条目数。
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 是否没有表现字段。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 按短 ID 升序（亦即分配顺序）返回全部条目。
    #[must_use]
    pub fn entries(&self) -> &[FieldCatalogEntry] {
        &self.entries
    }

    /// 按短 ID 查询条目。
    #[must_use]
    pub fn entry(&self, short_id: FieldShortId) -> Option<&FieldCatalogEntry> {
        let index = usize::from(short_id.get().checked_sub(1)?);
        self.entries
            .get(index)
            .filter(|entry| entry.short_id == short_id)
    }

    /// 按逻辑键查询短 ID。
    #[must_use]
    pub fn short_id(
        &self,
        component: &str,
        source_field_id: FieldId,
        alias: &str,
    ) -> Option<FieldShortId> {
        self.entries
            .binary_search_by(|entry| {
                (
                    entry.component.as_str(),
                    entry.source_field_id,
                    entry.alias.as_str(),
                )
                    .cmp(&(component, source_field_id, alias))
            })
            .ok()
            .map(|index| self.entries[index].short_id)
    }
}

fn compute_catalog_version(
    entries: &[FieldCatalogEntry],
    public_version: Option<CatalogVersion>,
) -> FieldCatalogVersion {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&FIELD_CATALOG_FORMAT_VERSION.to_le_bytes());
    if let Some(version) = public_version {
        bytes.push(1);
        bytes.extend_from_slice(&version.get().to_le_bytes());
    } else {
        bytes.push(0);
    }
    for entry in entries {
        bytes.extend_from_slice(&entry.short_id.get().to_le_bytes());
        push_str(&mut bytes, &entry.component);
        bytes.extend_from_slice(&entry.component_type_id.get().to_le_bytes());
        bytes.extend_from_slice(&entry.source_field_id.get().to_le_bytes());
        push_str(&mut bytes, &entry.source_name);
        push_str(&mut bytes, &entry.alias);
        bytes.push(match entry.source_type {
            ValueType::I32 => 0,
            ValueType::Bool => 1,
            ValueType::StableEntityId => 2,
        });
        bytes.push(match entry.display_type {
            ViewValueType::F32 => 0,
        });
        match &entry.source_unit {
            Some(unit) => {
                bytes.push(1);
                push_str(&mut bytes, unit);
            }
            None => bytes.push(0),
        }
        bytes.push(match entry.audience {
            Audience::ServerOnly => 0,
            Audience::Owner => 1,
            Audience::Subscribers => 2,
        });
        bytes.push(match entry.sample {
            SampleMethod::Linear => 0,
            SampleMethod::Step => 1,
        });
    }
    FieldCatalogVersion(fnv1a32(&bytes))
}

fn push_str(bytes: &mut Vec<u8>, value: &str) {
    let len = u32::try_from(value.len()).expect("字段元数据字符串长度不会超过 u32");
    bytes.extend_from_slice(&len.to_le_bytes());
    bytes.extend_from_slice(value.as_bytes());
}

/// 采样历史的大小与有效期配置。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FieldSampleConfig {
    /// 每个实体字段保留的最大样本数（有界环形队列）。
    pub history_capacity: usize,
    /// 同时跟踪的最大实体数（只计带表现字段的可见实体）。
    pub max_tracked_entities: usize,
    /// 样本最大有效时间跨度（固定步数）：超过后旧样本被移除，采样返回过期。
    pub max_sample_age_ticks: u64,
}

impl Default for FieldSampleConfig {
    fn default() -> Self {
        Self {
            history_capacity: DEFAULT_HISTORY_CAPACITY,
            max_tracked_entities: DEFAULT_MAX_TRACKED_ENTITIES,
            max_sample_age_ticks: DEFAULT_MAX_SAMPLE_AGE_TICKS,
        }
    }
}

/// 批量采样/同步时的错误；失败不会写入新的固定步样本。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FieldSampleError {
    /// 配置含零值/非法边界。
    InvalidConfig { field: &'static str },
    /// 投影包含目录之外的字段（视图与投影状态不匹配）。
    UnknownField {
        entity: StableEntityId,
        component: String,
        source_field_id: FieldId,
        alias: String,
    },
    /// 投影字段的采样方式与冻结视图目录不一致。
    FieldMetadataMismatch {
        entity: StableEntityId,
        field: FieldShortId,
        expected: SampleMethod,
        actual: SampleMethod,
    },
    /// 投影字段值不是有限 f32。
    NonFiniteValue {
        entity: StableEntityId,
        component: String,
        source_field_id: FieldId,
        alias: String,
    },
    /// 可见实体数超过配置上限。
    TooManyEntities { count: usize, limit: usize },
    /// 固定步 tick 早于已采样 tick；拒绝倒序写入（已先完成授权清理）。
    StaleTick { latest: u64, incoming: u64 },
    /// 渲染采样时刻不是有限数值。
    InvalidRenderTick,
}

impl fmt::Display for FieldSampleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig { field } => write!(f, "采样配置字段 {field} 不能为 0"),
            Self::UnknownField {
                entity,
                component,
                source_field_id,
                alias,
            } => write!(
                f,
                "实体 {} 的组件 {component} 字段 {source_field_id}（别名 {alias}）不在表现目录中",
                entity.0
            ),
            Self::FieldMetadataMismatch {
                entity,
                field,
                expected,
                actual,
            } => write!(
                f,
                "实体 {} 字段 {field} 采样方式不一致：目录为 {expected:?}，投影为 {actual:?}",
                entity.0
            ),
            Self::NonFiniteValue {
                entity,
                component,
                source_field_id,
                alias,
            } => write!(
                f,
                "实体 {} 的组件 {component} 字段 {source_field_id}（别名 {alias}）显示值非有限",
                entity.0
            ),
            Self::TooManyEntities { count, limit } => {
                write!(f, "可见表现实体有 {count} 个，超过跟踪上限 {limit}")
            }
            Self::StaleTick { latest, incoming } => {
                write!(f, "固定步 tick {incoming} 早于已采样 tick {latest}")
            }
            Self::InvalidRenderTick => write!(f, "渲染采样时刻必须为有限数值"),
        }
    }
}

impl std::error::Error for FieldSampleError {}

/// 采样结果对应的解析方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleResolution {
    /// 渲染时刻正好命中样本 tick。
    Exact,
    /// 两段 `linear` 样本之间线性插值。
    Interpolated,
    /// 两段 `step` 样本之间保持前一个样本。
    Stepped,
    /// 渲染时刻晚于最新样本但未超过最大年龄：保持最新样本，不外推。
    Held,
}

/// 批量采样结果中的一个有效字段值。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SampledField {
    /// 稳定实体 ID。
    pub entity: StableEntityId,
    /// 目录短字段 ID。
    pub field: FieldShortId,
    /// 采样时的实体可见性代次。
    pub generation: VisibilityGeneration,
    /// 已换算的显示值（不会重复缩放）。
    pub value: f32,
    /// 值的解析方式。
    pub resolution: SampleResolution,
}

/// 当前仍被跟踪、但在请求时刻已过期的字段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExpiredField {
    /// 稳定实体 ID。
    pub entity: StableEntityId,
    /// 目录短字段 ID。
    pub field: FieldShortId,
    /// 字段所属实体的可见性代次。
    pub generation: VisibilityGeneration,
}

/// 一次批量渲染采样的结果。
#[derive(Clone, Debug, PartialEq)]
pub struct SampleBatch {
    /// 采样所用目录版本。
    pub catalog_version: FieldCatalogVersion,
    /// 请求的渲染固定步坐标。
    pub render_tick: f64,
    /// 有效值（按实体稳定 ID、短字段 ID 排序）。
    pub samples: Vec<SampledField>,
    /// 因时间窗/最旧样本边界而无法给出的字段（同样有序）。
    pub expired: Vec<ExpiredField>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct FieldPoint {
    tick: u64,
    value: f32,
}

#[derive(Clone, Debug, PartialEq)]
struct FieldTrack {
    method: SampleMethod,
    points: VecDeque<FieldPoint>,
}

#[derive(Clone, Debug, PartialEq)]
struct EntityTrack {
    generation: VisibilityGeneration,
    fields: BTreeMap<FieldShortId, FieldTrack>,
}

#[derive(Clone, Debug)]
struct SnapshotField {
    short_id: FieldShortId,
    method: SampleMethod,
    value: f32,
}

#[derive(Clone, Debug)]
struct SnapshotEntity {
    id: StableEntityId,
    generation: VisibilityGeneration,
    fields: Vec<SnapshotField>,
}

/// 按固定步批量采集授权投影并按渲染时刻批量采样的表现历史。
///
/// 本类型不持有 World，不修改模拟状态，也不参与预测/回滚；它只把
/// [`ProjectedState`] 中的显示值复制成有界表现历史。
#[derive(Clone, Debug, PartialEq)]
pub struct FieldSampler {
    catalog: FieldCatalog,
    config: FieldSampleConfig,
    observer: Option<ObserverId>,
    session: Option<SessionId>,
    last_tick: Option<u64>,
    entities: BTreeMap<u64, EntityTrack>,
}

impl FieldSampler {
    /// 使用默认配置创建采样器。
    #[must_use]
    pub fn new(catalog: FieldCatalog) -> Self {
        Self {
            catalog,
            config: FieldSampleConfig::default(),
            observer: None,
            session: None,
            last_tick: None,
            entities: BTreeMap::new(),
        }
    }

    /// 从观察者已授权的公共目录创建采样器。
    pub fn from_public_catalog(public: &PublicFieldCatalog) -> Result<Self, FieldCatalogError> {
        Ok(Self::new(FieldCatalog::from_public_catalog(public)?))
    }

    /// 替换短目录并切断全部旧历史（短 ID 可能已重排）。
    pub fn replace_catalog(&mut self, catalog: FieldCatalog) {
        self.catalog = catalog;
        self.reset();
    }

    /// 应用新的授权公共目录；内容或版本变化时替换目录并清空历史。
    ///
    /// 目录构造失败时失败关闭：清空历史并换成空目录，绝不继续使用可能已撤权的
    /// 旧别名；返回 `Ok(true)` 表示目录发生了替换。
    pub fn apply_public_catalog(
        &mut self,
        public: &PublicFieldCatalog,
    ) -> Result<bool, FieldCatalogError> {
        match FieldCatalog::from_public_catalog(public) {
            Ok(next) => {
                let changed = next != self.catalog;
                if changed {
                    self.replace_catalog(next);
                }
                Ok(changed)
            }
            Err(error) => {
                self.replace_catalog(FieldCatalog::empty());
                Err(error)
            }
        }
    }

    /// 使用显式配置创建采样器；零容量/零上限配置会被拒绝。
    pub fn with_config(
        catalog: FieldCatalog,
        config: FieldSampleConfig,
    ) -> Result<Self, FieldSampleError> {
        if config.history_capacity == 0 {
            return Err(FieldSampleError::InvalidConfig {
                field: "history_capacity",
            });
        }
        if config.max_tracked_entities == 0 {
            return Err(FieldSampleError::InvalidConfig {
                field: "max_tracked_entities",
            });
        }
        if config.max_sample_age_ticks == 0 {
            return Err(FieldSampleError::InvalidConfig {
                field: "max_sample_age_ticks",
            });
        }
        Ok(Self {
            catalog,
            config,
            observer: None,
            session: None,
            last_tick: None,
            entities: BTreeMap::new(),
        })
    }

    /// 目录引用。
    #[must_use]
    pub const fn catalog(&self) -> &FieldCatalog {
        &self.catalog
    }

    /// 采样使用的目录版本。
    #[must_use]
    pub const fn catalog_version(&self) -> FieldCatalogVersion {
        self.catalog.version()
    }

    /// 当前配置。
    #[must_use]
    pub const fn config(&self) -> FieldSampleConfig {
        self.config
    }

    /// 当前绑定的观察者（尚未接触任何状态时为 `None`）。
    #[must_use]
    pub const fn bound_observer(&self) -> Option<ObserverId> {
        self.observer
    }

    /// 当前绑定的投影会话（断线清理后为 `None`）。
    #[must_use]
    pub const fn session(&self) -> Option<SessionId> {
        self.session
    }

    /// 最近一次固定步采样 tick。
    #[must_use]
    pub const fn last_tick(&self) -> Option<u64> {
        self.last_tick
    }

    /// 当前跟踪的实体数。
    #[must_use]
    pub fn tracked_entity_count(&self) -> usize {
        self.entities.len()
    }

    /// 查询某实体字段当前保留的样本数；未跟踪时为 `0`。
    #[must_use]
    pub fn history_len(&self, entity: StableEntityId, field: FieldShortId) -> usize {
        self.entities
            .get(&entity.0)
            .and_then(|track| track.fields.get(&field))
            .map_or(0, |track| track.points.len())
    }

    /// 立即按当前投影清理失效记录，但不追加新的固定步样本。
    ///
    /// 用于没有固定步的渲染帧发生撤权、所有权迁移、实体移除、断线或重连时；
    /// 尚未握手/已断线会清空全部历史。若已有最近 tick，同一代次下新出现的字段
    /// 会在该 tick 种下当前显示值以便立即展示，已有字段的旧历史不会被改写。
    pub fn reconcile(&mut self, state: &ProjectedState) -> Result<(), FieldSampleError> {
        let snapshots = match self.collect_snapshots(state) {
            Ok(snapshots) => snapshots,
            Err(error) => {
                self.reset();
                return Err(error);
            }
        };
        let same_identity =
            self.observer == Some(state.observer()) && self.session == state.session();
        let seed_tick = if same_identity { self.last_tick } else { None };
        self.reconcile_snapshots(state.observer(), state.session(), &snapshots, seed_tick);
        Ok(())
    }

    /// 批量采集一个已完成固定步的授权投影。
    ///
    /// 同一 tick 再次调用只刷新该 tick 的最新样本而不重复追加；更早的 tick 会被
    /// 拒绝（[`FieldSampleError::StaleTick`]），但在返回错误前仍会先完成撤权/
    /// 代次清理。断线/未握手状态不记录样本并清空旧历史。
    pub fn sample_tick(
        &mut self,
        state: &ProjectedState,
        tick: u64,
    ) -> Result<(), FieldSampleError> {
        let snapshots = match self.collect_snapshots(state) {
            Ok(snapshots) => snapshots,
            Err(error) => {
                self.reset();
                return Err(error);
            }
        };
        self.reconcile_snapshots(state.observer(), state.session(), &snapshots, None);
        if state.session().is_none() {
            return Ok(());
        }
        if let Some(latest) = self.last_tick {
            if tick < latest {
                return Err(FieldSampleError::StaleTick {
                    latest,
                    incoming: tick,
                });
            }
        }

        let cutoff = tick.saturating_sub(self.config.max_sample_age_ticks);
        for snapshot in &snapshots {
            let entity_track = self
                .entities
                .entry(snapshot.id.0)
                .or_insert_with(|| EntityTrack {
                    generation: snapshot.generation,
                    fields: BTreeMap::new(),
                });
            for field in &snapshot.fields {
                let track = entity_track
                    .fields
                    .entry(field.short_id)
                    .or_insert_with(|| FieldTrack {
                        method: field.method,
                        points: VecDeque::new(),
                    });
                if let Some(back) = track.points.back_mut() {
                    if back.tick == tick {
                        back.value = field.value;
                        continue;
                    }
                }
                if track.points.len() >= self.config.history_capacity {
                    track.points.pop_front();
                }
                track.points.push_back(FieldPoint {
                    tick,
                    value: field.value,
                });
                while track
                    .points
                    .front()
                    .is_some_and(|point| point.tick < cutoff)
                {
                    track.points.pop_front();
                }
            }
        }
        self.last_tick = Some(tick);
        Ok(())
    }

    /// 先用当前投影同步授权/代次清理，再在渲染时刻批量采样。
    ///
    /// 适合每帧渲染路径：即使本帧没有固定步，撤权、断线、实体移除或代次变化
    /// 也会在采样前立即清掉旧历史。
    pub fn sample_at_state(
        &mut self,
        state: &ProjectedState,
        render_tick: f64,
    ) -> Result<SampleBatch, FieldSampleError> {
        self.reconcile(state)?;
        self.sample_at(render_tick)
    }

    /// 在渲染时刻批量采样全部保留字段。
    ///
    /// `render_tick` 使用固定步单位；每个实体/字段只计算一次。结果与目录版本
    /// 一起返回，调用方应每帧只调用一次并把结果机械交给表现端。
    pub fn sample_at(&self, render_tick: f64) -> Result<SampleBatch, FieldSampleError> {
        if !render_tick.is_finite() {
            return Err(FieldSampleError::InvalidRenderTick);
        }
        let mut samples = Vec::new();
        let mut expired = Vec::new();
        for (&entity_key, entity_track) in &self.entities {
            let entity = StableEntityId(entity_key);
            for (&short_id, track) in &entity_track.fields {
                match resolve_track(track, render_tick, self.config.max_sample_age_ticks) {
                    Some((value, resolution)) => samples.push(SampledField {
                        entity,
                        field: short_id,
                        generation: entity_track.generation,
                        value,
                        resolution,
                    }),
                    None => expired.push(ExpiredField {
                        entity,
                        field: short_id,
                        generation: entity_track.generation,
                    }),
                }
            }
        }
        Ok(SampleBatch {
            catalog_version: self.catalog.version(),
            render_tick,
            samples,
            expired,
        })
    }

    /// 清空全部历史并允许从任意 tick 重新开始时间线；保留目录、配置与当前绑定。
    pub fn reset(&mut self) {
        self.entities.clear();
        self.last_tick = None;
    }

    /// 只清除一个实体的全部历史；下一次采样从新段开始，不与旧段插值。
    pub fn reset_entity(&mut self, entity: StableEntityId) {
        self.entities.remove(&entity.0);
    }

    fn collect_snapshots(
        &self,
        state: &ProjectedState,
    ) -> Result<Vec<SnapshotEntity>, FieldSampleError> {
        let mut snapshots = Vec::new();
        for entity in state.entities() {
            let mut fields = BTreeMap::new();
            for component in &entity.components {
                for projected in &component.presentation {
                    let Some(short_id) = self.catalog.short_id(
                        &component.component,
                        projected.source_field_id,
                        &projected.alias,
                    ) else {
                        return Err(FieldSampleError::UnknownField {
                            entity: entity.id,
                            component: component.component.clone(),
                            source_field_id: projected.source_field_id,
                            alias: projected.alias.clone(),
                        });
                    };
                    let Some(entry) = self.catalog.entry(short_id) else {
                        return Err(FieldSampleError::UnknownField {
                            entity: entity.id,
                            component: component.component.clone(),
                            source_field_id: projected.source_field_id,
                            alias: projected.alias.clone(),
                        });
                    };
                    if entry.sample != projected.sample {
                        return Err(FieldSampleError::FieldMetadataMismatch {
                            entity: entity.id,
                            field: short_id,
                            expected: entry.sample,
                            actual: projected.sample,
                        });
                    }
                    if !projected.value.is_finite() {
                        return Err(FieldSampleError::NonFiniteValue {
                            entity: entity.id,
                            component: component.component.clone(),
                            source_field_id: projected.source_field_id,
                            alias: projected.alias.clone(),
                        });
                    }
                    fields.insert(
                        short_id,
                        SnapshotField {
                            short_id,
                            method: entry.sample,
                            // ProjectedPresentationField 已由视图换算，这里原样使用。
                            value: projected.value,
                        },
                    );
                }
            }
            if fields.is_empty() {
                continue;
            }
            snapshots.push(SnapshotEntity {
                id: entity.id,
                generation: entity.generation,
                fields: fields.into_values().collect(),
            });
        }
        if snapshots.len() > self.config.max_tracked_entities {
            return Err(FieldSampleError::TooManyEntities {
                count: snapshots.len(),
                limit: self.config.max_tracked_entities,
            });
        }
        Ok(snapshots)
    }

    fn reconcile_snapshots(
        &mut self,
        observer: ObserverId,
        session: Option<SessionId>,
        snapshots: &[SnapshotEntity],
        seed_tick: Option<u64>,
    ) {
        if self.observer != Some(observer) || self.session != session {
            self.entities.clear();
            self.last_tick = None;
            self.observer = Some(observer);
            self.session = session;
        }
        if session.is_none() {
            self.entities.clear();
            self.last_tick = None;
            return;
        }

        let by_id: BTreeMap<u64, &SnapshotEntity> = snapshots
            .iter()
            .map(|snapshot| (snapshot.id.0, snapshot))
            .collect();
        self.entities.retain(|key, entity_track| {
            by_id
                .get(key)
                .is_some_and(|snapshot| snapshot.generation == entity_track.generation)
        });

        for snapshot in snapshots {
            if !self.entities.contains_key(&snapshot.id.0) {
                if seed_tick.is_none() {
                    // 没有固定步、也没有可种的 tick：无需为空字段创建历史条目。
                    continue;
                }
                self.entities.insert(
                    snapshot.id.0,
                    EntityTrack {
                        generation: snapshot.generation,
                        fields: BTreeMap::new(),
                    },
                );
            }
            let Some(entity_track) = self.entities.get_mut(&snapshot.id.0) else {
                continue;
            };
            let present: BTreeSet<FieldShortId> =
                snapshot.fields.iter().map(|field| field.short_id).collect();
            entity_track
                .fields
                .retain(|short_id, _| present.contains(short_id));
            for field in &snapshot.fields {
                if seed_tick.is_none() && !entity_track.fields.contains_key(&field.short_id) {
                    continue;
                }
                let track = entity_track
                    .fields
                    .entry(field.short_id)
                    .or_insert_with(|| FieldTrack {
                        method: field.method,
                        points: VecDeque::new(),
                    });
                if let Some(tick) = seed_tick {
                    if track.points.is_empty() {
                        track.points.push_back(FieldPoint {
                            tick,
                            value: field.value,
                        });
                    }
                }
            }
        }
    }
}

fn resolve_track(
    track: &FieldTrack,
    render_tick: f64,
    max_sample_age_ticks: u64,
) -> Option<(f32, SampleResolution)> {
    let oldest = track.points.front()?;
    let newest = track.points.back()?;
    let oldest_tick = oldest.tick as f64;
    let newest_tick = newest.tick as f64;
    let max_age = max_sample_age_ticks as f64;

    if render_tick < oldest_tick {
        return None;
    }
    if render_tick > newest_tick {
        if render_tick - newest_tick > max_age {
            return None;
        }
        return Some((newest.value, SampleResolution::Held));
    }
    if newest_tick - render_tick > max_age {
        return None;
    }

    let mut previous: Option<FieldPoint> = None;
    for point in &track.points {
        let point_tick = point.tick as f64;
        if point_tick == render_tick {
            return Some((point.value, SampleResolution::Exact));
        }
        if point_tick > render_tick {
            let prev = previous?;
            let prev_tick = prev.tick as f64;
            return match track.method {
                SampleMethod::Step => Some((prev.value, SampleResolution::Stepped)),
                SampleMethod::Linear => {
                    let span = point_tick - prev_tick;
                    let ratio = (render_tick - prev_tick) / span;
                    let value = f64::from(prev.value)
                        + (f64::from(point.value) - f64::from(prev.value)) * ratio;
                    Some((value as f32, SampleResolution::Interpolated))
                }
            };
        }
        previous = Some(*point);
    }
    Some((newest.value, SampleResolution::Exact))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::views::{ConvertOp, FrozenViews, ReplicationEncoding, ReplicationMode};
    use crate::definition::{DeclarationFile, FieldValue, HostAuthorization, RuleCapabilities};
    use crate::dynamic::DynamicWorld;
    use crate::modding::{preflight_api4, Api4Preflight, ManifestInput};
    use crate::projection::{ObserverFrame, ObserverId, ProjectedState, Projection, SessionId};
    use bevy::ecs::world::World;

    const ENGINE_MANIFEST: &str = include_str!("../../tests/fixtures/incubator/engine/mod.json");
    const ENGINE_IDENTITY: &str =
        include_str!("../../tests/fixtures/incubator/engine/data/identity.jsonc");
    const LAB_MANIFEST: &str = include_str!("../../tests/fixtures/incubator/lab/mod.json");
    const LAB_COMPONENTS: &str =
        include_str!("../../tests/fixtures/incubator/lab/data/components.jsonc");
    const LAB_PROTOTYPES: &str =
        include_str!("../../tests/fixtures/incubator/lab/data/prototypes.jsonc");
    const LAB_RULES: &str = include_str!("../../tests/fixtures/incubator/lab/rules/heat.jsonc");
    const LAB_VIEWS: &str = include_str!("../../tests/fixtures/incubator/lab/views/thermal.jsonc");
    const THERMAL: StableTypeId = StableTypeId::new(7001);

    fn incubator_preflight() -> Api4Preflight {
        preflight_api4(&[
            ManifestInput::trusted_engine("engine/mod.json", ENGINE_MANIFEST),
            ManifestInput::new("lab/mod.json", LAB_MANIFEST),
        ])
        .expect("§5.1 清单预检必须成功")
    }

    fn compiled_incubator() -> crate::definition::CompiledSimulation {
        let preflight = incubator_preflight();
        preflight
            .compile_simulation(
                &[
                    DeclarationFile::new("engine", "data/identity.jsonc", ENGINE_IDENTITY),
                    DeclarationFile::new("lab", "data/components.jsonc", LAB_COMPONENTS),
                    DeclarationFile::new("lab", "data/prototypes.jsonc", LAB_PROTOTYPES),
                ],
                &[DeclarationFile::new("lab", "rules/heat.jsonc", LAB_RULES)],
                &[DeclarationFile::new(
                    "lab",
                    "views/thermal.jsonc",
                    LAB_VIEWS,
                )],
                &HostAuthorization::with_stable_entity_id(),
                &RuleCapabilities::with_core_ops(),
            )
            .expect("温控夹具必须通过唯一装配入口")
    }

    struct Host {
        world: World,
        dynamic: DynamicWorld,
        compiled: crate::definition::CompiledSimulation,
        entity: bevy::ecs::entity::Entity,
        stable: StableEntityId,
    }

    impl Host {
        fn new() -> Self {
            let compiled = compiled_incubator();
            let mut world = World::new();
            let dynamic =
                DynamicWorld::bind(&mut world, compiled.definition()).expect("绑定动态定义");
            let (entity, stable) = dynamic
                .spawn_from_prototype(&mut world, "lab:incubator")
                .expect("生成无空间温控实体");
            Self {
                world,
                dynamic,
                compiled,
                entity,
                stable,
            }
        }

        fn projection(&mut self) -> Projection {
            Projection::from_compiled(&mut self.world, &self.compiled, &self.dynamic)
                .expect("温控投影必须校验通过")
        }

        fn catalog(&self) -> FieldCatalog {
            FieldCatalog::from_views(self.compiled.definition(), self.compiled.views())
                .expect("真实温控视图必须生成目录")
        }

        fn write_field(&mut self, field: u32, value: i32) {
            self.dynamic
                .write_field(
                    &mut self.world,
                    self.entity,
                    THERMAL,
                    FieldId::new(field),
                    FieldValue::I32(value),
                )
                .expect("写入温度字段");
        }

        fn write_temperature(&mut self, value: i32) {
            self.write_field(1, value);
        }

        fn write_setpoint(&mut self, value: i32) {
            self.write_field(2, value);
        }
    }

    struct Client {
        observer: ObserverId,
        session: SessionId,
        state: ProjectedState,
    }

    impl Client {
        fn connect(projection: &mut Projection, raw_observer: u64) -> Self {
            let observer = ObserverId::new(raw_observer);
            let session = projection.connect(observer).expect("建立观察者会话");
            let mut state = ProjectedState::new(observer);
            state.establish_session(session);
            Self {
                observer,
                session,
                state,
            }
        }

        fn refresh(&mut self, projection: &mut Projection, world: &World) -> ObserverFrame {
            let frame = projection
                .refresh_observer(world, self.observer)
                .expect("刷新投影帧");
            self.state.apply_frame(&frame).expect("应用投影帧");
            frame
        }
    }

    fn setup_client(host: &mut Host, projection: &mut Projection, raw: u64, owner: bool) -> Client {
        let mut client = Client::connect(projection, raw);
        assert!(projection.subscribe(client.observer, host.stable));
        if owner {
            assert!(projection.set_owner(host.stable, Some(client.observer)));
        }
        client.refresh(projection, &host.world);
        client
    }

    fn short_id(catalog: &FieldCatalog, alias: &str) -> FieldShortId {
        catalog
            .entries()
            .iter()
            .find(|entry| entry.alias == alias)
            .map(|entry| entry.short_id)
            .unwrap_or_else(|| panic!("目录中缺少 {alias}"))
    }

    fn sample_for<'a>(
        batch: &'a SampleBatch,
        entity: StableEntityId,
        field: FieldShortId,
    ) -> Option<&'a SampledField> {
        batch
            .samples
            .iter()
            .find(|sample| sample.entity == entity && sample.field == field)
    }

    fn close(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() < 1e-5,
            "值 {actual} 应接近 {expected}"
        );
    }

    #[test]
    fn catalog_uses_views_short_ids_versions_and_is_bounded() {
        let host = Host::new();
        let catalog = host.catalog();
        let same = host.catalog();
        assert_eq!(catalog.version(), same.version());
        assert_eq!(catalog.max_fields(), DEFAULT_MAX_CATALOG_FIELDS);
        assert_eq!(catalog.len(), 2);
        assert!(!catalog.is_empty());

        let temperature = catalog
            .entries()
            .iter()
            .find(|entry| entry.alias == "temperature_c")
            .expect("温度字段");
        let setpoint = catalog
            .entries()
            .iter()
            .find(|entry| entry.alias == "setpoint_c")
            .expect("目标温度字段");
        assert_ne!(temperature.short_id, setpoint.short_id);
        assert_ne!(temperature.short_id.get(), 0);
        assert_ne!(setpoint.short_id.get(), 0);
        assert_eq!(
            temperature.short_id,
            catalog
                .short_id("lab:thermal", FieldId::new(1), "temperature_c")
                .unwrap()
        );
        assert_eq!(catalog.entry(temperature.short_id), Some(temperature));
        assert_eq!(temperature.component_type_id, THERMAL);
        assert_eq!(temperature.source_field_id, FieldId::new(1));
        assert_eq!(temperature.source_type, ValueType::I32);
        assert_eq!(temperature.display_type, ViewValueType::F32);
        assert_eq!(temperature.source_unit.as_deref(), Some("milli_celsius"));
        assert_eq!(temperature.audience, Audience::Subscribers);
        assert_eq!(temperature.sample, SampleMethod::Linear);
        assert_eq!(setpoint.audience, Audience::Owner);
        assert_eq!(setpoint.sample, SampleMethod::Step);

        // 目录与原文的转换参数一致：转换只在投影阶段执行一次。
        let view = host.compiled.views().view("lab:thermal").unwrap();
        let presentation = view.presentation.as_ref().unwrap();
        let temperature_view = presentation
            .fields
            .iter()
            .find(|field| field.alias == "temperature_c")
            .unwrap();
        assert_eq!(
            temperature_view.convert,
            ConvertOp::ScaleF32 { factor: 0.001 }
        );
        let replication = view.replication.as_ref().unwrap();
        assert_eq!(replication.mode, ReplicationMode::OnChange);
        assert_eq!(replication.encoding, ReplicationEncoding::Delta);

        let bounded =
            FieldCatalog::from_views_bounded(host.compiled.definition(), host.compiled.views(), 1)
                .unwrap_err();
        assert_eq!(
            bounded,
            FieldCatalogError::TooManyFields { count: 2, limit: 1 }
        );
        assert!(FieldCatalog::from_views_bounded(
            host.compiled.definition(),
            host.compiled.views(),
            2
        )
        .is_ok());
        assert_eq!(FieldShortId::new(0), None);
        assert_eq!(FieldShortId::new(1).map(FieldShortId::get), Some(1));
    }

    #[test]
    fn local_and_remote_projection_share_catalog_and_sample_linear_step_display_values() {
        let mut host = Host::new();
        let catalog = host.catalog();
        let temperature_id = short_id(&catalog, "temperature_c");
        let setpoint_id = short_id(&catalog, "setpoint_c");
        let mut projection = host.projection();
        let mut owner = setup_client(&mut host, &mut projection, 1, true);
        let mut subscriber = setup_client(&mut host, &mut projection, 2, false);

        // 同一定义/视图在本地与远端得到同一目录版本与短 ID。
        let mut local = FieldSampler::new(catalog.clone());
        let mut remote = FieldSampler::new(catalog);
        local.sample_tick(&owner.state, 0).unwrap();
        remote.sample_tick(&subscriber.state, 0).unwrap();

        let owner_zero = local.sample_at(0.0).unwrap();
        let remote_zero = remote.sample_at(0.0).unwrap();
        assert_eq!(owner_zero.catalog_version, remote_zero.catalog_version);
        assert_eq!(owner_zero.samples.len(), 2);
        assert_eq!(remote_zero.samples.len(), 1);
        let owner_temp = sample_for(&owner_zero, host.stable, temperature_id).unwrap();
        let owner_setpoint = sample_for(&owner_zero, host.stable, setpoint_id).unwrap();
        let remote_temp = sample_for(&remote_zero, host.stable, temperature_id).unwrap();
        close(owner_temp.value, 20.0);
        close(owner_setpoint.value, 20.5);
        close(remote_temp.value, 20.0);
        assert_eq!(owner_temp.resolution, SampleResolution::Exact);
        assert!(sample_for(&remote_zero, host.stable, setpoint_id).is_none());

        // 固定步 1：当前温度 20.25 °C，目标温度 21.0 °C。投影值已换算，
        // 采样历史直接使用它，不再次乘 0.001。
        host.write_temperature(20_250);
        host.write_setpoint(21_000);
        owner.refresh(&mut projection, &host.world);
        subscriber.refresh(&mut projection, &host.world);
        local.sample_tick(&owner.state, 1).unwrap();
        remote.sample_tick(&subscriber.state, 1).unwrap();
        assert_eq!(local.last_tick(), Some(1));
        assert_eq!(remote.last_tick(), Some(1));

        let owner_mid = local.sample_at(0.5).unwrap();
        assert_eq!(owner_mid.samples.len(), 2);
        let temp_mid = sample_for(&owner_mid, host.stable, temperature_id).unwrap();
        close(temp_mid.value, 20.125);
        assert_eq!(temp_mid.resolution, SampleResolution::Interpolated);
        let setpoint_mid = sample_for(&owner_mid, host.stable, setpoint_id).unwrap();
        close(setpoint_mid.value, 20.5);
        assert_eq!(setpoint_mid.resolution, SampleResolution::Stepped);

        let remote_mid = remote.sample_at(0.5).unwrap();
        let remote_temp_mid = sample_for(&remote_mid, host.stable, temperature_id).unwrap();
        close(remote_temp_mid.value, 20.125);
        assert_eq!(remote_temp_mid.resolution, SampleResolution::Interpolated);
        assert!(sample_for(&remote_mid, host.stable, setpoint_id).is_none());

        // 数值没有 0.02 之类的二次缩放。
        assert!((temp_mid.value - 20.125).abs() < 1e-5);
    }

    #[test]
    fn revocation_removal_disconnect_and_reconnect_clear_old_history_immediately() {
        let mut host = Host::new();
        let catalog = host.catalog();
        let temperature_id = short_id(&catalog, "temperature_c");
        let setpoint_id = short_id(&catalog, "setpoint_c");
        let entity = host.stable;
        let mut projection = host.projection();
        let mut alice = setup_client(&mut host, &mut projection, 10, true);
        let bob = Client::connect(&mut projection, 11);
        assert!(projection.subscribe(bob.observer, entity));

        let mut sampler = FieldSampler::new(catalog);
        sampler.sample_tick(&alice.state, 0).unwrap();
        host.write_temperature(20_250);
        alice.refresh(&mut projection, &host.world);
        sampler.sample_tick(&alice.state, 1).unwrap();
        assert_eq!(sampler.history_len(entity, temperature_id), 2);
        assert_eq!(sampler.history_len(entity, setpoint_id), 2);

        // 所有权转移：代次变化且 owner 字段被撤权，旧历史必须立即失效。
        assert!(projection.set_owner(entity, Some(bob.observer)));
        let revoked_frame = alice.refresh(&mut projection, &host.world);
        assert!(!revoked_frame.updates.is_empty());
        assert_eq!(sampler.history_len(entity, setpoint_id), 2);
        // 渲染路径同时同步授权：即使没有新固定步也立即清理。
        let after_revoke = sampler.sample_at_state(&alice.state, 0.0).unwrap();
        assert_eq!(sampler.history_len(entity, setpoint_id), 0);
        // 新代次在最近 tick 种下当前值；旧 tick 0 的历史不再存在。
        assert_eq!(sampler.history_len(entity, temperature_id), 1);
        assert!(sample_for(&after_revoke, entity, temperature_id).is_none());
        assert!(after_revoke
            .expired
            .iter()
            .any(|field| field.entity == entity && field.field == temperature_id));
        let at_revoke_tick = sampler.sample_at(1.0).unwrap();
        let current = sample_for(&at_revoke_tick, entity, temperature_id).unwrap();
        close(current.value, 20.25);
        assert!(sample_for(&at_revoke_tick, entity, setpoint_id).is_none());

        // 断线：即使没有新固定步，reconcile 也立即清空全部记录。
        projection.disconnect(alice.observer);
        alice.state.disconnect();
        sampler.reconcile(&alice.state).unwrap();
        assert_eq!(sampler.tracked_entity_count(), 0);
        assert_eq!(sampler.history_len(entity, temperature_id), 0);
        assert_eq!(sampler.session(), None);
        let disconnected = sampler.sample_at(1.0).unwrap();
        assert!(disconnected.samples.is_empty());
        assert!(disconnected.expired.is_empty());

        // 重连是新会话：旧样本不会与新会话插值。
        let old_session = alice.session;
        let new_session = projection.connect(alice.observer).unwrap();
        assert_ne!(new_session, old_session);
        alice.session = new_session;
        alice.state.establish_session(new_session);
        assert!(projection.subscribe(alice.observer, entity));
        // 重连不继承所有权，只可见 subscribers 字段。
        alice.refresh(&mut projection, &host.world);
        sampler.sample_tick(&alice.state, 0).unwrap();
        assert_eq!(sampler.session(), Some(new_session));
        assert_eq!(sampler.history_len(entity, temperature_id), 1);
        assert_eq!(sampler.history_len(entity, setpoint_id), 0);
        let reconnected = sampler.sample_at(0.0).unwrap();
        close(
            sample_for(&reconnected, entity, temperature_id)
                .unwrap()
                .value,
            20.25,
        );

        // 实体移除：投影状态移除实体后，下一次同步/采样立即删除其历史。
        host.world.despawn(host.entity);
        let removed = projection
            .refresh_observer(&host.world, alice.observer)
            .unwrap();
        alice.state.apply_frame(&removed).unwrap();
        assert!(alice.state.entity(entity).is_none());
        sampler.reconcile(&alice.state).unwrap();
        assert_eq!(sampler.tracked_entity_count(), 0);
        assert_eq!(sampler.history_len(entity, temperature_id), 0);
        let removed_batch = sampler.sample_at(0.0).unwrap();
        assert!(removed_batch.samples.is_empty());
        assert!(removed_batch.expired.is_empty());
    }

    #[test]
    fn zero_and_multi_fixed_steps_low_fps_jumps_resets_and_expiry_are_explicit() {
        let mut host = Host::new();
        let catalog = host.catalog();
        let temperature_id = short_id(&catalog, "temperature_c");
        let setpoint_id = short_id(&catalog, "setpoint_c");
        let entity = host.stable;
        let mut projection = host.projection();
        let mut owner = setup_client(&mut host, &mut projection, 20, true);
        let config = FieldSampleConfig {
            history_capacity: 3,
            max_tracked_entities: 8,
            max_sample_age_ticks: 3,
        };
        assert_eq!(
            FieldSampler::with_config(
                catalog.clone(),
                FieldSampleConfig {
                    history_capacity: 0,
                    ..config
                }
            )
            .unwrap_err(),
            FieldSampleError::InvalidConfig {
                field: "history_capacity"
            }
        );
        let mut sampler = FieldSampler::with_config(catalog, config).unwrap();

        // 一个固定步接一个固定步：批量采集 0/1/2，多固定步不会被渲染帧吞并。
        sampler.sample_tick(&owner.state, 0).unwrap();
        host.write_temperature(20_250);
        owner.refresh(&mut projection, &host.world);
        sampler.sample_tick(&owner.state, 1).unwrap();
        host.write_temperature(20_500);
        owner.refresh(&mut projection, &host.world);
        sampler.sample_tick(&owner.state, 2).unwrap();
        assert_eq!(sampler.history_len(entity, temperature_id), 3);

        let multi = sampler.sample_at(1.5).unwrap();
        let temp = sample_for(&multi, entity, temperature_id).unwrap();
        close(temp.value, 20.375);
        assert_eq!(temp.resolution, SampleResolution::Interpolated);
        let setpoint = sample_for(&multi, entity, setpoint_id).unwrap();
        close(setpoint.value, 20.5);
        assert_eq!(setpoint.resolution, SampleResolution::Stepped);

        // 零固定步渲染帧可反复采样已有区间，不产生新点也不改变结果。
        let before = sampler.sample_at(1.5).unwrap();
        let again = sampler.sample_at(1.5).unwrap();
        assert_eq!(before, again);
        assert_eq!(sampler.history_len(entity, temperature_id), 3);
        // 同一 tick 再次采样只刷新，不追加重复样本。
        sampler.sample_tick(&owner.state, 2).unwrap();
        assert_eq!(sampler.history_len(entity, temperature_id), 3);

        // 低帧率/落后时刻：超出最新样本但仍在年龄窗内，保持最新值且不外推。
        let low_fps = sampler.sample_at(2.8).unwrap();
        let held = sample_for(&low_fps, entity, temperature_id).unwrap();
        close(held.value, 20.5);
        assert_eq!(held.resolution, SampleResolution::Held);

        // 时间窗与容量都有界：tick 3 后保留 1/2/3（最旧 0 因年龄移除）。
        sampler.sample_tick(&owner.state, 3).unwrap();
        assert_eq!(sampler.history_len(entity, temperature_id), 3);
        let at_three = sampler.sample_at(3.0).unwrap();
        assert_eq!(at_three.samples.len(), 2);

        // 样本过期：窗口外或早于最旧样本时不产出值。
        let too_late = sampler.sample_at(6.0 + 0.01).unwrap();
        assert!(too_late.samples.is_empty());
        assert_eq!(too_late.expired.len(), 2);
        let too_early = sampler.sample_at(0.5).unwrap();
        assert!(too_early.samples.is_empty());
        assert_eq!(too_early.expired.len(), 2);

        // 稀疏 tick 跳跃（3 -> 10）：旧样本全部过期，不跨断档插值。
        sampler.sample_tick(&owner.state, 10).unwrap();
        assert_eq!(sampler.history_len(entity, temperature_id), 1);
        let across_gap = sampler.sample_at(6.5).unwrap();
        assert!(across_gap.samples.is_empty());
        assert_eq!(across_gap.expired.len(), 2);

        // 倒序 tick 被拒绝，历史不新增。
        assert_eq!(
            sampler.sample_tick(&owner.state, 9).unwrap_err(),
            FieldSampleError::StaleTick {
                latest: 10,
                incoming: 9
            }
        );
        assert_eq!(sampler.history_len(entity, temperature_id), 1);

        // 显式重置切断跳跃：旧段不可见，且允许从新时间线重新开始。
        sampler.reset();
        assert_eq!(sampler.tracked_entity_count(), 0);
        assert_eq!(sampler.last_tick(), None);
        host.write_temperature(21_000);
        owner.refresh(&mut projection, &host.world);
        sampler.sample_tick(&owner.state, 0).unwrap();
        let restarted = sampler.sample_at(0.0).unwrap();
        close(
            sample_for(&restarted, entity, temperature_id)
                .unwrap()
                .value,
            21.0,
        );
        assert!(sampler.sample_at(0.5).unwrap().expired.is_empty());

        // 单实体重置只切断该实体，下一次采样前旧历史不会继续显示。
        sampler.reset_entity(entity);
        assert_eq!(sampler.history_len(entity, temperature_id), 0);
        assert!(sampler.sample_at(0.0).unwrap().samples.is_empty());
        assert_eq!(
            sampler.sample_at(f64::NAN).unwrap_err(),
            FieldSampleError::InvalidRenderTick
        );
    }

    #[test]
    fn frozen_views_catalog_bounds_and_config_limits_are_enforced() {
        let host = Host::new();
        let catalog = host.catalog();
        // 通过公共 FrozenViews API 确认本模块读取的是真实冻结目录。
        let view = host.compiled.views().view("lab:thermal").unwrap();
        assert_eq!(view.component, "lab:thermal");
        assert!(host.compiled.views().view("lab:heater").is_none());

        // 目录只包含 presentation 字段，不把复制字段误当成表现目录项。
        assert!(catalog
            .entries()
            .iter()
            .all(|entry| entry.alias == "temperature_c" || entry.alias == "setpoint_c"));
        // 空视图产生空目录但仍带确定性版本。
        let empty =
            FieldCatalog::from_views(host.compiled.definition(), &FrozenViews::default()).unwrap();
        assert!(empty.is_empty());
        assert_eq!(empty.len(), 0);
        assert_eq!(empty.entries().len(), 0);

        let config = FieldSampleConfig::default();
        assert_eq!(
            FieldSampler::with_config(
                catalog.clone(),
                FieldSampleConfig {
                    max_tracked_entities: 0,
                    ..config
                }
            )
            .unwrap_err(),
            FieldSampleError::InvalidConfig {
                field: "max_tracked_entities"
            }
        );
        assert_eq!(
            FieldSampler::with_config(
                catalog,
                FieldSampleConfig {
                    max_sample_age_ticks: 0,
                    ..config
                }
            )
            .unwrap_err(),
            FieldSampleError::InvalidConfig {
                field: "max_sample_age_ticks"
            }
        );
    }
}
