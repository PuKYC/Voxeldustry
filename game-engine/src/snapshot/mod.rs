//! 实验性 global 逻辑快照：与 ECS、磁盘提交分离的纯数据模型与有界二进制编码。
//!
//! 仅使用稳定实体 ID、类型 ID、字段 ID 与显式类型标签；不接入 `World`，
//! 不读写旧存档。规范定义字节由调用方提供并受长度限制，不做 Debug/哈希推断。

use std::collections::BTreeSet;
use std::fmt;

use crate::definition::FieldId;
use crate::identity::StableEntityId;
use crate::ids::StableTypeId;
use crate::rules::MAX_TICKS;

/// 实验格式版本；v3 增加有界模块记录，不兼容旧 v1/v2 快照。
pub const FORMAT_VERSION: u16 = 3;
/// 实验格式魔数。
pub const MAGIC: &[u8; 8] = b"VXSNAP01";
/// 单个编码快照总字节预算。
pub const MAX_ENCODED_BYTES: usize = 1024 * 1024;
/// 规范定义标识字节上限。
pub const MAX_DEFINITION_BYTES: usize = 64 * 1024;
/// 模块记录数量上限。
pub const MAX_MODULES: usize = 64;
/// 模块 ID 的 UTF-8 字节上限（命名空间 64 + 分隔冒号 + 名字 64）。
pub const MAX_MODULE_ID_BYTES: usize = 64 + 1 + 64;
/// 单个模块负载字节上限。
pub const MAX_MODULE_PAYLOAD_BYTES: usize = 256 * 1024;
/// 全部模块负载合计字节上限。
pub const MAX_TOTAL_MODULE_PAYLOAD_BYTES: usize = 512 * 1024;
/// 常驻实体数量上限。
pub const MAX_ENTITIES: usize = 4096;
/// 单实体组件数量上限。
pub const MAX_COMPONENTS_PER_ENTITY: usize = 64;
/// 单组件字段数量上限。
pub const MAX_FIELDS_PER_COMPONENT: usize = 256;
/// 单字段原始负载字节上限。
pub const MAX_FIELD_BYTES: usize = 16 * 1024;
/// 规则计时条目数量上限。
pub const MAX_RULE_TIMERS: usize = 4096;
/// 规则进入状态条目数量上限。
pub const MAX_RULE_ENTERED: usize = 4096;
/// 规则名字节上限（包名 64 + 分隔冒号 + 规则名 64）。
pub const MAX_RULE_NAME_BYTES: usize = 64 + 1 + 64;

pub mod backup;
pub mod comparison;
pub mod inspection;
pub mod ownership;
pub mod slot;
pub use backup::{
    backup_and_reopen, backup_slot, reopen_backup, rollback_drill, rollback_slot, snapshot_digest,
    BackupError, BackupKind, BackupMetadata, ReopenedBackup, BACKUP_METADATA_FILE,
    BACKUP_METADATA_VERSION,
};
pub use comparison::{
    assess_compatibility, compare_presentation_catalogs, compare_snapshots, CompatibilityBlocker,
    CompatibilityConclusion, CompatibilityContext, CompatibilityReport, CompatibilityStatus,
    PresentationCatalogDiff, PresentationCatalogDifference, SafeInspectionIssue,
    SnapshotComparisonReport, SnapshotDivergence, SnapshotDivergenceKind,
    MAX_COMPATIBILITY_BLOCKERS, MAX_PRESENTATION_DIFFERENCES, MAX_RECORDED_DIVERGENCES,
};
pub use inspection::{
    canonical_encode, inspect_encoded, inspect_slot_read_only, inspect_snapshot, FieldKind,
    InspectedSlot, InspectionExpectations, InspectionIssue, InspectionReport, ModuleExpectation,
};
pub use ownership::{
    decompose, recompose, LoadedOwnedSnapshot, OwnedSnapshot, OwnershipError, OwnershipMap,
    OwnershipPersistError, OwnershipRegistry, SaveOwnership,
};
pub use slot::{LoadedSnapshot, SlotError, SlotInfo, SnapshotSlotStore};

/// 快照校验/编码/解码错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SnapshotError {
    Invalid(String),
    Corrupt(&'static str),
    Truncated,
    TrailingBytes,
    UnsupportedVersion(u16),
    OverBudget(&'static str),
    Overflow(&'static str),
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message) => write!(f, "快照无效：{message}"),
            Self::Corrupt(what) => write!(f, "快照损坏：{what}"),
            Self::Truncated => write!(f, "快照被截断"),
            Self::TrailingBytes => write!(f, "快照尾部存在多余字节"),
            Self::UnsupportedVersion(version) => write!(f, "不支持的快照版本 {version}"),
            Self::OverBudget(what) => write!(f, "快照超过预算：{what}"),
            Self::Overflow(what) => write!(f, "快照长度溢出：{what}"),
        }
    }
}

impl std::error::Error for SnapshotError {}

/// 一个逻辑字段的冻结值。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FieldValue {
    /// 显式类型标签 0，小端 i32。
    I32(i32),
    /// 显式类型标签 1，单字节 0/1。
    Bool(bool),
    /// 未知字段：保留原类型标签与有长度原始负载（标签不得为 0/1）。
    Raw { tag: u8, payload: Vec<u8> },
}

/// 组件记录：类型 ID、版本、按字段 ID 排列的逻辑字段。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComponentSnapshot {
    pub type_id: StableTypeId,
    pub version: u32,
    pub fields: Vec<FieldSnapshot>,
}

/// 单个有稳定字段 ID 的逻辑字段。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldSnapshot {
    pub field_id: FieldId,
    pub value: FieldValue,
}

/// 一个有界模块记录；`id` 使用稳定的 `命名空间:名字` 形式，`version` 必须大于 0。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleSnapshot {
    pub id: String,
    pub version: u32,
    pub payload: Vec<u8>,
}

/// 一个常驻实体；未知组件类型按其类型 ID/版本与字段原样保留。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntitySnapshot {
    pub id: StableEntityId,
    pub components: Vec<ComponentSnapshot>,
}

