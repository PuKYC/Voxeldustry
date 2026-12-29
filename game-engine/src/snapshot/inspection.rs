//! §8.2 只读快照检查：不创建 `World`、不执行规则、不授予写槽权限。
//!
//! 本模块只消费已解码的 [`GlobalSnapshot`] 与冻结定义 [`FrozenDefinition`]，
//! 报告未知组件、已知组件里的未知字段（包括标签 0/1 的 `i32`/`bool`）、
//! 组件/模块版本差异、缺失必需字段与模块、未知模块以及定义标识差异。
//! 所有发现项都保留原始记录，并给出 schema 层面兼容性判断；该判断不能替代
//! 完整权威恢复校验（固定步、运行时预算、规则计时主体与 World 状态等仍由恢复路径检查）。
//!
//! [`InspectionReport::canonical_bytes`] 通过 `GlobalSnapshot::encode` 生成内存
//! 规范编码，未知组件、未知字段（含原始标签）与未知模块记录无损保留。
//! [`inspect_slot_read_only`] 复用槽位模块的只读入口打开现有专用槽位，不创建目录、
//! 标记、锁文件或临时文件；损坏的原槽位与数据字节不会被修改或覆盖。

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;

use crate::definition::{
    ComponentDefinition, FieldDefinition, FieldId, FrozenDefinition, ValueType,
};
use crate::identity::StableEntityId;
use crate::ids::StableTypeId;

use super::slot::{SlotError, SlotInfo};
use super::{
    ComponentSnapshot, EntitySnapshot, FieldSnapshot, FieldValue, GlobalSnapshot, ModuleSnapshot,
    SnapshotError,
};

/// 快照字段在编码中的显式类型标签。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldKind {
    /// 标签 0：小端 `i32`（负载长度 4）。
    I32,
    /// 标签 1：`bool`（负载长度 1，取值 0/1）。
    Bool,
    /// 未知标签：保留原始负载（标签不得为 0/1）。
    Raw(u8),
}

impl FieldKind {
    /// 从快照字段值取得显式标签类别。
    #[must_use]
    pub fn from_value(value: &FieldValue) -> Self {
        match value {
            FieldValue::I32(_) => Self::I32,
            FieldValue::Bool(_) => Self::Bool,
            FieldValue::Raw { tag, .. } => Self::Raw(*tag),
        }
    }

    /// 对应二进制编码中的单字节标签。
    #[must_use]
    pub const fn tag(self) -> u8 {
        match self {
            Self::I32 => 0,
            Self::Bool => 1,
            Self::Raw(tag) => tag,
        }
    }
}

/// 调用方对快照外部依赖的只读检查预期。
///
/// `modules` 同时描述已知模块集合与必需模块；未出现在此列表中的快照模块会被
/// 报告为未知模块。缺失且 `required == true` 的模块会被报告为缺少必需模块。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InspectionExpectations {
    /// 期望的快照定义标识字节；为 `None` 时仅校验组件/模块结构。
    pub expected_definition: Option<Vec<u8>>,
    /// 已知模块及其期望版本/必需性。
    pub modules: Vec<ModuleExpectation>,
}

impl InspectionExpectations {
    /// 空预期：不限制定义标识，也不声明任何已知模块。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 设置期望的定义标识字节。
    #[must_use]
    pub fn with_expected_definition(mut self, definition: impl Into<Vec<u8>>) -> Self {
        self.expected_definition = Some(definition.into());
        self
    }

    /// 追加一个已知模块预期。
    #[must_use]
    pub fn with_module(mut self, module: ModuleExpectation) -> Self {
        self.modules.push(module);
        self
    }
}

/// 单个已知模块的期望版本与必需性。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleExpectation {
    /// 稳定模块 ID（`命名空间:名字`）。
    pub id: String,
    /// 当前定义支持的模块版本。
    pub version: u32,
    /// 快照缺少此模块时是否视为 schema 不兼容。
    pub required: bool,
}

impl ModuleExpectation {
    /// 必需模块预期。
    #[must_use]
    pub fn required(id: impl Into<String>, version: u32) -> Self {
        Self {
            id: id.into(),
            version,
            required: true,
        }
    }

    /// 可选已知模块预期；存在但版本不一致仍会报告版本差异。
    #[must_use]
    pub fn optional(id: impl Into<String>, version: u32) -> Self {
        Self {
            id: id.into(),
            version,
            required: false,
        }
    }
}

