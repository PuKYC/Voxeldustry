//! §13.3 / §14.3 有界、确定性的快照比较与兼容性结论。
//!
//! 本模块只消费已校验的 [`GlobalSnapshot`]、只读检查结果和 [`CompiledSimulation`]
//! 的真实规范身份、已编译规则、冻结视图以及表现字段目录 / wire 协议版本。
//! 比较按规范次序进行（tick、定步频率、稳定 ID 发号器、定义身份、模块、主体、
//! 组件、字段、规则计时、规则进入状态），不依赖调用方插入顺序，也不包含任何
//! 渲染、缓存、连接统计或物理布局字段。
//!
//! 输出只保存稳定 ID、版本和字段/负载的确定性指纹与长度，不保存或打印原始
//! 字段负载、模块负载或定义字节。缺失的对端 wire 协议版本、对端编译模拟、
//! 固定步长或表现目录会使对应结论为 [`CompatibilityStatus::Unknown`]，绝不会被
//! 推定成兼容。网络结论只覆盖 wire 协议版本、对端 `CompiledSimulation` 的定义/规则
//! 规范身份、冻结视图与固定步长三项比对，不包含运输层其他插件（授权/AOI、
//! Replicon 插件安装顺序与认证方法、旧 CoreNet/RuleRoom 混用、传输实现等）。
//! `read_only` 只表示当前格式可在不写入槽位的前提下解码并检查；它不替代完整
//! 权威恢复校验。

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::Duration;

use crate::definition::{CompiledSimulation, FieldId, ValueType};
use crate::identity::StableEntityId;
use crate::ids::StableTypeId;
use crate::presentation::{FieldCatalog, FieldCatalogEntry};
use crate::projection::WIRE_PROTOCOL_VERSION;
use crate::sim::DEFAULT_FIXED_HZ;

use super::backup::snapshot_digest;
use super::inspection::{
    inspect_snapshot, FieldKind, InspectionExpectations, InspectionIssue, InspectionReport,
};
use super::{
    ComponentSnapshot, EntitySnapshot, FieldSnapshot, FieldValue, GlobalSnapshot, ModuleSnapshot,
    RuleEntered, RuleTimer, SnapshotError,
};

/// 比较报告中最多保留的分歧条目数。
pub const MAX_RECORDED_DIVERGENCES: usize = 64;
/// 单个兼容性结论中最多保留的阻断原因数。
pub const MAX_COMPATIBILITY_BLOCKERS: usize = 32;
/// 表现目录比较中最多保留的差异条目数。
pub const MAX_PRESENTATION_DIFFERENCES: usize = 16;

/// 快照间首个（或前若干个）分歧的类别。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SnapshotDivergenceKind {
    Tick {
        expected: u64,
        actual: u64,
    },
    FixedHz {
        expected: u32,
        actual: u32,
    },
    NextEntityId {
        expected: u64,
        actual: u64,
    },
    Definition {
        expected_len: usize,
        actual_len: usize,
    },
    ModuleAdded {
        version: u32,
        payload_len: usize,
    },
    ModuleRemoved {
        version: u32,
        payload_len: usize,
    },
    ModuleVersion {
        expected: u32,
        actual: u32,
    },
    ModuleContent {
        expected_len: usize,
        actual_len: usize,
    },
    EntityAdded,
    EntityRemoved,
    ComponentAdded {
        version: u32,
    },
    ComponentRemoved {
        version: u32,
    },
    ComponentVersion {
        expected: u32,
        actual: u32,
    },
    FieldAdded {
        kind: FieldKind,
        payload_len: usize,
    },
    FieldRemoved {
        kind: FieldKind,
        payload_len: usize,
    },
    FieldChanged {
        expected_kind: FieldKind,
        actual_kind: FieldKind,
        expected_len: usize,
        actual_len: usize,
    },
    RuleTimerAdded {
        remaining_ticks: u32,
    },
    RuleTimerRemoved {
        remaining_ticks: u32,
    },
    RuleTimerChanged {
        expected_remaining: u32,
        actual_remaining: u32,
    },
    RuleEnteredAdded,
    RuleEnteredRemoved,
}

impl fmt::Display for SnapshotDivergenceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tick { expected, actual } => write!(f, "tick 不同：{expected} -> {actual}"),
            Self::FixedHz { expected, actual } => {
                write!(f, "fixed_hz 不同：{expected} -> {actual}")
            }
            Self::NextEntityId { expected, actual } => {
                write!(f, "下一个稳定实体 ID 不同：{expected} -> {actual}")
            }
            Self::Definition {
                expected_len,
                actual_len,
            } => write!(
                f,
                "定义身份字节不同：长度 {expected_len} -> {actual_len}"
            ),
            Self::ModuleAdded {
                version,
                payload_len,
            } => write!(f, "新增模块（版本 {version}，负载 {payload_len} 字节）"),
            Self::ModuleRemoved {
                version,
                payload_len,
            } => write!(f, "缺少模块（版本 {version}，负载 {payload_len} 字节）"),
            Self::ModuleVersion { expected, actual } => {
                write!(f, "模块版本不同：{expected} -> {actual}")
            }
            Self::ModuleContent {
                expected_len,
                actual_len,
            } => write!(
                f,
                "模块内容不同：负载长度 {expected_len} -> {actual_len}"
            ),
            Self::EntityAdded => write!(f, "新增主体"),
            Self::EntityRemoved => write!(f, "缺少主体"),
            Self::ComponentAdded { version } => write!(f, "新增组件（版本 {version}）"),
            Self::ComponentRemoved { version } => write!(f, "缺少组件（版本 {version}）"),
            Self::ComponentVersion { expected, actual } => {
                write!(f, "组件版本不同：{expected} -> {actual}")
            }
            Self::FieldAdded { kind, payload_len } => write!(
                f,
                "新增字段（类型标签 {}，负载 {payload_len} 字节）",
                kind.tag()
            ),
            Self::FieldRemoved { kind, payload_len } => write!(
                f,
                "缺少字段（类型标签 {}，负载 {payload_len} 字节）",
                kind.tag()
            ),
            Self::FieldChanged {
                expected_kind,
                actual_kind,
                expected_len,
                actual_len,
            } => write!(
                f,
                "字段值不同：期望标签 {} / 负载 {expected_len} 字节，实际标签 {} / 负载 {actual_len} 字节",
                expected_kind.tag(),
                actual_kind.tag()
            ),
            Self::RuleTimerAdded { remaining_ticks } => {
                write!(f, "新增规则计时（剩余 {remaining_ticks} 步）")
            }
            Self::RuleTimerRemoved { remaining_ticks } => {
                write!(f, "缺少规则计时（剩余 {remaining_ticks} 步）")
            }
            Self::RuleTimerChanged {
                expected_remaining,
                actual_remaining,
            } => write!(
                f,
                "规则计时不同：{expected_remaining} -> {actual_remaining} 步"
            ),
            Self::RuleEnteredAdded => write!(f, "新增规则进入状态"),
            Self::RuleEnteredRemoved => write!(f, "缺少规则进入状态"),
        }
    }
}