/// 按稳定实体 ID 与规则名保存的剩余固定步。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleTimer {
    pub entity: StableEntityId,
    pub rule: String,
    pub remaining_ticks: u32,
}

/// 按稳定实体 ID 与规则名保存的 `on_enter` 已进入状态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleEntered {
    pub entity: StableEntityId,
    pub rule: String,
}

/// 完整 global 逻辑快照；编码前会校验并按规范顺序输出。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GlobalSnapshot {
    pub tick: u64,
    pub fixed_hz: u32,
    pub next_entity_id: u64,
    /// 调用方提供的规范定义标识字节，长度受限，不通过 Debug/哈希推断。
    pub definition: Vec<u8>,
    pub modules: Vec<ModuleSnapshot>,
    pub entities: Vec<EntitySnapshot>,
    pub rule_timers: Vec<RuleTimer>,
    pub entered: Vec<RuleEntered>,
}

impl GlobalSnapshot {
    /// 校验语义约束（不要求调用方提前排序；编码时统一规范排序）。
    pub fn validate(&self) -> Result<(), SnapshotError> {
        if self.fixed_hz == 0 {
            return Err(SnapshotError::Invalid("fixed_hz 必须大于 0".into()));
        }
        if self.next_entity_id == 0 {
            return Err(SnapshotError::Invalid("next_entity_id 必须大于 0".into()));
        }
        if self.definition.is_empty() {
            return Err(SnapshotError::Invalid("定义标识不能为空".into()));
        }
        if self.definition.len() > MAX_DEFINITION_BYTES {
            return Err(SnapshotError::OverBudget("definition"));
        }
        if self.modules.len() > MAX_MODULES {
            return Err(SnapshotError::OverBudget("modules"));
        }
        let mut modules = BTreeSet::new();
        let mut total_module_payload = 0usize;
        for module in &self.modules {
            validate_module_id(&module.id)?;
            if module.version == 0 {
                return Err(SnapshotError::Invalid("模块 version 必须大于 0".into()));
            }
            if module.payload.len() > MAX_MODULE_PAYLOAD_BYTES {
                return Err(SnapshotError::OverBudget("module payload"));
            }
            total_module_payload = total_module_payload
                .checked_add(module.payload.len())
                .ok_or(SnapshotError::Overflow("module payload total"))?;
            if total_module_payload > MAX_TOTAL_MODULE_PAYLOAD_BYTES {
                return Err(SnapshotError::OverBudget("module payload total"));
            }
            if !modules.insert(module.id.as_str()) {
                return Err(SnapshotError::Invalid(format!("重复模块 ID {}", module.id)));
            }
        }
        if self.entities.len() > MAX_ENTITIES {
            return Err(SnapshotError::OverBudget("entities"));
        }
        let mut entity_ids = BTreeSet::new();
        for entity in &self.entities {
            if entity.id.0 == 0 {
                return Err(SnapshotError::Invalid("实体 ID 不能为 0".into()));
            }
            if entity.id.0 >= self.next_entity_id {
                return Err(SnapshotError::Invalid(
                    "实体 ID 必须小于 next_entity_id".into(),
                ));
            }
            if !entity_ids.insert(entity.id.0) {
                return Err(SnapshotError::Invalid(format!(
                    "重复实体 ID {}",
                    entity.id.0
                )));
            }
            if entity.components.len() > MAX_COMPONENTS_PER_ENTITY {
                return Err(SnapshotError::OverBudget("components"));
            }
            let mut component_types = BTreeSet::new();
            for component in &entity.components {
                if !component.type_id.is_valid() {
                    return Err(SnapshotError::Invalid("组件类型 ID 不能为 0".into()));
                }
                if component.version == 0 {
                    return Err(SnapshotError::Invalid("组件 version 必须大于 0".into()));
                }
                if !component_types.insert(component.type_id.get()) {
                    return Err(SnapshotError::Invalid(format!(
                        "实体 {} 重复或冲突的组件类型 ID {}",
                        entity.id.0,
                        component.type_id.get()
                    )));
                }
                if component.fields.len() > MAX_FIELDS_PER_COMPONENT {
                    return Err(SnapshotError::OverBudget("fields"));
                }
                let mut field_ids = BTreeSet::new();
                for field in &component.fields {
                    if field.field_id.get() == 0 {
                        return Err(SnapshotError::Invalid("字段 ID 不能为 0".into()));
                    }
                    if !field_ids.insert(field.field_id.get()) {
                        return Err(SnapshotError::Invalid(format!(
                            "组件 {} 重复字段 ID {}",
                            component.type_id.get(),
                            field.field_id.get()
                        )));
                    }
                    if let FieldValue::Raw { tag, payload } = &field.value {
                        if *tag <= 1 {
                            return Err(SnapshotError::Invalid(
                                "原始字段 tag 不能与 i32/bool 标签冲突".into(),
                            ));
                        }
                        if payload.len() > MAX_FIELD_BYTES {
                            return Err(SnapshotError::OverBudget("field payload"));
                        }
                    }
                }
            }
        }
        if self.rule_timers.len() > MAX_RULE_TIMERS {
            return Err(SnapshotError::OverBudget("rule timers"));
        }
        let mut timers = BTreeSet::new();
        for timer in &self.rule_timers {
            if timer.remaining_ticks == 0 {
                return Err(SnapshotError::Invalid(
                    "规则计时 remaining_ticks 必须大于 0".into(),
                ));
            }
            if timer.remaining_ticks > MAX_TICKS {
                return Err(SnapshotError::Invalid(format!(
                    "规则计时 remaining_ticks {} 超过 MAX_TICKS {MAX_TICKS}",
                    timer.remaining_ticks
                )));
            }
            self.tick
                .checked_add(u64::from(timer.remaining_ticks))
                .ok_or(SnapshotError::Overflow("rule timer tick"))?;
            if timer.rule.is_empty() || timer.rule.len() > MAX_RULE_NAME_BYTES {
                return Err(SnapshotError::Invalid(
                    "规则名必须非空且不超过长度上限".into(),
                ));
            }
            if timer.rule.chars().any(char::is_control) {
                return Err(SnapshotError::Invalid("规则名含控制字符".into()));
            }
            if !entity_ids.contains(&timer.entity.0) {
                return Err(SnapshotError::Invalid(format!(
                    "规则计时引用不存在的实体 {}",
                    timer.entity.0
                )));
            }
            if !timers.insert((timer.entity.0, timer.rule.as_str())) {
                return Err(SnapshotError::Invalid(format!(
                    "重复规则计时：实体 {} / {}",
                    timer.entity.0, timer.rule
                )));
            }
        }
        if self.entered.len() > MAX_RULE_ENTERED {
            return Err(SnapshotError::OverBudget("rule entered"));
        }
        let mut entered = BTreeSet::new();
        for entry in &self.entered {
            if entry.rule.is_empty() || entry.rule.len() > MAX_RULE_NAME_BYTES {
                return Err(SnapshotError::Invalid(
                    "规则名必须非空且不超过长度上限".into(),
                ));
            }
            if entry.rule.chars().any(char::is_control) {
                return Err(SnapshotError::Invalid("规则名含控制字符".into()));
            }
            if !entity_ids.contains(&entry.entity.0) {
                return Err(SnapshotError::Invalid(format!(
                    "规则进入引用不存在的实体 {}",
                    entry.entity.0
                )));
            }
            if !entered.insert((entry.entity.0, entry.rule.as_str())) {
                return Err(SnapshotError::Invalid(format!(
                    "重复规则进入：实体 {} / {}",
                    entry.entity.0, entry.rule
                )));
            }
            if timers.contains(&(entry.entity.0, entry.rule.as_str())) {
                return Err(SnapshotError::Invalid(format!(
                    "规则计时与进入状态冲突：实体 {} / {}",
                    entry.entity.0, entry.rule
                )));
            }
        }
        Ok(())
    }