/// 只读检查发现的问题。任意问题都会使快照与当前定义 schema 不兼容。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InspectionIssue {
    /// 实体携带了当前冻结定义未声明的组件类型；原记录完整保留。
    UnknownComponent {
        entity: StableEntityId,
        type_id: StableTypeId,
        version: u32,
    },
    /// 已知组件的记录版本与冻结定义不同。
    ComponentVersionMismatch {
        entity: StableEntityId,
        type_id: StableTypeId,
        expected: u32,
        actual: u32,
    },
    /// 已知组件包含冻结定义未声明的字段；原始标签与负载完整保留。
    UnknownField {
        entity: StableEntityId,
        type_id: StableTypeId,
        field: FieldId,
        kind: FieldKind,
    },
    /// 已知组件缺少冻结定义声明的字段。
    MissingField {
        entity: StableEntityId,
        type_id: StableTypeId,
        field: FieldId,
    },
    /// 已知字段的标签/值与冻结定义类型不匹配。
    FieldTypeMismatch {
        entity: StableEntityId,
        type_id: StableTypeId,
        field: FieldId,
        expected: ValueType,
        actual: FieldKind,
    },
    /// 已知 `i32` 字段超出冻结定义范围。
    FieldOutOfRange {
        entity: StableEntityId,
        type_id: StableTypeId,
        field: FieldId,
        value: i32,
        min: Option<i32>,
        max: Option<i32>,
    },
    /// 快照包含未在预期中声明的模块；原负载完整保留。
    UnknownModule { id: String, version: u32 },
    /// 快照缺少预期中必需的模块。
    MissingRequiredModule { id: String, expected_version: u32 },
    /// 已知模块的版本与预期不同。
    ModuleVersionMismatch {
        id: String,
        expected: u32,
        actual: u32,
    },
    /// 快照定义标识字节与调用方提供的期望不一致。
    DefinitionMismatch { expected: Vec<u8>, actual: Vec<u8> },
}

impl InspectionIssue {
    /// 当前接口不提供隐式忽略策略，因此所有发现项都使 schema 不兼容。
    #[must_use]
    pub const fn blocks_schema_compatibility(&self) -> bool {
        true
    }
}

impl fmt::Display for InspectionIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownComponent {
                entity,
                type_id,
                version,
            } => write!(
                f,
                "实体 {} 含未知组件 {type_id}（版本 {version}）",
                entity.0
            ),
            Self::ComponentVersionMismatch {
                entity,
                type_id,
                expected,
                actual,
            } => write!(
                f,
                "实体 {} 组件 {type_id} 版本不匹配：期望 {expected}，实际 {actual}",
                entity.0
            ),
            Self::UnknownField {
                entity,
                type_id,
                field,
                kind,
            } => write!(
                f,
                "实体 {} 组件 {type_id} 含未知字段 {field}（标签 {}）",
                entity.0,
                kind.tag()
            ),
            Self::MissingField {
                entity,
                type_id,
                field,
            } => write!(f, "实体 {} 组件 {type_id} 缺少必需字段 {field}", entity.0),
            Self::FieldTypeMismatch {
                entity,
                type_id,
                field,
                expected,
                actual,
            } => write!(
                f,
                "实体 {} 组件 {type_id} 字段 {field} 类型不匹配：期望 {expected:?}，实际标签 {}",
                entity.0,
                actual.tag()
            ),
            Self::FieldOutOfRange {
                entity,
                type_id,
                field,
                value,
                min,
                max,
            } => write!(
                f,
                "实体 {} 组件 {type_id} 字段 {field} 值 {value} 超出范围 [{min:?}, {max:?}]",
                entity.0
            ),
            Self::UnknownModule { id, version } => {
                write!(f, "未知模块 {id}（版本 {version}）")
            }
            Self::MissingRequiredModule {
                id,
                expected_version,
            } => write!(f, "缺少必需模块 {id}（期望版本 {expected_version}）"),
            Self::ModuleVersionMismatch {
                id,
                expected,
                actual,
            } => write!(f, "模块 {id} 版本不匹配：期望 {expected}，实际 {actual}"),
            Self::DefinitionMismatch { expected, actual } => write!(
                f,
                "快照定义标识不匹配：期望 {} 字节，实际 {} 字节",
                expected.len(),
                actual.len()
            ),
        }
    }
}