/// 一处有界的快照分歧诊断；不包含原始字段或负载内容。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotDivergence {
    /// 候选/实际快照的 tick；tick 本身分歧时记录实际 tick。
    pub tick: u64,
    /// 分歧主体（若属于主体、组件、字段、规则计时或进入状态）。
    pub subject: Option<StableEntityId>,
    /// 分歧组件稳定类型 ID。
    pub component: Option<StableTypeId>,
    /// 分歧字段稳定 ID。
    pub field: Option<FieldId>,
    /// 分歧规则名（规则计时或进入状态）。
    pub rule: Option<String>,
    /// 分歧模块 ID。
    pub module: Option<String>,
    /// 期望侧逻辑项指纹（与 [`snapshot_digest`] 同一算法，不用于安全认证）。
    pub expected_fingerprint: Option<u64>,
    /// 实际侧逻辑项指纹。
    pub actual_fingerprint: Option<u64>,
    /// 分歧类别与安全元数据。
    pub kind: SnapshotDivergenceKind,
}

impl fmt::Display for SnapshotDivergence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "tick={} {}", self.tick, self.kind)?;
        if let Some(subject) = self.subject {
            write!(f, " 主体={}", subject.0)?;
        }
        if let Some(component) = self.component {
            write!(f, " 组件={}", component.get())?;
        }
        if let Some(field) = self.field {
            write!(f, " 字段={}", field.get())?;
        }
        if let Some(rule) = &self.rule {
            write!(f, " 规则={rule}")?;
        }
        if let Some(module) = &self.module {
            write!(f, " 模块={module}")?;
        }
        if let Some(expected) = self.expected_fingerprint {
            write!(f, " 期望指纹={expected:016x}")?;
        }
        if let Some(actual) = self.actual_fingerprint {
            write!(f, " 实际指纹={actual:016x}")?;
        }
        Ok(())
    }
}

/// 两个快照的确定性有界比较结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotComparisonReport {
    pub expected_tick: u64,
    pub actual_tick: u64,
    /// 最多 [`MAX_RECORDED_DIVERGENCES`] 条；按固定规范顺序记录，首项即首处分歧。
    pub divergences: Vec<SnapshotDivergence>,
    /// 是否还有未记录的后续分歧。
    pub truncated: bool,
}

impl SnapshotComparisonReport {
    /// 两份快照逻辑值完全一致。
    #[must_use]
    pub fn identical(&self) -> bool {
        self.divergences.is_empty() && !self.truncated
    }

    /// 首个分歧诊断。
    #[must_use]
    pub fn first_divergence(&self) -> Option<&SnapshotDivergence> {
        self.divergences.first()
    }
}

impl fmt::Display for SnapshotComparisonReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.identical() {
            return write!(f, "快照比较: 一致（tick={}）", self.actual_tick);
        }
        writeln!(
            f,
            "快照比较: 不一致（期望 tick={}，实际 tick={}，已记录 {} 条，截断={}）",
            self.expected_tick,
            self.actual_tick,
            self.divergences.len(),
            self.truncated
        )?;
        for (index, divergence) in self.divergences.iter().enumerate() {
            let marker = if index == 0 {
                "首处分歧"
            } else {
                "后续分歧"
            };
            writeln!(f, "  {marker} #{}: {divergence}", index + 1)?;
        }
        Ok(())
    }
}

struct DivergenceCollector {
    divergences: Vec<SnapshotDivergence>,
    truncated: bool,
}

impl DivergenceCollector {
    fn new() -> Self {
        Self {
            divergences: Vec::new(),
            truncated: false,
        }
    }

    fn push(&mut self, divergence: SnapshotDivergence) -> bool {
        if self.divergences.len() == MAX_RECORDED_DIVERGENCES {
            self.truncated = true;
            return false;
        }
        self.divergences.push(divergence);
        true
    }
}

fn divergence(tick: u64, kind: SnapshotDivergenceKind) -> SnapshotDivergence {
    SnapshotDivergence {
        tick,
        subject: None,
        component: None,
        field: None,
        rule: None,
        module: None,
        expected_fingerprint: None,
        actual_fingerprint: None,
        kind,
    }
}

fn field_payload_len(value: &FieldValue) -> usize {
    match value {
        FieldValue::I32(_) => 4,
        FieldValue::Bool(_) => 1,
        FieldValue::Raw { payload, .. } => payload.len(),
    }
}

fn field_value_fingerprint(value: &FieldValue) -> u64 {
    match value {
        FieldValue::I32(raw) => {
            let mut bytes = Vec::with_capacity(5);
            bytes.push(0);
            bytes.extend_from_slice(&raw.to_le_bytes());
            snapshot_digest(&bytes)
        }
        FieldValue::Bool(raw) => snapshot_digest(&[1, u8::from(*raw)]),
        FieldValue::Raw { tag, payload } => {
            let mut bytes = Vec::with_capacity(2 + payload.len());
            bytes.push(*tag);
            bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            bytes.extend_from_slice(payload);
            snapshot_digest(&bytes)
        }
    }
}

fn timer_fingerprint(timer: &RuleTimer) -> u64 {
    let mut bytes = Vec::with_capacity(16 + timer.rule.len());
    bytes.extend_from_slice(&timer.entity.0.to_le_bytes());
    bytes.extend_from_slice(&(timer.rule.len() as u32).to_le_bytes());
    bytes.extend_from_slice(timer.rule.as_bytes());
    bytes.extend_from_slice(&timer.remaining_ticks.to_le_bytes());
    snapshot_digest(&bytes)
}

fn entered_fingerprint(entered: &RuleEntered) -> u64 {
    let mut bytes = Vec::with_capacity(12 + entered.rule.len());
    bytes.extend_from_slice(&entered.entity.0.to_le_bytes());
    bytes.extend_from_slice(&(entered.rule.len() as u32).to_le_bytes());
    bytes.extend_from_slice(entered.rule.as_bytes());
    snapshot_digest(&bytes)
}