    /// 确定性编码为有界小端二进制。
    pub fn encode(&self) -> Result<Vec<u8>, SnapshotError> {
        self.validate()?;
        let mut modules: Vec<&ModuleSnapshot> = self.modules.iter().collect();
        modules.sort_by(|a, b| a.id.cmp(&b.id));
        let mut entities: Vec<&EntitySnapshot> = self.entities.iter().collect();
        entities.sort_by_key(|entity| entity.id.0);
        let mut timers: Vec<&RuleTimer> = self.rule_timers.iter().collect();
        timers.sort_by(|a, b| (a.entity.0, a.rule.as_str()).cmp(&(b.entity.0, b.rule.as_str())));
        let mut entered: Vec<&RuleEntered> = self.entered.iter().collect();
        entered.sort_by(|a, b| (a.entity.0, a.rule.as_str()).cmp(&(b.entity.0, b.rule.as_str())));

        let mut writer = Writer::default();
        writer.bytes(MAGIC)?;
        writer.u16(FORMAT_VERSION)?;
        writer.u64(self.tick)?;
        writer.u32(self.fixed_hz)?;
        writer.u64(self.next_entity_id)?;
        put_bytes(
            &mut writer,
            &self.definition,
            MAX_DEFINITION_BYTES,
            "definition",
        )?;
        put_count(&mut writer, modules.len(), "modules")?;
        for module in modules {
            put_bytes(
                &mut writer,
                module.id.as_bytes(),
                MAX_MODULE_ID_BYTES,
                "module id",
            )?;
            writer.u32(module.version)?;
            put_bytes(
                &mut writer,
                &module.payload,
                MAX_MODULE_PAYLOAD_BYTES,
                "module payload",
            )?;
        }
        put_count(&mut writer, entities.len(), "entities")?;
        for entity in entities {
            writer.u64(entity.id.0)?;
            let mut components: Vec<&ComponentSnapshot> = entity.components.iter().collect();
            components.sort_by_key(|component| component.type_id.get());
            put_count(&mut writer, components.len(), "components")?;
            for component in components {
                writer.u32(component.type_id.get())?;
                writer.u32(component.version)?;
                let mut fields: Vec<&FieldSnapshot> = component.fields.iter().collect();
                fields.sort_by_key(|field| field.field_id.get());
                put_count(&mut writer, fields.len(), "fields")?;
                for field in fields {
                    writer.u32(field.field_id.get())?;
                    match &field.value {
                        FieldValue::I32(value) => {
                            writer.u8(0)?;
                            writer.u32(4)?;
                            writer.bytes(&value.to_le_bytes())?;
                        }
                        FieldValue::Bool(value) => {
                            writer.u8(1)?;
                            writer.u32(1)?;
                            writer.u8(u8::from(*value))?;
                        }
                        FieldValue::Raw { tag, payload } => {
                            writer.u8(*tag)?;
                            put_bytes(&mut writer, payload, MAX_FIELD_BYTES, "field payload")?;
                        }
                    }
                }
            }
        }
        put_count(&mut writer, timers.len(), "rule timers")?;
        for timer in timers {
            writer.u64(timer.entity.0)?;
            if timer.rule.len() > MAX_RULE_NAME_BYTES {
                return Err(SnapshotError::OverBudget("rule name"));
            }
            put_bytes(
                &mut writer,
                timer.rule.as_bytes(),
                MAX_RULE_NAME_BYTES,
                "rule name",
            )?;
            writer.u32(timer.remaining_ticks)?;
        }
        put_count(&mut writer, entered.len(), "rule entered")?;
        for entry in entered {
            writer.u64(entry.entity.0)?;
            if entry.rule.len() > MAX_RULE_NAME_BYTES {
                return Err(SnapshotError::OverBudget("rule name"));
            }
            put_bytes(
                &mut writer,
                entry.rule.as_bytes(),
                MAX_RULE_NAME_BYTES,
                "rule name",
            )?;
        }
        Ok(writer.out)
    }