/// 只读检查结果；保留完整快照、发现项与无损规范编码字节。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InspectionReport {
    /// 原始逻辑快照，未经裁剪；未知组件/字段/模块均原样保留。
    pub snapshot: GlobalSnapshot,
    /// 按稳定次序排列的检查发现项。
    pub issues: Vec<InspectionIssue>,
    /// 通过 `GlobalSnapshot::encode` 生成的内存规范编码。
    pub canonical_bytes: Vec<u8>,
}

impl InspectionReport {
    /// 仅表示与当前冻结定义、定义标识和模块预期在 schema 层面兼容。
    ///
    /// 该结果不包含完整权威恢复预检；调用方仍须执行权威恢复路径的全部校验。
    #[must_use]
    pub fn schema_compatible(&self) -> bool {
        self.issues.is_empty()
    }

    /// 使 schema 不兼容的问题迭代器。
    pub fn blocking_issues(&self) -> impl Iterator<Item = &InspectionIssue> {
        self.issues
            .iter()
            .filter(|issue| issue.blocks_schema_compatibility())
    }
}

/// 只读打开现有槽位后得到的检查结果；不持有写权限。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InspectedSlot {
    /// 被检查代次的槽位信息。
    pub info: SlotInfo,
    /// 对当前代快照的只读检查报告。
    pub report: InspectionReport,
}

/// 内存规范编码：完整保留未知组件、未知字段与未知模块记录。
pub fn canonical_encode(snapshot: &GlobalSnapshot) -> Result<Vec<u8>, SnapshotError> {
    snapshot.encode()
}

/// 校验并解码真实格式字节，再执行只读检查；不修改输入字节。
pub fn inspect_encoded(
    bytes: &[u8],
    definition: &FrozenDefinition,
    expectations: &InspectionExpectations,
) -> Result<InspectionReport, SnapshotError> {
    let snapshot = GlobalSnapshot::decode(bytes)?;
    inspect_snapshot(&snapshot, definition, expectations)
}