/// 确定性比较两个已校验快照；任一快照无效或超预算时返回错误。
///
/// 比较只读且无副作用；结果不依赖 `modules`/`entities`/`components`/`fields`/
/// 规则状态在输入 `Vec` 中的排列顺序，最多记录 [`MAX_RECORDED_DIVERGENCES`] 条分歧。
pub fn compare_snapshots(
    expected: &GlobalSnapshot,
    actual: &GlobalSnapshot,
) -> Result<SnapshotComparisonReport, SnapshotError> {
    expected.validate()?;
    actual.validate()?;

    let mut collector = DivergenceCollector::new();
    let tick = actual.tick;

    if expected.tick != actual.tick {
        if !collector.push(divergence(
            tick,
            SnapshotDivergenceKind::Tick {
                expected: expected.tick,
                actual: actual.tick,
            },
        )) {
            return Ok(finish_comparison(expected, actual, collector));
        }
    }
    if expected.fixed_hz != actual.fixed_hz {
        if !collector.push(divergence(
            tick,
            SnapshotDivergenceKind::FixedHz {
                expected: expected.fixed_hz,
                actual: actual.fixed_hz,
            },
        )) {
            return Ok(finish_comparison(expected, actual, collector));
        }
    }
    if expected.next_entity_id != actual.next_entity_id {
        if !collector.push(divergence(
            tick,
            SnapshotDivergenceKind::NextEntityId {
                expected: expected.next_entity_id,
                actual: actual.next_entity_id,
            },
        )) {
            return Ok(finish_comparison(expected, actual, collector));
        }
    }
    if expected.definition != actual.definition {
        let mut item = divergence(
            tick,
            SnapshotDivergenceKind::Definition {
                expected_len: expected.definition.len(),
                actual_len: actual.definition.len(),
            },
        );
        item.expected_fingerprint = Some(snapshot_digest(&expected.definition));
        item.actual_fingerprint = Some(snapshot_digest(&actual.definition));
        if !collector.push(item) {
            return Ok(finish_comparison(expected, actual, collector));
        }
    }

    let expected_modules: BTreeMap<&str, &ModuleSnapshot> = expected
        .modules
        .iter()
        .map(|module| (module.id.as_str(), module))
        .collect();
    let actual_modules: BTreeMap<&str, &ModuleSnapshot> = actual
        .modules
        .iter()
        .map(|module| (module.id.as_str(), module))
        .collect();
    let module_ids: BTreeSet<&str> = expected_modules
        .keys()
        .chain(actual_modules.keys())
        .copied()
        .collect();
    for id in module_ids {
        match (expected_modules.get(id), actual_modules.get(id)) {
            (Some(expected_module), None) => {
                let mut item = divergence(
                    tick,
                    SnapshotDivergenceKind::ModuleRemoved {
                        version: expected_module.version,
                        payload_len: expected_module.payload.len(),
                    },
                );
                item.module = Some(expected_module.id.clone());
                item.expected_fingerprint = Some(snapshot_digest(&expected_module.payload));
                if !collector.push(item) {
                    return Ok(finish_comparison(expected, actual, collector));
                }
            }
            (None, Some(actual_module)) => {
                let mut item = divergence(
                    tick,
                    SnapshotDivergenceKind::ModuleAdded {
                        version: actual_module.version,
                        payload_len: actual_module.payload.len(),
                    },
                );
                item.module = Some(actual_module.id.clone());
                item.actual_fingerprint = Some(snapshot_digest(&actual_module.payload));
                if !collector.push(item) {
                    return Ok(finish_comparison(expected, actual, collector));
                }
            }
            (Some(expected_module), Some(actual_module)) => {
                if expected_module.version != actual_module.version {
                    let mut item = divergence(
                        tick,
                        SnapshotDivergenceKind::ModuleVersion {
                            expected: expected_module.version,
                            actual: actual_module.version,
                        },
                    );
                    item.module = Some(expected_module.id.clone());
                    if !collector.push(item) {
                        return Ok(finish_comparison(expected, actual, collector));
                    }
                }
                if expected_module.payload != actual_module.payload {
                    let mut item = divergence(
                        tick,
                        SnapshotDivergenceKind::ModuleContent {
                            expected_len: expected_module.payload.len(),
                            actual_len: actual_module.payload.len(),
                        },
                    );
                    item.module = Some(expected_module.id.clone());
                    item.expected_fingerprint = Some(snapshot_digest(&expected_module.payload));
                    item.actual_fingerprint = Some(snapshot_digest(&actual_module.payload));
                    if !collector.push(item) {
                        return Ok(finish_comparison(expected, actual, collector));
                    }
                }
            }
            (None, None) => {}
        }
    }

    let expected_entities: BTreeMap<u64, &EntitySnapshot> = expected
        .entities
        .iter()
        .map(|entity| (entity.id.0, entity))
        .collect();
    let actual_entities: BTreeMap<u64, &EntitySnapshot> = actual
        .entities
        .iter()
        .map(|entity| (entity.id.0, entity))
        .collect();
    let entity_ids: BTreeSet<u64> = expected_entities
        .keys()
        .chain(actual_entities.keys())
        .copied()
        .collect();
    'entities: for id in entity_ids {
        let subject = Some(StableEntityId(id));
        match (expected_entities.get(&id), actual_entities.get(&id)) {
            (Some(_), None) => {
                let mut item = divergence(tick, SnapshotDivergenceKind::EntityRemoved);
                item.subject = subject;
                if !collector.push(item) {
                    break 'entities;
                }
                continue;
            }
            (None, Some(_)) => {
                let mut item = divergence(tick, SnapshotDivergenceKind::EntityAdded);
                item.subject = subject;
                if !collector.push(item) {
                    break 'entities;
                }
                continue;
            }
            (Some(expected_entity), Some(actual_entity)) => {
                let expected_components: BTreeMap<u32, &ComponentSnapshot> = expected_entity
                    .components
                    .iter()
                    .map(|component| (component.type_id.get(), component))
                    .collect();
                let actual_components: BTreeMap<u32, &ComponentSnapshot> = actual_entity
                    .components
                    .iter()
                    .map(|component| (component.type_id.get(), component))
                    .collect();
                let component_ids: BTreeSet<u32> = expected_components
                    .keys()
                    .chain(actual_components.keys())
                    .copied()
                    .collect();
                for component_id in component_ids {
                    let component = Some(StableTypeId::new(component_id));
                    match (
                        expected_components.get(&component_id),
                        actual_components.get(&component_id),
                    ) {
                        (Some(expected_component), None) => {
                            let mut item = divergence(
                                tick,
                                SnapshotDivergenceKind::ComponentRemoved {
                                    version: expected_component.version,
                                },
                            );
                            item.subject = subject;
                            item.component = component;
                            if !collector.push(item) {
                                break 'entities;
                            }
                        }
                        (None, Some(actual_component)) => {
                            let mut item = divergence(
                                tick,
                                SnapshotDivergenceKind::ComponentAdded {
                                    version: actual_component.version,
                                },
                            );
                            item.subject = subject;
                            item.component = component;
                            if !collector.push(item) {
                                break 'entities;
                            }
                        }
                        (Some(expected_component), Some(actual_component)) => {
                            if expected_component.version != actual_component.version {
                                let mut item = divergence(
                                    tick,
                                    SnapshotDivergenceKind::ComponentVersion {
                                        expected: expected_component.version,
                                        actual: actual_component.version,
                                    },
                                );
                                item.subject = subject;
                                item.component = component;
                                if !collector.push(item) {
                                    break 'entities;
                                }
                            }
                            let expected_fields: BTreeMap<u32, &FieldSnapshot> = expected_component
                                .fields
                                .iter()
                                .map(|field| (field.field_id.get(), field))
                                .collect();
                            let actual_fields: BTreeMap<u32, &FieldSnapshot> = actual_component
                                .fields
                                .iter()
                                .map(|field| (field.field_id.get(), field))
                                .collect();
                            let field_ids: BTreeSet<u32> = expected_fields
                                .keys()
                                .chain(actual_fields.keys())
                                .copied()
                                .collect();
                            for field_id in field_ids {
                                let field = Some(FieldId::new(field_id));
                                match (expected_fields.get(&field_id), actual_fields.get(&field_id))
                                {
                                    (Some(expected_field), None) => {
                                        let kind = FieldKind::from_value(&expected_field.value);
                                        let mut item = divergence(
                                            tick,
                                            SnapshotDivergenceKind::FieldRemoved {
                                                kind,
                                                payload_len: field_payload_len(
                                                    &expected_field.value,
                                                ),
                                            },
                                        );
                                        item.subject = subject;
                                        item.component = component;
                                        item.field = field;
                                        item.expected_fingerprint =
                                            Some(field_value_fingerprint(&expected_field.value));
                                        if !collector.push(item) {
                                            break 'entities;
                                        }
                                    }
                                    (None, Some(actual_field)) => {
                                        let kind = FieldKind::from_value(&actual_field.value);
                                        let mut item = divergence(
                                            tick,
                                            SnapshotDivergenceKind::FieldAdded {
                                                kind,
                                                payload_len: field_payload_len(&actual_field.value),
                                            },
                                        );
                                        item.subject = subject;
                                        item.component = component;
                                        item.field = field;
                                        item.actual_fingerprint =
                                            Some(field_value_fingerprint(&actual_field.value));
                                        if !collector.push(item) {
                                            break 'entities;
                                        }
                                    }
                                    (Some(expected_field), Some(actual_field)) => {
                                        if expected_field.value != actual_field.value {
                                            let mut item = divergence(
                                                tick,
                                                SnapshotDivergenceKind::FieldChanged {
                                                    expected_kind: FieldKind::from_value(
                                                        &expected_field.value,
                                                    ),
                                                    actual_kind: FieldKind::from_value(
                                                        &actual_field.value,
                                                    ),
                                                    expected_len: field_payload_len(
                                                        &expected_field.value,
                                                    ),
                                                    actual_len: field_payload_len(
                                                        &actual_field.value,
                                                    ),
                                                },
                                            );
                                            item.subject = subject;
                                            item.component = component;
                                            item.field = field;
                                            item.expected_fingerprint = Some(
                                                field_value_fingerprint(&expected_field.value),
                                            );
                                            item.actual_fingerprint =
                                                Some(field_value_fingerprint(&actual_field.value));
                                            if !collector.push(item) {
                                                break 'entities;
                                            }
                                        }
                                    }
                                    (None, None) => {}
                                }
                            }
                        }
                        (None, None) => {}
                    }
                }
            }
            (None, None) => {}
        }
    }
    if collector.truncated {
        return Ok(finish_comparison(expected, actual, collector));
    }

    let expected_timers: BTreeMap<(u64, &str), &RuleTimer> = expected
        .rule_timers
        .iter()
        .map(|timer| ((timer.entity.0, timer.rule.as_str()), timer))
        .collect();
    let actual_timers: BTreeMap<(u64, &str), &RuleTimer> = actual
        .rule_timers
        .iter()
        .map(|timer| ((timer.entity.0, timer.rule.as_str()), timer))
        .collect();
    let timer_keys: BTreeSet<(u64, &str)> = expected_timers
        .keys()
        .chain(actual_timers.keys())
        .copied()
        .collect();
    for key in timer_keys {
        match (expected_timers.get(&key), actual_timers.get(&key)) {
            (Some(expected_timer), None) => {
                let mut item = divergence(
                    tick,
                    SnapshotDivergenceKind::RuleTimerRemoved {
                        remaining_ticks: expected_timer.remaining_ticks,
                    },
                );
                item.subject = Some(expected_timer.entity);
                item.rule = Some(expected_timer.rule.clone());
                item.expected_fingerprint = Some(timer_fingerprint(expected_timer));
                if !collector.push(item) {
                    return Ok(finish_comparison(expected, actual, collector));
                }
            }
            (None, Some(actual_timer)) => {
                let mut item = divergence(
                    tick,
                    SnapshotDivergenceKind::RuleTimerAdded {
                        remaining_ticks: actual_timer.remaining_ticks,
                    },
                );
                item.subject = Some(actual_timer.entity);
                item.rule = Some(actual_timer.rule.clone());
                item.actual_fingerprint = Some(timer_fingerprint(actual_timer));
                if !collector.push(item) {
                    return Ok(finish_comparison(expected, actual, collector));
                }
            }
            (Some(expected_timer), Some(actual_timer)) => {
                if expected_timer.remaining_ticks != actual_timer.remaining_ticks {
                    let mut item = divergence(
                        tick,
                        SnapshotDivergenceKind::RuleTimerChanged {
                            expected_remaining: expected_timer.remaining_ticks,
                            actual_remaining: actual_timer.remaining_ticks,
                        },
                    );
                    item.subject = Some(expected_timer.entity);
                    item.rule = Some(expected_timer.rule.clone());
                    item.expected_fingerprint = Some(timer_fingerprint(expected_timer));
                    item.actual_fingerprint = Some(timer_fingerprint(actual_timer));
                    if !collector.push(item) {
                        return Ok(finish_comparison(expected, actual, collector));
                    }
                }
            }
            (None, None) => {}
        }
    }

    let expected_entered: BTreeMap<(u64, &str), &RuleEntered> = expected
        .entered
        .iter()
        .map(|entered| ((entered.entity.0, entered.rule.as_str()), entered))
        .collect();
    let actual_entered: BTreeMap<(u64, &str), &RuleEntered> = actual
        .entered
        .iter()
        .map(|entered| ((entered.entity.0, entered.rule.as_str()), entered))
        .collect();
    let entered_keys: BTreeSet<(u64, &str)> = expected_entered
        .keys()
        .chain(actual_entered.keys())
        .copied()
        .collect();
    for key in entered_keys {
        match (expected_entered.get(&key), actual_entered.get(&key)) {
            (Some(expected_entry), None) => {
                let mut item = divergence(tick, SnapshotDivergenceKind::RuleEnteredRemoved);
                item.subject = Some(expected_entry.entity);
                item.rule = Some(expected_entry.rule.clone());
                item.expected_fingerprint = Some(entered_fingerprint(expected_entry));
                if !collector.push(item) {
                    return Ok(finish_comparison(expected, actual, collector));
                }
            }
            (None, Some(actual_entry)) => {
                let mut item = divergence(tick, SnapshotDivergenceKind::RuleEnteredAdded);
                item.subject = Some(actual_entry.entity);
                item.rule = Some(actual_entry.rule.clone());
                item.actual_fingerprint = Some(entered_fingerprint(actual_entry));
                if !collector.push(item) {
                    return Ok(finish_comparison(expected, actual, collector));
                }
            }
            (Some(_), Some(_)) => {}
            (None, None) => {}
        }
    }

    Ok(finish_comparison(expected, actual, collector))
}