    /// 从有界二进制解码并重新执行完整校验。
    pub fn decode(bytes: &[u8]) -> Result<Self, SnapshotError> {
        if bytes.len() > MAX_ENCODED_BYTES {
            return Err(SnapshotError::OverBudget("encoded snapshot"));
        }
        let mut reader = Reader::new(bytes);
        if reader.take(MAGIC.len())? != MAGIC {
            return Err(SnapshotError::Corrupt("magic"));
        }
        let version = reader.u16()?;
        if version != FORMAT_VERSION {
            return Err(SnapshotError::UnsupportedVersion(version));
        }
        let tick = reader.u64()?;
        let fixed_hz = reader.u32()?;
        let next_entity_id = reader.u64()?;
        let definition = read_bytes(&mut reader, MAX_DEFINITION_BYTES, "definition")?.to_vec();

        let module_count = reader.count("modules", MAX_MODULES)?;
        let mut modules = Vec::with_capacity(module_count);
        let mut previous_module: Option<String> = None;
        let mut total_module_payload = 0usize;
        for _ in 0..module_count {
            let id_bytes = read_bytes(&mut reader, MAX_MODULE_ID_BYTES, "module id")?;
            let id = String::from_utf8(id_bytes.to_vec())
                .map_err(|_| SnapshotError::Corrupt("module id UTF-8"))?;
            if previous_module
                .as_ref()
                .is_some_and(|previous| id.as_str() <= previous.as_str())
            {
                return Err(SnapshotError::Corrupt("module order"));
            }
            previous_module = Some(id.clone());
            let version = reader.u32()?;
            let payload =
                read_bytes(&mut reader, MAX_MODULE_PAYLOAD_BYTES, "module payload")?.to_vec();
            total_module_payload = total_module_payload
                .checked_add(payload.len())
                .ok_or(SnapshotError::Overflow("module payload total"))?;
            if total_module_payload > MAX_TOTAL_MODULE_PAYLOAD_BYTES {
                return Err(SnapshotError::OverBudget("module payload total"));
            }
            modules.push(ModuleSnapshot {
                id,
                version,
                payload,
            });
        }

        let entity_count = reader.count("entities", MAX_ENTITIES)?;
        let mut entities = Vec::with_capacity(entity_count);
        let mut previous_entity = None;
        for _ in 0..entity_count {
            let id = StableEntityId(reader.u64()?);
            if previous_entity.is_some_and(|previous| id.0 <= previous) {
                return Err(SnapshotError::Corrupt("entity order"));
            }
            previous_entity = Some(id.0);
            let component_count = reader.count("components", MAX_COMPONENTS_PER_ENTITY)?;
            let mut components = Vec::with_capacity(component_count);
            let mut previous_type = None;
            for _ in 0..component_count {
                let type_id = StableTypeId::new(reader.u32()?);
                if previous_type.is_some_and(|previous| type_id.get() <= previous) {
                    return Err(SnapshotError::Corrupt("component order"));
                }
                previous_type = Some(type_id.get());
                let version = reader.u32()?;
                let field_count = reader.count("fields", MAX_FIELDS_PER_COMPONENT)?;
                let mut fields = Vec::with_capacity(field_count);
                let mut previous_field = None;
                for _ in 0..field_count {
                    let field_id = FieldId::new(reader.u32()?);
                    if previous_field.is_some_and(|previous| field_id.get() <= previous) {
                        return Err(SnapshotError::Corrupt("field order"));
                    }
                    previous_field = Some(field_id.get());
                    let tag = reader.u8()?;
                    let length = reader.u32()? as usize;
                    if length > MAX_FIELD_BYTES {
                        return Err(SnapshotError::OverBudget("field payload"));
                    }
                    let value = match tag {
                        0 => {
                            if length != 4 {
                                return Err(SnapshotError::Corrupt("i32 payload length"));
                            }
                            let raw: [u8; 4] = reader
                                .take(4)?
                                .try_into()
                                .map_err(|_| SnapshotError::Corrupt("i32 payload"))?;
                            FieldValue::I32(i32::from_le_bytes(raw))
                        }
                        1 => {
                            if length != 1 {
                                return Err(SnapshotError::Corrupt("bool payload length"));
                            }
                            match reader.u8()? {
                                0 => FieldValue::Bool(false),
                                1 => FieldValue::Bool(true),
                                _ => return Err(SnapshotError::Corrupt("bool payload")),
                            }
                        }
                        tag => FieldValue::Raw {
                            tag,
                            payload: reader.take(length)?.to_vec(),
                        },
                    };
                    fields.push(FieldSnapshot { field_id, value });
                }
                components.push(ComponentSnapshot {
                    type_id,
                    version,
                    fields,
                });
            }
            entities.push(EntitySnapshot { id, components });
        }

        let timer_count = reader.count("rule timers", MAX_RULE_TIMERS)?;
        let mut rule_timers = Vec::with_capacity(timer_count);
        let mut previous_timer: Option<(u64, String)> = None;
        for _ in 0..timer_count {
            let entity = StableEntityId(reader.u64()?);
            let name_bytes = read_bytes(&mut reader, MAX_RULE_NAME_BYTES, "rule name")?;
            let rule = String::from_utf8(name_bytes.to_vec())
                .map_err(|_| SnapshotError::Corrupt("rule name UTF-8"))?;
            let remaining_ticks = reader.u32()?;
            if let Some((previous_entity, previous_rule)) = &previous_timer {
                if (entity.0, rule.as_str()) <= (*previous_entity, previous_rule.as_str()) {
                    return Err(SnapshotError::Corrupt("timer order"));
                }
            }
            previous_timer = Some((entity.0, rule.clone()));
            rule_timers.push(RuleTimer {
                entity,
                rule,
                remaining_ticks,
            });
        }
        let entered_count = reader.count("rule entered", MAX_RULE_ENTERED)?;
        let mut entered = Vec::with_capacity(entered_count);
        let mut previous_entered: Option<(u64, String)> = None;
        for _ in 0..entered_count {
            let entity = StableEntityId(reader.u64()?);
            let name_bytes = read_bytes(&mut reader, MAX_RULE_NAME_BYTES, "rule name")?;
            let rule = String::from_utf8(name_bytes.to_vec())
                .map_err(|_| SnapshotError::Corrupt("rule name UTF-8"))?;
            if let Some((previous_entity, previous_rule)) = &previous_entered {
                if (entity.0, rule.as_str()) <= (*previous_entity, previous_rule.as_str()) {
                    return Err(SnapshotError::Corrupt("entered order"));
                }
            }
            previous_entered = Some((entity.0, rule.clone()));
            entered.push(RuleEntered { entity, rule });
        }
        if reader.remaining() != 0 {
            return Err(SnapshotError::TrailingBytes);
        }
        let snapshot = Self {
            tick,
            fixed_hz,
            next_entity_id,
            definition,
            modules,
            entities,
            rule_timers,
            entered,
        };
        snapshot.validate()?;
        Ok(snapshot)
    }
}