/// 校验内存快照并对照冻结定义生成只读检查报告与内存规范编码。
pub fn inspect_snapshot(
    snapshot: &GlobalSnapshot,
    definition: &FrozenDefinition,
    expectations: &InspectionExpectations,
) -> Result<InspectionReport, SnapshotError> {
    snapshot.validate()?;
    let canonical_bytes = snapshot.encode()?;
    let mut issues = Vec::new();

    if let Some(expected) = &expectations.expected_definition {
        if snapshot.definition != *expected {
            issues.push(InspectionIssue::DefinitionMismatch {
                expected: expected.clone(),
                actual: snapshot.definition.clone(),
            });
        }
    }

    let components: BTreeMap<u32, &ComponentDefinition> = definition
        .components()
        .map(|component| (component.type_id.get(), component))
        .collect();

    let mut entities: Vec<&EntitySnapshot> = snapshot.entities.iter().collect();
    entities.sort_by_key(|entity| entity.id.0);
    for entity in entities {
        let mut entity_components: Vec<&ComponentSnapshot> = entity.components.iter().collect();
        entity_components.sort_by_key(|component| component.type_id.get());
        for component in entity_components {
            let Some(definition_component) = components.get(&component.type_id.get()) else {
                issues.push(InspectionIssue::UnknownComponent {
                    entity: entity.id,
                    type_id: component.type_id,
                    version: component.version,
                });
                continue;
            };
            if component.version != definition_component.version {
                issues.push(InspectionIssue::ComponentVersionMismatch {
                    entity: entity.id,
                    type_id: component.type_id,
                    expected: definition_component.version,
                    actual: component.version,
                });
            }

            let fields_definition: BTreeMap<u32, &FieldDefinition> = definition_component
                .fields
                .values()
                .map(|field| (field.id.get(), field))
                .collect();
            let mut present_fields = BTreeSet::new();
            let mut component_fields: Vec<&FieldSnapshot> = component.fields.iter().collect();
            component_fields.sort_by_key(|field| field.field_id.get());
            for field in component_fields {
                present_fields.insert(field.field_id.get());
                let kind = FieldKind::from_value(&field.value);
                let Some(definition_field) = fields_definition.get(&field.field_id.get()) else {
                    issues.push(InspectionIssue::UnknownField {
                        entity: entity.id,
                        type_id: component.type_id,
                        field: field.field_id,
                        kind,
                    });
                    continue;
                };
                if !field_matches(definition_field.value_type, &field.value) {
                    issues.push(InspectionIssue::FieldTypeMismatch {
                        entity: entity.id,
                        type_id: component.type_id,
                        field: field.field_id,
                        expected: definition_field.value_type,
                        actual: kind,
                    });
                    continue;
                }
                if let FieldValue::I32(value) = field.value {
                    let below_min = definition_field.min.is_some_and(|min| value < min);
                    let above_max = definition_field.max.is_some_and(|max| value > max);
                    if below_min || above_max {
                        issues.push(InspectionIssue::FieldOutOfRange {
                            entity: entity.id,
                            type_id: component.type_id,
                            field: field.field_id,
                            value,
                            min: definition_field.min,
                            max: definition_field.max,
                        });
                    }
                }
            }
            let mut defined_fields: Vec<&FieldDefinition> =
                definition_component.fields.values().collect();
            defined_fields.sort_by_key(|field| field.id.get());
            for definition_field in defined_fields {
                if !present_fields.contains(&definition_field.id.get()) {
                    issues.push(InspectionIssue::MissingField {
                        entity: entity.id,
                        type_id: component.type_id,
                        field: definition_field.id,
                    });
                }
            }
        }
    }

    let expected_modules: BTreeMap<&str, &ModuleExpectation> = expectations
        .modules
        .iter()
        .map(|module| (module.id.as_str(), module))
        .collect();
    let mut present_modules = BTreeSet::new();
    let mut modules: Vec<&ModuleSnapshot> = snapshot.modules.iter().collect();
    modules.sort_by(|left, right| left.id.cmp(&right.id));
    for module in modules {
        present_modules.insert(module.id.as_str());
        match expected_modules.get(module.id.as_str()) {
            None => issues.push(InspectionIssue::UnknownModule {
                id: module.id.clone(),
                version: module.version,
            }),
            Some(expectation) if expectation.version != module.version => {
                issues.push(InspectionIssue::ModuleVersionMismatch {
                    id: module.id.clone(),
                    expected: expectation.version,
                    actual: module.version,
                });
            }
            Some(_) => {}
        }
    }
    let mut expected_sorted: Vec<&ModuleExpectation> = expectations.modules.iter().collect();
    expected_sorted.sort_by(|left, right| left.id.cmp(&right.id));
    for expectation in expected_sorted {
        if expectation.required && !present_modules.contains(expectation.id.as_str()) {
            issues.push(InspectionIssue::MissingRequiredModule {
                id: expectation.id.clone(),
                expected_version: expectation.version,
            });
        }
    }

    Ok(InspectionReport {
        snapshot: snapshot.clone(),
        issues,
        canonical_bytes,
    })
}

fn field_matches(expected: ValueType, actual: &FieldValue) -> bool {
    matches!(
        (expected, actual),
        (ValueType::I32, FieldValue::I32(_)) | (ValueType::Bool, FieldValue::Bool(_))
    )
}