fn finish_comparison(
    expected: &GlobalSnapshot,
    actual: &GlobalSnapshot,
    collector: DivergenceCollector,
) -> SnapshotComparisonReport {
    SnapshotComparisonReport {
        expected_tick: expected.tick,
        actual_tick: actual.tick,
        divergences: collector.divergences,
        truncated: collector.truncated,
    }
}

/// 兼容性结论状态；[`Unknown`](Self::Unknown) 表示缺少必要信息，不等于兼容。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompatibilityStatus {
    Compatible,
    Incompatible,
    Deferred,
    Unknown,
}

impl fmt::Display for CompatibilityStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Compatible => write!(f, "兼容"),
            Self::Incompatible => write!(f, "不兼容"),
            Self::Deferred => write!(f, "迁移延期"),
            Self::Unknown => write!(f, "未知（信息不足）"),
        }
    }
}

/// 不携带原始字段值或负载字节的只读检查问题摘要。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SafeInspectionIssue {
    UnknownComponent {
        entity: StableEntityId,
        type_id: StableTypeId,
        version: u32,
    },
    ComponentVersionMismatch {
        entity: StableEntityId,
        type_id: StableTypeId,
        expected: u32,
        actual: u32,
    },
    UnknownField {
        entity: StableEntityId,
        type_id: StableTypeId,
        field: FieldId,
        kind: FieldKind,
    },
    MissingField {
        entity: StableEntityId,
        type_id: StableTypeId,
        field: FieldId,
    },
    FieldTypeMismatch {
        entity: StableEntityId,
        type_id: StableTypeId,
        field: FieldId,
        expected: ValueType,
        actual: FieldKind,
    },
    FieldOutOfRange {
        entity: StableEntityId,
        type_id: StableTypeId,
        field: FieldId,
        min: Option<i32>,
        max: Option<i32>,
    },
    UnknownModule {
        id: String,
        version: u32,
    },
    MissingRequiredModule {
        id: String,
        expected_version: u32,
    },
    ModuleVersionMismatch {
        id: String,
        expected: u32,
        actual: u32,
    },
    DefinitionMismatch {
        expected_len: usize,
        actual_len: usize,
        expected_fingerprint: u64,
        actual_fingerprint: u64,
    },
}