fn validate_module_id(id: &str) -> Result<(), SnapshotError> {
    if id.is_empty() {
        return Err(SnapshotError::Invalid("模块 ID 不能为空".into()));
    }
    if id.len() > MAX_MODULE_ID_BYTES {
        return Err(SnapshotError::OverBudget("module id"));
    }
    let Some((namespace, name)) = id.split_once(':') else {
        return Err(SnapshotError::Invalid(format!(
            "模块 ID {id} 必须为 命名空间:名字"
        )));
    };
    let namespace_ok = !namespace.is_empty()
        && namespace.len() <= 64
        && namespace
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'));
    let name_bytes = name.as_bytes();
    let name_ok = !name_bytes.is_empty()
        && name_bytes.len() <= 64
        && name_bytes[0].is_ascii_lowercase()
        && name_bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_');
    if !namespace_ok || !name_ok {
        return Err(SnapshotError::Invalid(format!("非法模块 ID {id}")));
    }
    Ok(())
}

fn put_count(writer: &mut Writer, count: usize, what: &'static str) -> Result<(), SnapshotError> {
    let count = u32::try_from(count).map_err(|_| SnapshotError::OverBudget(what))?;
    writer.u32(count)
}

fn put_bytes(
    writer: &mut Writer,
    bytes: &[u8],
    limit: usize,
    what: &'static str,
) -> Result<(), SnapshotError> {
    if bytes.len() > limit {
        return Err(SnapshotError::OverBudget(what));
    }
    let length = u32::try_from(bytes.len()).map_err(|_| SnapshotError::OverBudget(what))?;
    writer.u32(length)?;
    writer.bytes(bytes)
}

fn read_bytes<'a>(
    reader: &mut Reader<'a>,
    limit: usize,
    what: &'static str,
) -> Result<&'a [u8], SnapshotError> {
    let length = reader.u32()? as usize;
    if length > limit {
        return Err(SnapshotError::OverBudget(what));
    }
    reader.take(length)
}

#[derive(Default)]
struct Writer {
    out: Vec<u8>,
}

impl Writer {
    fn bytes(&mut self, bytes: &[u8]) -> Result<(), SnapshotError> {
        let end = self
            .out
            .len()
            .checked_add(bytes.len())
            .ok_or(SnapshotError::Overflow("encoded length"))?;
        if end > MAX_ENCODED_BYTES {
            return Err(SnapshotError::OverBudget("encoded snapshot"));
        }
        self.out.extend_from_slice(bytes);
        Ok(())
    }

    fn u8(&mut self, value: u8) -> Result<(), SnapshotError> {
        self.bytes(&[value])
    }

    fn u16(&mut self, value: u16) -> Result<(), SnapshotError> {
        self.bytes(&value.to_le_bytes())
    }

    fn u32(&mut self, value: u32) -> Result<(), SnapshotError> {
        self.bytes(&value.to_le_bytes())
    }

    fn u64(&mut self, value: u64) -> Result<(), SnapshotError> {
        self.bytes(&value.to_le_bytes())
    }
}

struct Reader<'a> {
    input: &'a [u8],
    position: usize,
}

impl<'a> Reader<'a> {
    fn new(input: &'a [u8]) -> Self {
        Self { input, position: 0 }
    }

    fn remaining(&self) -> usize {
        self.input.len().saturating_sub(self.position)
    }