/// 只读打开现有槽位并检查当前代快照。
///
/// 复用槽位模块的既有只读入口，不创建目录、标记、锁或临时文件；
/// 非空且无槽位标记的目录（例如旧存档目录）返回 [`SlotError::NotDedicated`]。
/// 清单、长度、摘要或快照解码任何一步失败都会返回错误，且不会修改原文件。
pub fn inspect_slot_read_only(
    root: impl AsRef<Path>,
    definition: &FrozenDefinition,
    expectations: &InspectionExpectations,
) -> Result<Option<InspectedSlot>, SlotError> {
    let Some(loaded) = super::slot::SnapshotSlotStore::read_existing_current(root.as_ref())? else {
        return Ok(None);
    };
    let report = inspect_snapshot(&loaded.snapshot, definition, expectations)?;
    Ok(Some(InspectedSlot {
        info: SlotInfo {
            generation: loaded.generation,
            previous_generation: loaded.previous_generation,
        },
        report,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::{Access, Audience, FieldDefinition, FrozenDefinition};
    use crate::snapshot::{
        SlotError, SnapshotSlotStore, MAX_DEFINITION_BYTES, MAX_ENCODED_BYTES, MAX_FIELD_BYTES,
        MAX_MODULE_PAYLOAD_BYTES,
    };
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_root(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "voxeldustry-snapshot-inspection-{tag}-{}-{nanos}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn field_definition(
        id: u32,
        name: &str,
        value_type: ValueType,
        min: Option<i32>,
        max: Option<i32>,
    ) -> FieldDefinition {
        FieldDefinition {
            id: FieldId::new(id),
            name: name.to_string(),
            value_type,
            default: None,
            min,
            max,
            unit: None,
            audience: Audience::ServerOnly,
        }
    }

    fn definition() -> FrozenDefinition {
        let fields = BTreeMap::from([
            (
                "flag".to_string(),
                field_definition(2, "flag", ValueType::Bool, None, None),
            ),
            (
                "value".to_string(),
                field_definition(1, "value", ValueType::I32, Some(0), Some(100)),
            ),
        ]);
        let component = ComponentDefinition {
            id: "lab:thermal".to_string(),
            type_id: StableTypeId::new(7001),
            version: 2,
            persist: true,
            access: Access::ReadWrite,
            binding: None,
            fields,
        };
        FrozenDefinition::from_parts(
            BTreeMap::from([("lab:thermal".to_string(), component)]),
            BTreeMap::new(),
        )
    }

    fn clean_snapshot() -> GlobalSnapshot {
        GlobalSnapshot {
            tick: 12,
            fixed_hz: 60,
            next_entity_id: 10,
            definition: b"def-v1".to_vec(),
            modules: vec![ModuleSnapshot {
                id: "core:inventory".to_string(),
                version: 2,
                payload: vec![1, 2, 3],
            }],
            entities: vec![EntitySnapshot {
                id: StableEntityId(1),
                components: vec![ComponentSnapshot {
                    type_id: StableTypeId::new(7001),
                    version: 2,
                    fields: vec![
                        FieldSnapshot {
                            field_id: FieldId::new(1),
                            value: FieldValue::I32(42),
                        },
                        FieldSnapshot {
                            field_id: FieldId::new(2),
                            value: FieldValue::Bool(true),
                        },
                    ],
                }],
            }],
            rule_timers: Vec::new(),
            entered: Vec::new(),
        }
    }

    fn clean_expectations() -> InspectionExpectations {
        InspectionExpectations::new()
            .with_expected_definition(b"def-v1".to_vec())
            .with_module(ModuleExpectation::required("core:inventory", 2))
    }

    fn dir_snapshot(root: &Path) -> Vec<(String, Vec<u8>)> {
        let mut entries: Vec<(String, Vec<u8>)> = fs::read_dir(root)
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path();
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                (name, fs::read(&path).unwrap())
            })
            .collect();
        entries.sort_by(|left, right| left.0.cmp(&right.0));
        entries
    }

    #[test]
    fn report_roundtrips_real_format_and_preserves_unknown_records() {
        let definition = definition();
        let mut snapshot = clean_snapshot();
        snapshot.entities[0].components[0]
            .fields
            .push(FieldSnapshot {
                field_id: FieldId::new(3),
                value: FieldValue::I32(7),
            });
        snapshot.entities[0].components[0]
            .fields
            .push(FieldSnapshot {
                field_id: FieldId::new(4),
                value: FieldValue::Bool(false),
            });
        snapshot.entities[0].components[0]
            .fields
            .push(FieldSnapshot {
                field_id: FieldId::new(5),
                value: FieldValue::Raw {
                    tag: 9,
                    payload: vec![0xde, 0xad, 0xbe, 0xef],
                },
            });
        snapshot.entities.push(EntitySnapshot {
            id: StableEntityId(2),
            components: vec![ComponentSnapshot {
                type_id: StableTypeId::new(7002),
                version: 7,
                fields: vec![FieldSnapshot {
                    field_id: FieldId::new(9),
                    value: FieldValue::I32(99),
                }],
            }],
        });
        snapshot.entities.push(EntitySnapshot {
            id: StableEntityId(3),
            components: vec![ComponentSnapshot {
                type_id: StableTypeId::new(7001),
                version: 1,
                fields: vec![
                    FieldSnapshot {
                        field_id: FieldId::new(1),
                        value: FieldValue::I32(42),
                    },
                    FieldSnapshot {
                        field_id: FieldId::new(6),
                        value: FieldValue::Bool(true),
                    },
                ],
            }],
        });
        snapshot.modules.push(ModuleSnapshot {
            id: "lab:weather".to_string(),
            version: 4,
            payload: vec![0, 1, 2, 3],
        });
        let encoded = snapshot.encode().unwrap();

        let expectations = InspectionExpectations::new()
            .with_expected_definition(b"def-v1".to_vec())
            .with_module(ModuleExpectation::required("core:inventory", 2))
            .with_module(ModuleExpectation::required("core:missing", 1))
            .with_module(ModuleExpectation::optional("lab:optional", 3));

        let report = inspect_encoded(&encoded, &definition, &expectations).unwrap();
        assert_eq!(report.canonical_bytes, encoded);
        assert_eq!(
            GlobalSnapshot::decode(&report.canonical_bytes).unwrap(),
            report.snapshot
        );
        assert_eq!(report.snapshot.modules, snapshot.modules);
        assert_eq!(report.snapshot.entities, snapshot.entities);
        assert_eq!(canonical_encode(&snapshot).unwrap(), encoded);
        assert!(!report.schema_compatible());

        assert!(report.issues.contains(&InspectionIssue::UnknownField {
            entity: StableEntityId(1),
            type_id: StableTypeId::new(7001),
            field: FieldId::new(3),
            kind: FieldKind::I32,
        }));
        assert!(report.issues.contains(&InspectionIssue::UnknownField {
            entity: StableEntityId(1),
            type_id: StableTypeId::new(7001),
            field: FieldId::new(4),
            kind: FieldKind::Bool,
        }));
        assert!(report.issues.contains(&InspectionIssue::UnknownField {
            entity: StableEntityId(1),
            type_id: StableTypeId::new(7001),
            field: FieldId::new(5),
            kind: FieldKind::Raw(9),
        }));
        assert!(report.issues.contains(&InspectionIssue::UnknownComponent {
            entity: StableEntityId(2),
            type_id: StableTypeId::new(7002),
            version: 7,
        }));
        assert!(report
            .issues
            .contains(&InspectionIssue::ComponentVersionMismatch {
                entity: StableEntityId(3),
                type_id: StableTypeId::new(7001),
                expected: 2,
                actual: 1,
            }));
        assert!(report.issues.contains(&InspectionIssue::UnknownField {
            entity: StableEntityId(3),
            type_id: StableTypeId::new(7001),
            field: FieldId::new(6),
            kind: FieldKind::Bool,
        }));
        assert!(report.issues.contains(&InspectionIssue::MissingField {
            entity: StableEntityId(3),
            type_id: StableTypeId::new(7001),
            field: FieldId::new(2),
        }));
        assert!(report.issues.contains(&InspectionIssue::UnknownModule {
            id: "lab:weather".to_string(),
            version: 4,
        }));
        assert!(report
            .issues
            .contains(&InspectionIssue::MissingRequiredModule {
                id: "core:missing".to_string(),
                expected_version: 1,
            }));
        assert_eq!(report.blocking_issues().count(), report.issues.len());
    }

    #[test]
    fn clean_snapshot_is_schema_compatible_and_mismatches_block() {
        let definition = definition();
        let snapshot = clean_snapshot();
        let expectations = clean_expectations();
        let report =
            inspect_encoded(&snapshot.encode().unwrap(), &definition, &expectations).unwrap();
        assert!(report.issues.is_empty());
        assert!(report.schema_compatible());
        assert_eq!(report.canonical_bytes, snapshot.encode().unwrap());

        let mismatch_report = inspect_snapshot(
            &snapshot,
            &definition,
            &InspectionExpectations::new()
                .with_expected_definition(b"other-def".to_vec())
                .with_module(ModuleExpectation::required("core:inventory", 2)),
        )
        .unwrap();
        assert_eq!(
            mismatch_report.issues,
            vec![InspectionIssue::DefinitionMismatch {
                expected: b"other-def".to_vec(),
                actual: b"def-v1".to_vec(),
            }]
        );
        assert!(!mismatch_report.schema_compatible());

        let mut version_mismatch = snapshot.clone();
        version_mismatch.entities[0].components[0].version = 1;
        let report = inspect_snapshot(&version_mismatch, &definition, &expectations).unwrap();
        assert!(!report.schema_compatible());
        assert!(report
            .issues
            .iter()
            .any(|issue| matches!(issue, InspectionIssue::ComponentVersionMismatch { .. })));

        let mut missing_field = snapshot.clone();
        missing_field.entities[0].components[0].fields.pop();
        let report = inspect_snapshot(&missing_field, &definition, &expectations).unwrap();
        assert!(!report.schema_compatible());
        assert!(report.issues.contains(&InspectionIssue::MissingField {
            entity: StableEntityId(1),
            type_id: StableTypeId::new(7001),
            field: FieldId::new(2),
        }));

        let mut missing_module = snapshot.clone();
        missing_module.modules.clear();
        let report = inspect_snapshot(&missing_module, &definition, &expectations).unwrap();
        assert!(!report.schema_compatible());
        assert!(report
            .issues
            .contains(&InspectionIssue::MissingRequiredModule {
                id: "core:inventory".to_string(),
                expected_version: 2,
            }));
    }

    #[test]
    fn budget_rejections_leave_inputs_unchanged() {
        let definition = definition();
        let expectations = clean_expectations();

        let oversized = vec![0u8; MAX_ENCODED_BYTES + 1];
        assert!(matches!(
            inspect_encoded(&oversized, &definition, &expectations),
            Err(SnapshotError::OverBudget("encoded snapshot"))
        ));

        let mut snapshot = clean_snapshot();
        snapshot.entities[0].components[0]
            .fields
            .push(FieldSnapshot {
                field_id: FieldId::new(9),
                value: FieldValue::Raw {
                    tag: 9,
                    payload: vec![0; MAX_FIELD_BYTES + 1],
                },
            });
        let before = snapshot.clone();
        assert!(matches!(
            inspect_snapshot(&snapshot, &definition, &expectations),
            Err(SnapshotError::OverBudget("field payload"))
        ));
        assert_eq!(snapshot, before);
        assert!(matches!(
            canonical_encode(&snapshot),
            Err(SnapshotError::OverBudget("field payload"))
        ));

        let mut oversized_module = clean_snapshot();
        oversized_module.modules.push(ModuleSnapshot {
            id: "lab:huge".to_string(),
            version: 1,
            payload: vec![0; MAX_MODULE_PAYLOAD_BYTES + 1],
        });
        assert!(matches!(
            inspect_snapshot(&oversized_module, &definition, &expectations),
            Err(SnapshotError::OverBudget("module payload"))
        ));

        let mut oversized_definition = clean_snapshot();
        oversized_definition.definition = vec![0; MAX_DEFINITION_BYTES + 1];
        assert!(matches!(
            inspect_snapshot(&oversized_definition, &definition, &expectations),
            Err(SnapshotError::OverBudget("definition"))
        ));

        let mut oversized_encoded = clean_snapshot();
        oversized_encoded.next_entity_id = 1000;
        oversized_encoded.entities = (1..=70u64)
            .map(|id| EntitySnapshot {
                id: StableEntityId(id),
                components: vec![ComponentSnapshot {
                    type_id: StableTypeId::new(9999),
                    version: 1,
                    fields: vec![FieldSnapshot {
                        field_id: FieldId::new(1),
                        value: FieldValue::Raw {
                            tag: 9,
                            payload: vec![0; MAX_FIELD_BYTES],
                        },
                    }],
                }],
            })
            .collect();
        assert!(oversized_encoded.validate().is_ok());
        let before = oversized_encoded.clone();
        assert!(matches!(
            inspect_snapshot(&oversized_encoded, &definition, &expectations),
            Err(SnapshotError::OverBudget("encoded snapshot"))
        ));
        assert_eq!(oversized_encoded, before);
    }

    #[test]
    fn read_only_slot_never_creates_files_and_rejects_legacy_dirs() {
        let definition = definition();
        let expectations = clean_expectations();

        let missing = temp_root("missing");
        assert_eq!(
            inspect_slot_read_only(&missing, &definition, &expectations).unwrap(),
            None
        );
        assert!(!missing.exists());

        let empty = temp_root("empty");
        fs::create_dir_all(&empty).unwrap();
        assert_eq!(
            inspect_slot_read_only(&empty, &definition, &expectations).unwrap(),
            None
        );
        assert_eq!(fs::read_dir(&empty).unwrap().count(), 0);
        fs::remove_dir_all(&empty).unwrap();

        let legacy = temp_root("legacy");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("world.meta"), b"old-world").unwrap();
        assert!(matches!(
            inspect_slot_read_only(&legacy, &definition, &expectations),
            Err(SlotError::NotDedicated)
        ));
        assert_eq!(fs::read(legacy.join("world.meta")).unwrap(), b"old-world");
        assert_eq!(fs::read_dir(&legacy).unwrap().count(), 1);
        fs::remove_dir_all(&legacy).unwrap();

        let root = temp_root("slot");
        let store = SnapshotSlotStore::open(&root).unwrap();
        let snapshot = clean_snapshot();
        let encoded = snapshot.encode().unwrap();
        store.write(0, &snapshot).unwrap();
        let before = dir_snapshot(&root);
        let inspected = inspect_slot_read_only(&root, &definition, &expectations)
            .unwrap()
            .expect("已提交槽位应可只读打开");
        assert_eq!(inspected.info.generation, 1);
        assert_eq!(inspected.info.previous_generation, None);
        assert!(inspected.report.schema_compatible());
        assert_eq!(inspected.report.canonical_bytes, encoded);
        assert_eq!(dir_snapshot(&root), before);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn read_only_slot_corruption_and_budget_never_touch_original_files() {
        let definition = definition();
        let expectations = clean_expectations();

        let root = temp_root("corrupt-data");
        let store = SnapshotSlotStore::open(&root).unwrap();
        store.write(0, &clean_snapshot()).unwrap();
        let data_path = root.join("data-0000000000000001.bin");
        let manifest_path = root.join("manifest.bin");
        let mut corrupted = fs::read(&data_path).unwrap();
        corrupted[10] ^= 0x55;
        fs::write(&data_path, &corrupted).unwrap();
        let manifest_before = fs::read(&manifest_path).unwrap();
        let dir_before = dir_snapshot(&root);
        assert!(matches!(
            inspect_slot_read_only(&root, &definition, &expectations),
            Err(SlotError::Corrupt("snapshot data digest"))
        ));
        assert_eq!(fs::read(&data_path).unwrap(), corrupted);
        assert_eq!(fs::read(&manifest_path).unwrap(), manifest_before);
        assert_eq!(dir_snapshot(&root), dir_before);
        fs::remove_dir_all(&root).unwrap();

        let root = temp_root("corrupt-manifest");
        let store = SnapshotSlotStore::open(&root).unwrap();
        store.write(0, &clean_snapshot()).unwrap();
        let data_path = root.join("data-0000000000000001.bin");
        let manifest_path = root.join("manifest.bin");
        let mut corrupted_manifest = fs::read(&manifest_path).unwrap();
        corrupted_manifest[10] ^= 0x01;
        fs::write(&manifest_path, &corrupted_manifest).unwrap();
        let data_before = fs::read(&data_path).unwrap();
        let dir_before = dir_snapshot(&root);
        assert!(matches!(
            inspect_slot_read_only(&root, &definition, &expectations),
            Err(SlotError::Corrupt("manifest digest"))
        ));
        assert_eq!(fs::read(&manifest_path).unwrap(), corrupted_manifest);
        assert_eq!(fs::read(&data_path).unwrap(), data_before);
        assert_eq!(dir_snapshot(&root), dir_before);
        fs::remove_dir_all(&root).unwrap();

        let root = temp_root("over-budget-data");
        let store = SnapshotSlotStore::open(&root).unwrap();
        store.write(0, &clean_snapshot()).unwrap();
        let data_path = root.join("data-0000000000000001.bin");
        let manifest_path = root.join("manifest.bin");
        let oversized = vec![0u8; MAX_ENCODED_BYTES + 1];
        fs::write(&data_path, &oversized).unwrap();
        let manifest_before = fs::read(&manifest_path).unwrap();
        let dir_before = dir_snapshot(&root);
        assert!(matches!(
            inspect_slot_read_only(&root, &definition, &expectations),
            Err(SlotError::OverBudget("snapshot data"))
        ));
        assert_eq!(fs::read(&data_path).unwrap(), oversized);
        assert_eq!(fs::read(&manifest_path).unwrap(), manifest_before);
        assert_eq!(dir_snapshot(&root), dir_before);
        fs::remove_dir_all(&root).unwrap();
    }
}