impl fmt::Display for SafeInspectionIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownComponent {
                entity,
                type_id,
                version,
            } => write!(f, "实体 {} 含未知组件 {}（版本 {version}）", entity.0, type_id.get()),
            Self::ComponentVersionMismatch {
                entity,
                type_id,
                expected,
                actual,
            } => write!(
                f,
                "实体 {} 组件 {} 版本不匹配：期望 {expected}，实际 {actual}",
                entity.0,
                type_id.get()
            ),
            Self::UnknownField {
                entity,
                type_id,
                field,
                kind,
            } => write!(
                f,
                "实体 {} 组件 {} 含未知字段 {}（标签 {}）",
                entity.0,
                type_id.get(),
                field.get(),
                kind.tag()
            ),
            Self::MissingField {
                entity,
                type_id,
                field,
            } => write!(
                f,
                "实体 {} 组件 {} 缺少必需字段 {}",
                entity.0,
                type_id.get(),
                field.get()
            ),
            Self::FieldTypeMismatch {
                entity,
                type_id,
                field,
                expected,
                actual,
            } => write!(
                f,
                "实体 {} 组件 {} 字段 {} 类型不匹配：期望 {expected:?}，实际标签 {}",
                entity.0,
                type_id.get(),
                field.get(),
                actual.tag()
            ),
            Self::FieldOutOfRange {
                entity,
                type_id,
                field,
                min,
                max,
            } => write!(
                f,
                "实体 {} 组件 {} 字段 {} 值超出范围 [{min:?}, {max:?}]",
                entity.0,
                type_id.get(),
                field.get()
            ),
            Self::UnknownModule { id, version } => write!(f, "未知模块 {id}（版本 {version}）"),
            Self::MissingRequiredModule {
                id,
                expected_version,
            } => write!(f, "缺少必需模块 {id}（期望版本 {expected_version}）"),
            Self::ModuleVersionMismatch {
                id,
                expected,
                actual,
            } => write!(f, "模块 {id} 版本不匹配：期望 {expected}，实际 {actual}"),
            Self::DefinitionMismatch {
                expected_len,
                actual_len,
                expected_fingerprint,
                actual_fingerprint,
            } => write!(
                f,
                "定义身份不匹配：长度 {expected_len} -> {actual_len}，指纹 {expected_fingerprint:016x} -> {actual_fingerprint:016x}"
            ),
        }
    }
}

/// 使某个兼容性维度不成立的阻断原因；全部为可安全打印的元数据。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompatibilityBlocker {
    Inspection(SafeInspectionIssue),
    FixedRateMismatch {
        expected: u32,
        actual: u32,
    },
    ModulesPresent {
        count: usize,
    },
    UnknownTimerRule {
        entity: StableEntityId,
        rule: String,
    },
    UnknownEnteredRule {
        entity: StableEntityId,
        rule: String,
    },
    WireProtocolMissing,
    WireProtocolMismatch {
        expected: u16,
        actual: u16,
    },
    NetworkSimulationIdentityMissing,
    NetworkViewsMissing,
    NetworkTimestepMissing,
    NetworkSimulationIdentityMismatch {
        expected_len: usize,
        actual_len: usize,
        expected_fingerprint: u64,
        actual_fingerprint: u64,
    },
    NetworkViewsMismatch {
        expected_components: usize,
        actual_components: usize,
    },
    NetworkTimestepMismatch {
        expected_nanos: u128,
        actual_nanos: u128,
    },
    PresentationCatalogMissing {
        expected_version: u32,
    },
    LocalPresentationCatalogUnavailable,
    PresentationCatalogMismatch {
        expected_version: u32,
        actual_version: u32,
    },
}

impl fmt::Display for CompatibilityBlocker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Inspection(issue) => write!(f, "{issue}"),
            Self::FixedRateMismatch { expected, actual } => {
                write!(f, "定步频率不匹配：期望 {expected} Hz，实际 {actual} Hz")
            }
            Self::ModulesPresent { count } => {
                write!(f, "快照含 {count} 条模块记录，当前恢复路径要求宿主先提取")
            }
            Self::UnknownTimerRule { entity, rule } => {
                write!(f, "实体 {} 的规则计时引用当前未编译规则 {rule}", entity.0)
            }
            Self::UnknownEnteredRule { entity, rule } => {
                write!(f, "实体 {} 的规则进入状态引用当前未编译规则 {rule}", entity.0)
            }
            Self::WireProtocolMissing => write!(f, "缺少对端 wire 协议版本信息"),
            Self::WireProtocolMismatch { expected, actual } => {
                write!(f, "wire 协议版本不匹配：期望 {expected}，实际 {actual}")
            }
            Self::NetworkSimulationIdentityMissing => {
                write!(f, "缺少对端 CompiledSimulation，无法比对模拟身份")
            }
            Self::NetworkViewsMissing => {
                write!(f, "缺少对端 CompiledSimulation，无法比对冻结视图")
            }
            Self::NetworkTimestepMissing => write!(f, "缺少对端固定步长上下文"),
            Self::NetworkSimulationIdentityMismatch {
                expected_len,
                actual_len,
                expected_fingerprint,
                actual_fingerprint,
            } => write!(
                f,
                "网络模拟身份（定义/规则）不匹配：长度 {expected_len} -> {actual_len}，指纹 {expected_fingerprint:016x} -> {actual_fingerprint:016x}"
            ),
            Self::NetworkViewsMismatch {
                expected_components,
                actual_components,
            } => write!(
                f,
                "网络冻结视图不匹配：组件视图数 {expected_components} -> {actual_components}"
            ),
            Self::NetworkTimestepMismatch {
                expected_nanos,
                actual_nanos,
            } => write!(
                f,
                "网络固定步长不匹配：期望 {expected_nanos} ns，实际 {actual_nanos} ns"
            ),
            Self::PresentationCatalogMissing { expected_version } => {
                write!(f, "缺少对端表现目录信息（本地目录版本 {expected_version}）")
            }
            Self::LocalPresentationCatalogUnavailable => {
                write!(f, "本地冻结视图无法构造表现目录")
            }
            Self::PresentationCatalogMismatch {
                expected_version,
                actual_version,
            } => write!(
                f,
                "表现目录不匹配：期望版本 {expected_version}，实际版本 {actual_version}"
            ),
        }
    }
}

/// 单个兼容性维度的结论与有界阻断原因。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompatibilityConclusion {
    pub status: CompatibilityStatus,
    /// 最多 [`MAX_COMPATIBILITY_BLOCKERS`] 条，按固定次序排列。
    pub blockers: Vec<CompatibilityBlocker>,
    /// 是否还有未记录的阻断原因。
    pub truncated: bool,
}

impl CompatibilityConclusion {
    /// 仅当状态明确为 [`CompatibilityStatus::Compatible`] 时为真。
    #[must_use]
    pub const fn is_compatible(&self) -> bool {
        matches!(self.status, CompatibilityStatus::Compatible)
    }
}

#[derive(Clone)]
struct BlockerCollector {
    blockers: Vec<CompatibilityBlocker>,
    truncated: bool,
}