    fn take(&mut self, length: usize) -> Result<&'a [u8], SnapshotError> {
        let end = self
            .position
            .checked_add(length)
            .ok_or(SnapshotError::Overflow("decode position"))?;
        let bytes = self
            .input
            .get(self.position..end)
            .ok_or(SnapshotError::Truncated)?;
        self.position = end;
        Ok(bytes)
    }

    fn count(&mut self, what: &'static str, limit: usize) -> Result<usize, SnapshotError> {
        let count = self.u32()? as usize;
        if count > limit {
            return Err(SnapshotError::OverBudget(what));
        }
        Ok(count)
    }

    fn u8(&mut self) -> Result<u8, SnapshotError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, SnapshotError> {
        let bytes: [u8; 2] = self
            .take(2)?
            .try_into()
            .map_err(|_| SnapshotError::Truncated)?;
        Ok(u16::from_le_bytes(bytes))
    }

    fn u32(&mut self) -> Result<u32, SnapshotError> {
        let bytes: [u8; 4] = self
            .take(4)?
            .try_into()
            .map_err(|_| SnapshotError::Truncated)?;
        Ok(u32::from_le_bytes(bytes))
    }

    fn u64(&mut self) -> Result<u64, SnapshotError> {
        let bytes: [u8; 8] = self
            .take(8)?
            .try_into()
            .map_err(|_| SnapshotError::Truncated)?;
        Ok(u64::from_le_bytes(bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> GlobalSnapshot {
        GlobalSnapshot {
            tick: 42,
            fixed_hz: 60,
            next_entity_id: 50,
            definition: b"incubator-def-v1".to_vec(),
            modules: vec![
                ModuleSnapshot {
                    id: "core:inventory".into(),
                    version: 2,
                    payload: vec![0x10, 0x20, 0x30],
                },
                ModuleSnapshot {
                    id: "lab:weather".into(),
                    version: 1,
                    payload: Vec::new(),
                },
            ],
            entities: vec![
                EntitySnapshot {
                    id: StableEntityId(7),
                    components: vec![
                        ComponentSnapshot {
                            type_id: StableTypeId::new(7001),
                            version: 2,
                            fields: vec![
                                FieldSnapshot {
                                    field_id: FieldId::new(1),
                                    value: FieldValue::I32(20_000),
                                },
                                FieldSnapshot {
                                    field_id: FieldId::new(2),
                                    value: FieldValue::Bool(true),
                                },
                                FieldSnapshot {
                                    field_id: FieldId::new(3),
                                    value: FieldValue::Raw {
                                        tag: 9,
                                        payload: vec![0xAA, 0xBB, 0xCC],
                                    },
                                },
                            ],
                        },
                        ComponentSnapshot {
                            type_id: StableTypeId::new(7002),
                            version: 1,
                            fields: vec![FieldSnapshot {
                                field_id: FieldId::new(1),
                                value: FieldValue::Bool(false),
                            }],
                        },
                    ],
                },
                EntitySnapshot {
                    id: StableEntityId(9),
                    components: vec![ComponentSnapshot {
                        type_id: StableTypeId::new(8000),
                        version: 3,
                        fields: vec![FieldSnapshot {
                            field_id: FieldId::new(1),
                            value: FieldValue::Raw {
                                tag: 7,
                                payload: vec![1, 2, 3, 4],
                            },
                        }],
                    }],
                },
            ],
            rule_timers: vec![
                RuleTimer {
                    entity: StableEntityId(7),
                    rule: "lab:heat".into(),
                    remaining_ticks: 5,
                },
                RuleTimer {
                    entity: StableEntityId(9),
                    rule: "lab:cool".into(),
                    remaining_ticks: 2,
                },
            ],
            entered: vec![
                RuleEntered {
                    entity: StableEntityId(7),
                    rule: "lab:enter".into(),
                },
                RuleEntered {
                    entity: StableEntityId(9),
                    rule: "lab:probe".into(),
                },
            ],
        }
    }

    #[test]
    fn roundtrip_is_deterministic_and_little_endian() {
        let snapshot = fixture();
        let bytes = snapshot.encode().unwrap();
        let decoded = GlobalSnapshot::decode(&bytes).unwrap();
        assert_eq!(decoded, snapshot);
        assert_eq!(decoded.encode().unwrap(), bytes);

        // 插入顺序无关，输出规范排序。
        let mut shuffled = snapshot.clone();
        shuffled.entities.reverse();
        for entity in &mut shuffled.entities {
            entity.components.reverse();
            for component in &mut entity.components {
                component.fields.reverse();
            }
        }
        shuffled.modules.reverse();
        shuffled.rule_timers.reverse();
        shuffled.entered.reverse();
        assert_eq!(shuffled.encode().unwrap(), bytes);
        let canonical = GlobalSnapshot::decode(&shuffled.encode().unwrap()).unwrap();
        assert_eq!(
            canonical
                .modules
                .iter()
                .map(|module| module.id.as_str())
                .collect::<Vec<_>>(),
            ["core:inventory", "lab:weather"]
        );
        assert_eq!(canonical.entities[0].id, StableEntityId(7));
        assert_eq!(canonical.entities[1].id, StableEntityId(9));
        assert_eq!(
            canonical.rule_timers,
            vec![
                RuleTimer {
                    entity: StableEntityId(7),
                    rule: "lab:heat".into(),
                    remaining_ticks: 5
                },
                RuleTimer {
                    entity: StableEntityId(9),
                    rule: "lab:cool".into(),
                    remaining_ticks: 2
                }
            ]
        );
        assert_eq!(
            canonical.entered,
            vec![
                RuleEntered {
                    entity: StableEntityId(7),
                    rule: "lab:enter".into()
                },
                RuleEntered {
                    entity: StableEntityId(9),
                    rule: "lab:probe".into()
                }
            ]
        );

        // 显式小端边界。
        assert!(bytes
            .windows(4)
            .any(|window| window == 20_000i32.to_le_bytes()));
        assert!(bytes.windows(8).any(|window| window == 42u64.to_le_bytes()));
        assert!(bytes.windows(4).any(|window| window == 60u32.to_le_bytes()));
    }

    #[test]
    fn validation_rejects_bad_ids_timers_references_and_budgets() {
        let base = fixture();
        type InvalidCase = (&'static str, fn(&mut GlobalSnapshot));
        let cases: Vec<InvalidCase> = vec![
            ("fixed_hz=0", |snapshot| snapshot.fixed_hz = 0),
            ("next_entity_id=0", |snapshot| snapshot.next_entity_id = 0),
            ("next_entity_id<=max", |snapshot| {
                snapshot.next_entity_id = 9
            }),
            ("empty definition", |snapshot| snapshot.definition.clear()),
            ("definition budget", |snapshot| {
                snapshot.definition = vec![0; MAX_DEFINITION_BYTES + 1];
            }),
            ("duplicate module id", |snapshot| {
                snapshot.modules[1].id = snapshot.modules[0].id.clone();
            }),
            ("module id without namespace", |snapshot| {
                snapshot.modules[0].id = "inventory".into();
            }),
            ("module id empty namespace", |snapshot| {
                snapshot.modules[0].id = ":inventory".into();
            }),
            ("module id empty name", |snapshot| {
                snapshot.modules[0].id = "lab:".into();
            }),
            ("module id uppercase name", |snapshot| {
                snapshot.modules[0].id = "lab:Weather".into();
            }),
            ("module id extra colon", |snapshot| {
                snapshot.modules[0].id = "lab:a:b".into();
            }),
            ("module id control char", |snapshot| {
                snapshot.modules[0].id = "lab:a\nb".into();
            }),
            ("module id budget", |snapshot| {
                snapshot.modules[0].id = format!("{}:a", "a".repeat(MAX_MODULE_ID_BYTES));
            }),
            ("module version zero", |snapshot| {
                snapshot.modules[0].version = 0;
            }),
            ("module payload budget", |snapshot| {
                snapshot.modules[0].payload = vec![0; MAX_MODULE_PAYLOAD_BYTES + 1];
            }),
            ("module total payload budget", |snapshot| {
                let chunk = MAX_TOTAL_MODULE_PAYLOAD_BYTES / 2 + 1;
                snapshot.modules = (0..3)
                    .map(|index| ModuleSnapshot {
                        id: format!("lab:module_{index}"),
                        version: 1,
                        payload: vec![0; chunk],
                    })
                    .collect();
            }),
            ("too many modules", |snapshot| {
                snapshot.modules = (0..=MAX_MODULES)
                    .map(|index| ModuleSnapshot {
                        id: format!("lab:module_{index}"),
                        version: 1,
                        payload: Vec::new(),
                    })
                    .collect();
            }),
            ("zero entity id", |snapshot| {
                snapshot.entities[0].id = StableEntityId(0);
            }),
            ("duplicate entity id", |snapshot| {
                snapshot.entities[1].id = StableEntityId(7);
            }),
            ("zero component type", |snapshot| {
                snapshot.entities[0].components[0].type_id = StableTypeId::INVALID;
            }),
            ("zero component version", |snapshot| {
                snapshot.entities[0].components[0].version = 0;
            }),
            ("duplicate component type", |snapshot| {
                snapshot.entities[0].components[1].type_id = StableTypeId::new(7001);
            }),
            ("zero field id", |snapshot| {
                snapshot.entities[0].components[0].fields[0].field_id = FieldId::new(0);
            }),
            ("duplicate field id", |snapshot| {
                snapshot.entities[0].components[0].fields[1].field_id = FieldId::new(1);
            }),
            ("raw tag collides with typed tag", |snapshot| {
                snapshot.entities[0].components[0].fields[0].value = FieldValue::Raw {
                    tag: 1,
                    payload: vec![1],
                };
            }),
            ("field payload budget", |snapshot| {
                snapshot.entities[0].components[0].fields[2].value = FieldValue::Raw {
                    tag: 9,
                    payload: vec![0; MAX_FIELD_BYTES + 1],
                };
            }),
            ("zero remaining_ticks", |snapshot| {
                snapshot.rule_timers[0].remaining_ticks = 0;
            }),
            ("timer missing entity", |snapshot| {
                snapshot.rule_timers[0].entity = StableEntityId(123);
            }),
            ("duplicate timer", |snapshot| {
                snapshot.rule_timers[1].entity = StableEntityId(7);
                snapshot.rule_timers[1].rule = "lab:heat".into();
            }),
            ("empty rule name", |snapshot| {
                snapshot.rule_timers[0].rule.clear();
            }),
            ("timer tick overflow", |snapshot| {
                snapshot.tick = u64::MAX;
                snapshot.rule_timers[0].remaining_ticks = 1;
            }),
            ("remaining_ticks over MAX_TICKS", |snapshot| {
                snapshot.rule_timers[0].remaining_ticks = MAX_TICKS + 1;
            }),
            ("rule name budget", |snapshot| {
                snapshot.rule_timers[0].rule = "a".repeat(MAX_RULE_NAME_BYTES + 1);
            }),
            ("entered missing entity", |snapshot| {
                snapshot.entered[0].entity = StableEntityId(123);
            }),
            ("duplicate entered", |snapshot| {
                snapshot.entered[1] = snapshot.entered[0].clone();
            }),
            ("entered conflicts with timer", |snapshot| {
                snapshot.entered[0].rule = "lab:heat".into();
            }),
            ("entered empty rule name", |snapshot| {
                snapshot.entered[0].rule.clear();
            }),
            ("entered rule name budget", |snapshot| {
                snapshot.entered[0].rule = "a".repeat(MAX_RULE_NAME_BYTES + 1);
            }),
            ("too many entered", |snapshot| {
                snapshot.entered = vec![
                    RuleEntered {
                        entity: StableEntityId(7),
                        rule: "lab:enter".into(),
                    };
                    MAX_RULE_ENTERED + 1
                ];
            }),
            ("too many entities", |snapshot| {
                snapshot.next_entity_id = MAX_ENTITIES as u64 + 10;
                snapshot.entities = (1..=MAX_ENTITIES as u64 + 1)
                    .map(|id| EntitySnapshot {
                        id: StableEntityId(id),
                        components: Vec::new(),
                    })
                    .collect();
                snapshot.rule_timers.clear();
                snapshot.entered.clear();
            }),
        ];
        for (name, mutate) in cases {
            let mut snapshot = base.clone();
            mutate(&mut snapshot);
            assert!(snapshot.validate().is_err(), "{name}");
            assert!(snapshot.encode().is_err(), "{name}");
        }

        assert_eq!(MAX_RULE_NAME_BYTES, 64 + 1 + 64);
        let mut max_name = base.clone();
        max_name.rule_timers[0].rule = format!("{}:{}", "a".repeat(64), "b".repeat(64));
        assert_eq!(max_name.rule_timers[0].rule.len(), MAX_RULE_NAME_BYTES);
        assert!(max_name.validate().is_ok());
        assert!(max_name.encode().is_ok());

        let mut max_module = base.clone();
        max_module.modules[0].id = format!("{}:{}", "a".repeat(64), "b".repeat(64));
        assert_eq!(max_module.modules[0].id.len(), MAX_MODULE_ID_BYTES);
        assert!(max_module.validate().is_ok());
        let bytes = max_module.encode().unwrap();
        assert_eq!(GlobalSnapshot::decode(&bytes).unwrap(), max_module);

        // MAX_TICKS 限制 remaining_ticks，而不是绝对到期步；大 tick 必须能往返。
        let mut late_tick = base;
        late_tick.tick = u64::from(MAX_TICKS) * 1000;
        late_tick.rule_timers[0].remaining_ticks = MAX_TICKS;
        let bytes = late_tick.encode().unwrap();
        assert_eq!(GlobalSnapshot::decode(&bytes).unwrap(), late_tick);
    }

    #[test]
    fn decode_rejects_malformed_truncated_trailing_and_budget() {
        let snapshot = fixture();
        let bytes = snapshot.encode().unwrap();

        let mut bad_magic = bytes.clone();
        bad_magic[0] ^= 0xFF;
        assert_eq!(
            GlobalSnapshot::decode(&bad_magic).unwrap_err(),
            SnapshotError::Corrupt("magic")
        );

        for old in [1u16, 2] {
            let mut old_version = bytes.clone();
            old_version[8..10].copy_from_slice(&old.to_le_bytes());
            assert_eq!(
                GlobalSnapshot::decode(&old_version).unwrap_err(),
                SnapshotError::UnsupportedVersion(old)
            );
        }
        let mut bad_version = bytes.clone();
        bad_version[8..10].copy_from_slice(&4u16.to_le_bytes());
        assert_eq!(
            GlobalSnapshot::decode(&bad_version).unwrap_err(),
            SnapshotError::UnsupportedVersion(4)
        );

        for cut in [0, 4, 8, 12, bytes.len() - 1] {
            assert!(matches!(
                GlobalSnapshot::decode(&bytes[..cut]),
                Err(SnapshotError::Truncated)
            ));
        }

        let mut trailing = bytes.clone();
        trailing.push(0);
        assert_eq!(
            GlobalSnapshot::decode(&trailing).unwrap_err(),
            SnapshotError::TrailingBytes
        );

        let mut bad_bool = bytes.clone();
        let position = bad_bool
            .windows(10)
            .position(|window| window == [2, 0, 0, 0, 1, 1, 0, 0, 0, 1])
            .expect("fixture bool field");
        bad_bool[position + 9] = 2;
        assert_eq!(
            GlobalSnapshot::decode(&bad_bool).unwrap_err(),
            SnapshotError::Corrupt("bool payload")
        );

        let mut zero_entity = bytes.clone();
        let definition_len = snapshot.definition.len();
        let modules_offset = 8 + 2 + 8 + 4 + 8 + 4 + definition_len;
        let modules_len: usize = 4 + snapshot
            .modules
            .iter()
            .map(|module| 4 + module.id.len() + 4 + 4 + module.payload.len())
            .sum::<usize>();
        let entity_id_offset = modules_offset + modules_len + 4;
        zero_entity[entity_id_offset..entity_id_offset + 8].copy_from_slice(&0u64.to_le_bytes());
        assert!(matches!(
            GlobalSnapshot::decode(&zero_entity),
            Err(SnapshotError::Invalid(_))
        ));

        assert_eq!(
            GlobalSnapshot::decode(&vec![0; MAX_ENCODED_BYTES + 1]).unwrap_err(),
            SnapshotError::OverBudget("encoded snapshot")
        );
    }

    #[test]
    fn decode_rejects_malformed_and_out_of_order_module_records() {
        let snapshot = fixture();
        let bytes = snapshot.encode().unwrap();
        let modules_offset = 8 + 2 + 8 + 4 + 8 + 4 + snapshot.definition.len();
        let first_start = modules_offset + 4;
        let first_id_len = snapshot.modules[0].id.len();
        let first_len = 4 + first_id_len + 4 + 4 + snapshot.modules[0].payload.len();
        let second_len =
            4 + snapshot.modules[1].id.len() + 4 + 4 + snapshot.modules[1].payload.len();

        // 非法模块 ID 长度 / 负载长度预算。
        let mut oversized_id = bytes.clone();
        oversized_id[first_start..first_start + 4]
            .copy_from_slice(&((MAX_MODULE_ID_BYTES as u32) + 1).to_le_bytes());
        assert_eq!(
            GlobalSnapshot::decode(&oversized_id).unwrap_err(),
            SnapshotError::OverBudget("module id")
        );

        let payload_len_offset = first_start + 4 + first_id_len + 4;
        let mut oversized_payload = bytes.clone();
        oversized_payload[payload_len_offset..payload_len_offset + 4]
            .copy_from_slice(&((MAX_MODULE_PAYLOAD_BYTES as u32) + 1).to_le_bytes());
        assert_eq!(
            GlobalSnapshot::decode(&oversized_payload).unwrap_err(),
            SnapshotError::OverBudget("module payload")
        );

        let mut oversized_count = bytes.clone();
        oversized_count[modules_offset..modules_offset + 4]
            .copy_from_slice(&((MAX_MODULES as u32) + 1).to_le_bytes());
        assert_eq!(
            GlobalSnapshot::decode(&oversized_count).unwrap_err(),
            SnapshotError::OverBudget("modules")
        );

        // 模块 ID 非 UTF-8。
        let mut bad_utf8 = bytes.clone();
        bad_utf8[first_start + 4] = 0xFF;
        assert_eq!(
            GlobalSnapshot::decode(&bad_utf8).unwrap_err(),
            SnapshotError::Corrupt("module id UTF-8")
        );

        // 零版本在完整解码后的语义校验阶段拒绝。
        let version_offset = first_start + 4 + first_id_len;
        let mut zero_version = bytes.clone();
        zero_version[version_offset..version_offset + 4].copy_from_slice(&0u32.to_le_bytes());
        assert!(matches!(
            GlobalSnapshot::decode(&zero_version),
            Err(SnapshotError::Invalid(_))
        ));

        // 模块记录乱序必须拒绝，而不是在解码时悄悄重排。
        let mut swapped = bytes.clone();
        let first = bytes[first_start..first_start + first_len].to_vec();
        let second = bytes[first_start + first_len..first_start + first_len + second_len].to_vec();
        swapped[first_start..first_start + first_len].copy_from_slice(&second);
        swapped[first_start + first_len..first_start + first_len + second_len]
            .copy_from_slice(&first);
        assert_eq!(
            GlobalSnapshot::decode(&swapped).unwrap_err(),
            SnapshotError::Corrupt("module order")
        );

        // 截断在模块段内部。
        for cut in [
            modules_offset,
            modules_offset + 2,
            first_start,
            first_start + 3,
            first_start + 5,
        ] {
            assert_eq!(
                GlobalSnapshot::decode(&bytes[..cut]).unwrap_err(),
                SnapshotError::Truncated
            );
        }
    }
}