impl BlockerCollector {
    fn new() -> Self {
        Self {
            blockers: Vec::new(),
            truncated: false,
        }
    }

    fn push(&mut self, blocker: CompatibilityBlocker) -> bool {
        if self.blockers.len() == MAX_COMPATIBILITY_BLOCKERS {
            self.truncated = true;
            return false;
        }
        self.blockers.push(blocker);
        true
    }

    fn conclusion(self, status: CompatibilityStatus) -> CompatibilityConclusion {
        CompatibilityConclusion {
            status,
            blockers: self.blockers,
            truncated: self.truncated,
        }
    }

    fn with_extra(mut self, extra: CompatibilityBlocker) -> Self {
        self.push(extra);
        self
    }
}

/// 表现字段目录逐项比较差异；只含元数据键，不含任何字段值。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PresentationCatalogDifference {
    Version {
        expected: u32,
        actual: u32,
    },
    Missing {
        component: String,
        field_id: FieldId,
        alias: String,
    },
    Extra {
        component: String,
        field_id: FieldId,
        alias: String,
    },
    Changed {
        component: String,
        field_id: FieldId,
        alias: String,
        property: &'static str,
    },
}

impl fmt::Display for PresentationCatalogDifference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Version { expected, actual } => {
                write!(f, "表现目录版本不同：{expected} -> {actual}")
            }
            Self::Missing {
                component,
                field_id,
                alias,
            } => write!(
                f,
                "缺少表现字段 {component}.{}（别名 {alias}）",
                field_id.get()
            ),
            Self::Extra {
                component,
                field_id,
                alias,
            } => write!(
                f,
                "新增表现字段 {component}.{}（别名 {alias}）",
                field_id.get()
            ),
            Self::Changed {
                component,
                field_id,
                alias,
                property,
            } => write!(
                f,
                "表现字段 {component}.{}（别名 {alias}）的 {property} 不同",
                field_id.get()
            ),
        }
    }
}

/// 两个表现字段目录的有界确定性差异。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PresentationCatalogDiff {
    pub expected_version: u32,
    pub actual_version: u32,
    pub differences: Vec<PresentationCatalogDifference>,
    pub truncated: bool,
}

impl PresentationCatalogDiff {
    /// 版本与全部目录条目一致。
    #[must_use]
    pub fn identical(&self) -> bool {
        self.differences.is_empty() && !self.truncated
    }
}

impl fmt::Display for PresentationCatalogDiff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.identical() {
            return write!(
                f,
                "表现目录一致（版本 {}，条目 {}）",
                self.expected_version, self.actual_version
            );
        }
        writeln!(
            f,
            "表现目录不一致（期望版本 {}，实际版本 {}，记录 {} 条，截断={}）",
            self.expected_version,
            self.actual_version,
            self.differences.len(),
            self.truncated
        )?;
        for difference in &self.differences {
            writeln!(f, "  - {difference}")?;
        }
        Ok(())
    }
}

fn entry_property_difference(
    expected: &FieldCatalogEntry,
    actual: &FieldCatalogEntry,
) -> Option<&'static str> {
    if expected.short_id != actual.short_id {
        Some("short_id")
    } else if expected.component_type_id != actual.component_type_id {
        Some("component_type_id")
    } else if expected.source_name != actual.source_name {
        Some("source_name")
    } else if expected.source_type != actual.source_type {
        Some("source_type")
    } else if expected.display_type != actual.display_type {
        Some("display_type")
    } else if expected.source_unit != actual.source_unit {
        Some("source_unit")
    } else if expected.audience != actual.audience {
        Some("audience")
    } else if expected.sample != actual.sample {
        Some("sample")
    } else {
        None
    }
}

/// 有界确定性比较两个表现字段目录。
pub fn compare_presentation_catalogs(
    expected: &FieldCatalog,
    actual: &FieldCatalog,
) -> PresentationCatalogDiff {
    let expected_version = expected.version().get();
    let actual_version = actual.version().get();
    let mut differences = Vec::new();
    let mut truncated = false;
    let mut push = |difference: PresentationCatalogDifference| -> bool {
        if differences.len() == MAX_PRESENTATION_DIFFERENCES {
            truncated = true;
            return false;
        }
        differences.push(difference);
        true
    };

    let mut continue_scanning = true;
    if expected_version != actual_version {
        continue_scanning = push(PresentationCatalogDifference::Version {
            expected: expected_version,
            actual: actual_version,
        });
    }

    if continue_scanning {
        let expected_entries: BTreeMap<(&str, u32, &str), &FieldCatalogEntry> = expected
            .entries()
            .iter()
            .map(|entry| {
                (
                    (
                        entry.component.as_str(),
                        entry.source_field_id.get(),
                        entry.alias.as_str(),
                    ),
                    entry,
                )
            })
            .collect();
        let actual_entries: BTreeMap<(&str, u32, &str), &FieldCatalogEntry> = actual
            .entries()
            .iter()
            .map(|entry| {
                (
                    (
                        entry.component.as_str(),
                        entry.source_field_id.get(),
                        entry.alias.as_str(),
                    ),
                    entry,
                )
            })
            .collect();
        let keys: BTreeSet<(&str, u32, &str)> = expected_entries
            .keys()
            .chain(actual_entries.keys())
            .copied()
            .collect();
        'keys: for key in keys {
            match (expected_entries.get(&key), actual_entries.get(&key)) {
                (Some(expected_entry), None) => {
                    if !push(PresentationCatalogDifference::Missing {
                        component: expected_entry.component.clone(),
                        field_id: expected_entry.source_field_id,
                        alias: expected_entry.alias.clone(),
                    }) {
                        break 'keys;
                    }
                }
                (None, Some(actual_entry)) => {
                    if !push(PresentationCatalogDifference::Extra {
                        component: actual_entry.component.clone(),
                        field_id: actual_entry.source_field_id,
                        alias: actual_entry.alias.clone(),
                    }) {
                        break 'keys;
                    }
                }
                (Some(expected_entry), Some(actual_entry)) => {
                    if let Some(property) = entry_property_difference(expected_entry, actual_entry)
                    {
                        if !push(PresentationCatalogDifference::Changed {
                            component: expected_entry.component.clone(),
                            field_id: expected_entry.source_field_id,
                            alias: expected_entry.alias.clone(),
                            property,
                        }) {
                            break 'keys;
                        }
                    }
                }
                (None, None) => {}
            }
        }
    }

    PresentationCatalogDiff {
        expected_version,
        actual_version,
        differences,
        truncated,
    }
}

/// 兼容性判定所需的真实基线信息。
///
/// `compiled` 提供定义规范身份、编译规则、冻结定义和视图；`expectations` 提供
/// 已知/必需模块预期（定义身份始终以 `compiled.simulation_identity_bytes()` 为准）。
/// 网络结论需要四类对端证据：wire 协议版本、对端 `CompiledSimulation`（分别比对
/// 定义+规则的规范身份与冻结视图）以及固定步长；任一项缺失都会得到 `Unknown`，
/// 差异得到 `Incompatible`，不会推定兼容。对端表现目录缺失时表现结论同样为
/// `Unknown`。网络结论不包含授权/AOI、Replicon 认证与插件顺序、旧插件混用或
/// 传输层其他插件。
#[derive(Clone, Copy)]
pub struct CompatibilityContext<'a> {
    pub compiled: &'a CompiledSimulation,
    pub expectations: &'a InspectionExpectations,
    pub peer_wire_protocol: Option<u16>,
    pub peer_compiled: Option<&'a CompiledSimulation>,
    pub peer_timestep: Option<Duration>,
    pub peer_presentation_catalog: Option<&'a FieldCatalog>,
}

impl<'a> CompatibilityContext<'a> {
    /// 以当前编译模拟和模块预期构造基线；网络与表现对端信息默认缺失。
    #[must_use]
    pub fn new(compiled: &'a CompiledSimulation, expectations: &'a InspectionExpectations) -> Self {
        Self {
            compiled,
            expectations,
            peer_wire_protocol: None,
            peer_compiled: None,
            peer_timestep: None,
            peer_presentation_catalog: None,
        }
    }

    /// 提供对端声明的 wire 协议版本。
    #[must_use]
    pub const fn with_peer_wire_protocol(mut self, version: u16) -> Self {
        self.peer_wire_protocol = Some(version);
        self
    }

    /// 提供对端实际编译的模拟，用于分别比对定义+规则身份与冻结视图。
    #[must_use]
    pub const fn with_peer_compiled(mut self, compiled: &'a CompiledSimulation) -> Self {
        self.peer_compiled = Some(compiled);
        self
    }

    /// 提供对端实际固定步长（`Time<Fixed>::timestep()` 的逻辑时长）。
    #[must_use]
    pub const fn with_peer_timestep(mut self, timestep: Duration) -> Self {
        self.peer_timestep = Some(timestep);
        self
    }

    /// 提供对端/目标表现字段目录。
    #[must_use]
    pub const fn with_peer_presentation_catalog(mut self, catalog: &'a FieldCatalog) -> Self {
        self.peer_presentation_catalog = Some(catalog);
        self
    }
}

/// 分别给出续跑、只读、迁移延期、网络及表现兼容性结论的报告。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompatibilityReport {
    pub tick: u64,
    /// 快照规范编码的 FNV-1a 64 指纹（非安全认证，仅用于确定性诊断）。
    pub snapshot_fingerprint: u64,
    pub resume: CompatibilityConclusion,
    pub read_only: CompatibilityConclusion,
    pub migration: CompatibilityConclusion,
    pub network: CompatibilityConclusion,
    pub presentation: CompatibilityConclusion,
    /// 提供了对端表现目录时的逐项比较结果。
    pub presentation_catalog: Option<PresentationCatalogDiff>,
}

impl fmt::Display for CompatibilityReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "兼容性结论（tick={}，快照指纹={:016x}）",
            self.tick, self.snapshot_fingerprint
        )?;
        write_conclusion(f, "续跑", &self.resume)?;
        write_conclusion(f, "只读", &self.read_only)?;
        write_conclusion(f, "迁移延期", &self.migration)?;
        write_conclusion(f, "网络", &self.network)?;
        write_conclusion(f, "表现", &self.presentation)?;
        if let Some(catalog) = &self.presentation_catalog {
            write!(f, "  {catalog}")?;
        }
        Ok(())
    }
}

fn write_conclusion(
    f: &mut fmt::Formatter<'_>,
    label: &str,
    conclusion: &CompatibilityConclusion,
) -> fmt::Result {
    writeln!(
        f,
        "  {label}: {}{}",
        conclusion.status,
        if conclusion.truncated {
            "（阻断原因已截断）"
        } else {
            ""
        }
    )?;
    for blocker in &conclusion.blockers {
        writeln!(f, "    - {blocker}")?;
    }
    Ok(())
}

fn safe_issue(issue: &InspectionIssue) -> SafeInspectionIssue {
    match issue {
        InspectionIssue::UnknownComponent {
            entity,
            type_id,
            version,
        } => SafeInspectionIssue::UnknownComponent {
            entity: *entity,
            type_id: *type_id,
            version: *version,
        },
        InspectionIssue::ComponentVersionMismatch {
            entity,
            type_id,
            expected,
            actual,
        } => SafeInspectionIssue::ComponentVersionMismatch {
            entity: *entity,
            type_id: *type_id,
            expected: *expected,
            actual: *actual,
        },
        InspectionIssue::UnknownField {
            entity,
            type_id,
            field,
            kind,
        } => SafeInspectionIssue::UnknownField {
            entity: *entity,
            type_id: *type_id,
            field: *field,
            kind: *kind,
        },
        InspectionIssue::MissingField {
            entity,
            type_id,
            field,
        } => SafeInspectionIssue::MissingField {
            entity: *entity,
            type_id: *type_id,
            field: *field,
        },
        InspectionIssue::FieldTypeMismatch {
            entity,
            type_id,
            field,
            expected,
            actual,
        } => SafeInspectionIssue::FieldTypeMismatch {
            entity: *entity,
            type_id: *type_id,
            field: *field,
            expected: *expected,
            actual: *actual,
        },
        InspectionIssue::FieldOutOfRange {
            entity,
            type_id,
            field,
            min,
            max,
            ..
        } => SafeInspectionIssue::FieldOutOfRange {
            entity: *entity,
            type_id: *type_id,
            field: *field,
            min: *min,
            max: *max,
        },
        InspectionIssue::UnknownModule { id, version } => SafeInspectionIssue::UnknownModule {
            id: id.clone(),
            version: *version,
        },
        InspectionIssue::MissingRequiredModule {
            id,
            expected_version,
        } => SafeInspectionIssue::MissingRequiredModule {
            id: id.clone(),
            expected_version: *expected_version,
        },
        InspectionIssue::ModuleVersionMismatch {
            id,
            expected,
            actual,
        } => SafeInspectionIssue::ModuleVersionMismatch {
            id: id.clone(),
            expected: *expected,
            actual: *actual,
        },
        InspectionIssue::DefinitionMismatch { expected, actual } => {
            SafeInspectionIssue::DefinitionMismatch {
                expected_len: expected.len(),
                actual_len: actual.len(),
                expected_fingerprint: snapshot_digest(expected),
                actual_fingerprint: snapshot_digest(actual),
            }
        }
    }
}

fn collect_blockers(report: &InspectionReport) -> BlockerCollector {
    let mut blockers = BlockerCollector::new();
    for issue in &report.issues {
        if !blockers.push(CompatibilityBlocker::Inspection(safe_issue(issue))) {
            break;
        }
    }
    blockers
}

/// 与 `game-core` 编译 API4 协议哈希一致的默认固定步长换算。
fn expected_network_timestep() -> Duration {
    Duration::from_secs_f64(1.0 / f64::from(DEFAULT_FIXED_HZ))
}

fn evaluate_network_compatibility(
    compiled: &CompiledSimulation,
    peer_wire_protocol: Option<u16>,
    peer_compiled: Option<&CompiledSimulation>,
    peer_timestep: Option<Duration>,
) -> CompatibilityConclusion {
    let mut blockers = BlockerCollector::new();
    let mut missing = false;
    let mut mismatched = false;

    match peer_wire_protocol {
        None => {
            missing = true;
            blockers.push(CompatibilityBlocker::WireProtocolMissing);
        }
        Some(version) if version != WIRE_PROTOCOL_VERSION => {
            mismatched = true;
            blockers.push(CompatibilityBlocker::WireProtocolMismatch {
                expected: WIRE_PROTOCOL_VERSION,
                actual: version,
            });
        }
        Some(_) => {}
    }

    match peer_compiled {
        None => {
            missing = true;
            blockers.push(CompatibilityBlocker::NetworkSimulationIdentityMissing);
            blockers.push(CompatibilityBlocker::NetworkViewsMissing);
        }
        Some(peer) => {
            let expected_identity = compiled.simulation_identity_bytes();
            let actual_identity = peer.simulation_identity_bytes();
            if expected_identity != actual_identity {
                mismatched = true;
                blockers.push(CompatibilityBlocker::NetworkSimulationIdentityMismatch {
                    expected_len: expected_identity.len(),
                    actual_len: actual_identity.len(),
                    expected_fingerprint: snapshot_digest(&expected_identity),
                    actual_fingerprint: snapshot_digest(&actual_identity),
                });
            }
            if compiled.views() != peer.views() {
                mismatched = true;
                blockers.push(CompatibilityBlocker::NetworkViewsMismatch {
                    expected_components: compiled.views().views().count(),
                    actual_components: peer.views().views().count(),
                });
            }
        }
    }

    match peer_timestep {
        None => {
            missing = true;
            blockers.push(CompatibilityBlocker::NetworkTimestepMissing);
        }
        Some(actual) => {
            let expected = expected_network_timestep();
            if actual != expected {
                mismatched = true;
                blockers.push(CompatibilityBlocker::NetworkTimestepMismatch {
                    expected_nanos: expected.as_nanos(),
                    actual_nanos: actual.as_nanos(),
                });
            }
        }
    }

    let status = if mismatched {
        CompatibilityStatus::Incompatible
    } else if missing {
        CompatibilityStatus::Unknown
    } else {
        CompatibilityStatus::Compatible
    };
    blockers.conclusion(status)
}

/// 以当前编译模拟、模块预期和可选对端信息评估快照兼容性。
///
/// - `resume` 要求 schema 检查通过、定义身份一致、固定频率匹配、无模块记录且
///   规则计时/进入状态引用的规则均已编译；这是保守静态预检，不替代候选恢复。
/// - `read_only` 只要求快照格式可解码并通过语义校验；未知记录仍可只读检查。
/// - `migration` 在无需迁移时为兼容，否则明确标记为迁移延期，不隐式改写快照。
/// - `network` 分别比对 wire 协议版本、对端 `CompiledSimulation` 的定义+规则身份、
///   冻结视图和固定步长；任一必需对端上下文缺失返回 `Unknown`，任一已提供项
///   不同返回 `Incompatible`（已确认差异优先于缺失）。它不检查运输层其他插件
///   （授权/AOI、Replicon 认证与插件顺序、旧插件混用、传输实现等），“兼容”不
///   表示完整网络装配可通过预检。
/// - `presentation` 在缺少对端表现目录时返回 `Unknown`，在快照本身不可恢复或
///   对端目录不匹配时返回 `Incompatible`。
pub fn assess_compatibility(
    snapshot: &GlobalSnapshot,
    context: &CompatibilityContext<'_>,
) -> Result<CompatibilityReport, SnapshotError> {
    let compiled = context.compiled;
    let mut effective_expectations = context.expectations.clone();
    effective_expectations.expected_definition = Some(compiled.simulation_identity_bytes());
    let inspection = inspect_snapshot(snapshot, compiled.definition(), &effective_expectations)?;
    let snapshot_fingerprint = snapshot_digest(&inspection.canonical_bytes);

    let mut restore_blockers = collect_blockers(&inspection);
    if snapshot.fixed_hz != DEFAULT_FIXED_HZ {
        restore_blockers.push(CompatibilityBlocker::FixedRateMismatch {
            expected: DEFAULT_FIXED_HZ,
            actual: snapshot.fixed_hz,
        });
    }
    if !snapshot.modules.is_empty() {
        restore_blockers.push(CompatibilityBlocker::ModulesPresent {
            count: snapshot.modules.len(),
        });
    }

    let mut timers: Vec<&RuleTimer> = snapshot.rule_timers.iter().collect();
    timers.sort_by(|left, right| {
        (left.entity.0, left.rule.as_str()).cmp(&(right.entity.0, right.rule.as_str()))
    });
    for timer in timers {
        if compiled.rules().rule(&timer.rule).is_none() {
            if !restore_blockers.push(CompatibilityBlocker::UnknownTimerRule {
                entity: timer.entity,
                rule: timer.rule.clone(),
            }) {
                break;
            }
        }
    }

    let mut entered: Vec<&RuleEntered> = snapshot.entered.iter().collect();
    entered.sort_by(|left, right| {
        (left.entity.0, left.rule.as_str()).cmp(&(right.entity.0, right.rule.as_str()))
    });
    for entry in entered {
        if compiled.rules().rule(&entry.rule).is_none() {
            if !restore_blockers.push(CompatibilityBlocker::UnknownEnteredRule {
                entity: entry.entity,
                rule: entry.rule.clone(),
            }) {
                break;
            }
        }
    }

    let restore_ready = restore_blockers.blockers.is_empty() && !restore_blockers.truncated;
    let resume = if restore_ready {
        CompatibilityConclusion {
            status: CompatibilityStatus::Compatible,
            blockers: Vec::new(),
            truncated: false,
        }
    } else {
        restore_blockers
            .clone()
            .conclusion(CompatibilityStatus::Incompatible)
    };
    let read_only = CompatibilityConclusion {
        status: CompatibilityStatus::Compatible,
        blockers: Vec::new(),
        truncated: false,
    };
    let migration = if restore_ready {
        CompatibilityConclusion {
            status: CompatibilityStatus::Compatible,
            blockers: Vec::new(),
            truncated: false,
        }
    } else {
        restore_blockers
            .clone()
            .conclusion(CompatibilityStatus::Deferred)
    };

    let network = if !restore_ready {
        restore_blockers
            .clone()
            .conclusion(CompatibilityStatus::Incompatible)
    } else {
        evaluate_network_compatibility(
            compiled,
            context.peer_wire_protocol,
            context.peer_compiled,
            context.peer_timestep,
        )
    };

    let mut presentation_catalog = None;
    let presentation = if !restore_ready {
        restore_blockers
            .clone()
            .conclusion(CompatibilityStatus::Incompatible)
    } else {
        match FieldCatalog::from_views(compiled.definition(), compiled.views()) {
            Err(_) => BlockerCollector::new()
                .with_extra(CompatibilityBlocker::LocalPresentationCatalogUnavailable)
                .conclusion(CompatibilityStatus::Incompatible),
            Ok(local_catalog) => match context.peer_presentation_catalog {
                None => BlockerCollector::new()
                    .with_extra(CompatibilityBlocker::PresentationCatalogMissing {
                        expected_version: local_catalog.version().get(),
                    })
                    .conclusion(CompatibilityStatus::Unknown),
                Some(peer_catalog) => {
                    let diff = compare_presentation_catalogs(&local_catalog, peer_catalog);
                    if diff.identical() {
                        presentation_catalog = Some(diff);
                        CompatibilityConclusion {
                            status: CompatibilityStatus::Compatible,
                            blockers: Vec::new(),
                            truncated: false,
                        }
                    } else {
                        let conclusion = BlockerCollector::new()
                            .with_extra(CompatibilityBlocker::PresentationCatalogMismatch {
                                expected_version: diff.expected_version,
                                actual_version: diff.actual_version,
                            })
                            .conclusion(CompatibilityStatus::Incompatible);
                        presentation_catalog = Some(diff);
                        conclusion
                    }
                }
            },
        }
    };

    Ok(CompatibilityReport {
        tick: snapshot.tick,
        snapshot_fingerprint,
        resume,
        read_only,
        migration,
        network,
        presentation,
        presentation_catalog,
    })
}
