//! 共同模拟定义的分模块身份与可读差异。
//!
//! 分模块记录与整体定义指纹并存：整体指纹继续用于兼容性判断，分模块
//! 记录用于定位变化来源。编码只依赖规范化内容，不包含注释、空白、绝对
//! 路径或运行期句柄。

use super::PreparedRules;
use game_engine::rules::{Action, Attribute, Phase, Program, Rule, Trigger};
use game_engine::save::MAX_SECTION_PAYLOAD_LEN;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

/// v3 冻结定义中的分模块身份段。
pub const IDENTITY_SECTION_ID: &str = "core:identity";
/// 分模块身份段的外层 schema / 模块版本。
pub const IDENTITY_SECTION_SCHEMA: u16 = 1;
/// 段负载内部的编码版本。
pub const IDENTITY_ENCODING_VERSION: u16 = 1;
/// 分模块记录上限，与 v3 容器段数上限一致。
pub const MAX_IDENTITY_MODULES: usize = 64;
/// 单个模块 id 的 UTF-8 字节上限。
pub const MAX_MODULE_ID_LEN: usize = 128;

pub const MODULE_PROGRAM: &str = "core:program";
pub const MODULE_SCHEDULE: &str = "core:schedule";
pub const MODULE_SIMULATION: &str = "core:simulation";
pub const MODULE_OBJECTS: &str = "core:objects";
pub const MODULE_PARAMS: &str = "core:params";
pub const MODULE_INPUT: &str = "core:input";
pub const MODULE_ACTORS: &str = "core:actors";
pub const MODULE_PLUGINS: &str = "core:plugins";

/// 规则子系统相关的模块 id。
pub fn is_rules_module(id: &str) -> bool {
    matches!(
        id,
        MODULE_PROGRAM | MODULE_SCHEDULE | MODULE_SIMULATION
    )
}

/// 单个模拟模块的稳定身份。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DefinitionModule {
    pub id: String,
    /// 模块自身的版本 / schema（非零）。
    pub schema: u16,
    pub fingerprint: [u8; 32],
}

impl DefinitionModule {
    #[must_use]
    pub fn new(id: impl Into<String>, schema: u16, fingerprint: [u8; 32]) -> Self {
        Self {
            id: id.into(),
            schema,
            fingerprint,
        }
    }
}

/// 按模块 id 严格升序排列的分模块身份集合。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DefinitionIdentity {
    pub modules: Vec<DefinitionModule>,
}

fn take<'a>(input: &mut &'a [u8], n: usize) -> Result<&'a [u8], String> {
    let (head, rest) = input
        .split_at_checked(n)
        .ok_or_else(|| "truncated core:identity".to_string())?;
    *input = rest;
    Ok(head)
}

fn take_u16(input: &mut &[u8]) -> Result<u16, String> {
    Ok(u16::from_le_bytes(
        take(input, 2)?.try_into().expect("长度已校验"),
    ))
}

fn validate_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id.len() > MAX_MODULE_ID_LEN || id.chars().any(char::is_control) {
        return Err("invalid definition module id".into());
    }
    Ok(())
}

fn validate_sorted(modules: &[DefinitionModule]) -> Result<(), String> {
    if modules.is_empty() || modules.len() > MAX_IDENTITY_MODULES {
        return Err("invalid definition module count".into());
    }
    let mut previous: Option<&str> = None;
    for module in modules {
        validate_id(&module.id)?;
        if module.schema == 0 {
            return Err(format!("invalid definition module schema: {}", module.id));
        }
        if previous.is_some_and(|prev| prev >= module.id.as_str()) {
            return Err("definition modules must be sorted by unique id".into());
        }
        previous = Some(module.id.as_str());
    }
    Ok(())
}

impl DefinitionIdentity {
    /// 构造并规范化排序；重复 id 或非法字段直接拒绝。
    pub fn new(mut modules: Vec<DefinitionModule>) -> Result<Self, String> {
        modules.sort_by(|a, b| a.id.cmp(&b.id));
        validate_sorted(&modules)?;
        Ok(Self { modules })
    }

    #[must_use]
    pub fn module(&self, id: &str) -> Option<&DefinitionModule> {
        self.modules.iter().find(|module| module.id == id)
    }

    /// 规范编码：u16 版本、u16 数量，随后按 id 升序写每条记录。
    pub fn encode(&self) -> Result<Vec<u8>, String> {
        let mut modules = self.modules.clone();
        modules.sort_by(|a, b| a.id.cmp(&b.id));
        validate_sorted(&modules)?;
        let mut out = Vec::new();
        out.extend(IDENTITY_ENCODING_VERSION.to_le_bytes());
        out.extend((modules.len() as u16).to_le_bytes());
        for module in &modules {
            let id = module.id.as_bytes();
            out.extend((id.len() as u16).to_le_bytes());
            out.extend(id);
            out.extend(module.schema.to_le_bytes());
            out.extend(module.fingerprint);
        }
        if out.len() > MAX_SECTION_PAYLOAD_LEN as usize {
            return Err("core:identity exceeds section limit".into());
        }
        Ok(out)
    }

    pub fn decode(mut bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() > MAX_SECTION_PAYLOAD_LEN as usize {
            return Err("core:identity exceeds section limit".into());
        }
        if take_u16(&mut bytes)? != IDENTITY_ENCODING_VERSION {
            return Err("unsupported core:identity encoding version".into());
        }
        let count = usize::from(take_u16(&mut bytes)?);
        if count == 0 || count > MAX_IDENTITY_MODULES {
            return Err("invalid definition module count".into());
        }
        let mut modules = Vec::with_capacity(count);
        for _ in 0..count {
            let len = usize::from(take_u16(&mut bytes)?);
            if len == 0 || len > MAX_MODULE_ID_LEN {
                return Err("invalid definition module id length".into());
            }
            let id = std::str::from_utf8(take(&mut bytes, len)?)
                .map_err(|_| "invalid definition module id".to_string())?
                .to_owned();
            let schema = take_u16(&mut bytes)?;
            if schema == 0 {
                return Err("invalid definition module schema".into());
            }
            let fingerprint: [u8; 32] = take(&mut bytes, 32)?.try_into().expect("长度已校验");
            modules.push(DefinitionModule::new(id, schema, fingerprint));
        }
        if !bytes.is_empty() {
            return Err("trailing core:identity bytes".into());
        }
        // 解码严格要求规范顺序，避免非规范字节被重新接受。
        validate_sorted(&modules)?;
        Ok(Self { modules })
    }
}

/// 计算模块子指纹。调用者提供已经规范化的负载字节。
pub(crate) fn module_digest(id: &str, schema: u16, body: &[u8]) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    hash.update(b"voxeldustry.module.v1\0");
    hash.update(&(id.len() as u32).to_le_bytes());
    hash.update(id.as_bytes());
    hash.update(&schema.to_le_bytes());
    hash.update(&(body.len() as u64).to_le_bytes());
    hash.update(body);
    *hash.finalize().as_bytes()
}

pub fn module_program(program: &Program) -> DefinitionModule {
    let body = program.canonical_bytes();
    DefinitionModule::new(
        MODULE_PROGRAM,
        IDENTITY_SECTION_SCHEMA,
        module_digest(MODULE_PROGRAM, IDENTITY_SECTION_SCHEMA, &body),
    )
}

pub fn module_schedule(plan: &game_engine::rules::Plan) -> DefinitionModule {
    let body = plan.canonical_bytes();
    DefinitionModule::new(
        MODULE_SCHEDULE,
        IDENTITY_SECTION_SCHEMA,
        module_digest(MODULE_SCHEDULE, IDENTITY_SECTION_SCHEMA, &body),
    )
}

pub fn module_simulation(step: Duration, survival: bool) -> DefinitionModule {
    let mut body = Vec::with_capacity(13);
    body.extend(step.as_secs().to_le_bytes());
    body.extend(step.subsec_nanos().to_le_bytes());
    body.push(u8::from(survival));
    DefinitionModule::new(
        MODULE_SIMULATION,
        IDENTITY_SECTION_SCHEMA,
        module_digest(MODULE_SIMULATION, IDENTITY_SECTION_SCHEMA, &body),
    )
}

/// 从规则、核心模块与固定步长组合出完整分模块身份。
///
/// 规则程序 / 调度方案和模拟配置始终由当前定义生成；`core_modules`
/// 只含宿主提供的对象、参数、输入、Actor 等定义。
pub fn definition_identity(
    rules: Option<&PreparedRules>,
    core_modules: &[DefinitionModule],
    step: Option<Duration>,
) -> Result<DefinitionIdentity, String> {
    let mut modules: BTreeMap<String, DefinitionModule> = BTreeMap::new();
    for module in core_modules {
        modules.insert(module.id.clone(), module.clone());
    }
    if let Some(rules) = rules {
        modules.insert(MODULE_PROGRAM.into(), module_program(&rules.program));
        modules.insert(
            MODULE_SCHEDULE.into(),
            module_schedule(&rules.plan),
        );
        if let Some(step) = step {
            modules.insert(
                MODULE_SIMULATION.into(),
                module_simulation(step, rules.survival),
            );
        }
    }
    DefinitionIdentity::new(modules.into_values().collect())
}

/// 一个模块相对另一份定义的差异。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleDiff {
    pub id: String,
    pub saved_schema: Option<u16>,
    pub current_schema: Option<u16>,
    pub saved_fingerprint: Option<String>,
    pub current_fingerprint: Option<String>,
    pub changed: bool,
}

fn hex32(bytes: &[u8; 32]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(64);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// 只输出发生变化的模块，按 id 升序。
#[must_use]
pub fn diff_modules(
    saved: &[DefinitionModule],
    current: &[DefinitionModule],
) -> Vec<ModuleDiff> {
    let saved_map: BTreeMap<&str, &DefinitionModule> = saved
        .iter()
        .map(|module| (module.id.as_str(), module))
        .collect();
    let current_map: BTreeMap<&str, &DefinitionModule> = current
        .iter()
        .map(|module| (module.id.as_str(), module))
        .collect();
    let ids: BTreeSet<&str> = saved_map
        .keys()
        .chain(current_map.keys())
        .copied()
        .collect();
    let mut out = Vec::new();
    for id in ids {
        let s = saved_map.get(id).copied();
        let c = current_map.get(id).copied();
        let changed = match (s, c) {
            (Some(s), Some(c)) => s.schema != c.schema || s.fingerprint != c.fingerprint,
            (None, None) => false,
            _ => true,
        };
        if !changed {
            continue;
        }
        out.push(ModuleDiff {
            id: id.to_string(),
            saved_schema: s.map(|module| module.schema),
            current_schema: c.map(|module| module.schema),
            saved_fingerprint: s.map(|module| hex32(&module.fingerprint)),
            current_fingerprint: c.map(|module| hex32(&module.fingerprint)),
            changed: true,
        });
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RuleChangeKind {
    Added,
    Removed,
    Modified,
}

impl RuleChangeKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Added => "added",
            Self::Removed => "removed",
            Self::Modified => "modified",
        }
    }
}

/// 规则级 / 字段级差异；值为稳定可读文本，缺失一侧为 None。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleFieldDiff {
    pub rule: String,
    pub field: String,
    pub kind: RuleChangeKind,
    pub saved: Option<String>,
    pub current: Option<String>,
}

fn phase_name(phase: Phase) -> &'static str {
    match phase {
        Phase::PreCombat => "pre_combat",
        Phase::Reaction => "reaction",
    }
}

fn attribute_name(attribute: Attribute) -> &'static str {
    match attribute {
        Attribute::Health => "core:health",
        Attribute::Hunger => "core:hunger",
    }
}

fn trigger_kind(trigger: Trigger) -> &'static str {
    match trigger {
        Trigger::OnEnter => "on_enter",
        Trigger::Interval { .. } => "interval",
    }
}

fn interval_ticks(trigger: Trigger) -> Option<String> {
    match trigger {
        Trigger::Interval { ticks } => Some(ticks.to_string()),
        Trigger::OnEnter => None,
    }
}

fn damage_amounts(rule: &Rule) -> Option<String> {
    let amounts: Vec<String> = rule
        .actions
        .iter()
        .filter_map(|action| match action {
            Action::Damage { amount } => Some(amount.to_string()),
            Action::RequestDeath => None,
        })
        .collect();
    (!amounts.is_empty()).then(|| amounts.join(","))
}

fn actions_summary(actions: &[Action]) -> String {
    actions
        .iter()
        .map(|action| match action {
            Action::Damage { amount } => format!("core:damage(amount={amount})"),
            Action::RequestDeath => "core:request_death".into(),
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn rule_summary(rule: &Rule) -> String {
    format!(
        "enabled={} phase={} priority={} trigger={} when={} lte={} actions={}",
        rule.enabled,
        phase_name(rule.phase),
        rule.priority,
        trigger_kind(rule.trigger),
        attribute_name(rule.when.attribute),
        rule.when.lte,
        actions_summary(&rule.actions),
    )
}

fn push_change(
    out: &mut Vec<RuleFieldDiff>,
    rule: &str,
    field: &str,
    saved: Option<String>,
    current: Option<String>,
) {
    if saved == current {
        return;
    }
    out.push(RuleFieldDiff {
        rule: rule.to_string(),
        field: field.to_string(),
        kind: RuleChangeKind::Modified,
        saved,
        current,
    });
}

/// 比较两份规则程序，按 (规则名, 字段名) 排序输出可读差异。
#[must_use]
pub fn diff_rule_definitions(saved: &[Rule], current: &[Rule]) -> Vec<RuleFieldDiff> {
    let saved_map: BTreeMap<&str, &Rule> = saved
        .iter()
        .map(|rule| (rule.id.as_str(), rule))
        .collect();
    let current_map: BTreeMap<&str, &Rule> = current
        .iter()
        .map(|rule| (rule.id.as_str(), rule))
        .collect();
    let ids: BTreeSet<&str> = saved_map
        .keys()
        .chain(current_map.keys())
        .copied()
        .collect();
    let mut out = Vec::new();
    for id in ids {
        match (saved_map.get(id).copied(), current_map.get(id).copied()) {
            (None, Some(rule)) => out.push(RuleFieldDiff {
                rule: id.to_string(),
                field: "rule".into(),
                kind: RuleChangeKind::Added,
                saved: None,
                current: Some(rule_summary(rule)),
            }),
            (Some(rule), None) => out.push(RuleFieldDiff {
                rule: id.to_string(),
                field: "rule".into(),
                kind: RuleChangeKind::Removed,
                saved: Some(rule_summary(rule)),
                current: None,
            }),
            (Some(saved_rule), Some(current_rule)) => {
                push_change(
                    &mut out,
                    id,
                    "enabled",
                    Some(saved_rule.enabled.to_string()),
                    Some(current_rule.enabled.to_string()),
                );
                push_change(
                    &mut out,
                    id,
                    "phase",
                    Some(phase_name(saved_rule.phase).into()),
                    Some(phase_name(current_rule.phase).into()),
                );
                push_change(
                    &mut out,
                    id,
                    "priority",
                    Some(saved_rule.priority.to_string()),
                    Some(current_rule.priority.to_string()),
                );
                push_change(
                    &mut out,
                    id,
                    "trigger",
                    Some(trigger_kind(saved_rule.trigger).into()),
                    Some(trigger_kind(current_rule.trigger).into()),
                );
                push_change(
                    &mut out,
                    id,
                    "interval_ticks",
                    interval_ticks(saved_rule.trigger),
                    interval_ticks(current_rule.trigger),
                );
                push_change(
                    &mut out,
                    id,
                    "when_attribute",
                    Some(attribute_name(saved_rule.when.attribute).into()),
                    Some(attribute_name(current_rule.when.attribute).into()),
                );
                push_change(
                    &mut out,
                    id,
                    "when_lte",
                    Some(saved_rule.when.lte.to_string()),
                    Some(current_rule.when.lte.to_string()),
                );
                push_change(
                    &mut out,
                    id,
                    "action",
                    Some(actions_summary(&saved_rule.actions)),
                    Some(actions_summary(&current_rule.actions)),
                );
                push_change(
                    &mut out,
                    id,
                    "damage_amount",
                    damage_amounts(saved_rule),
                    damage_amounts(current_rule),
                );
            }
            (None, None) => {}
        }
    }
    out.sort_by(|a, b| {
        a.rule
            .cmp(&b.rule)
            .then_with(|| a.field.cmp(&b.field))
            .then_with(|| a.kind.cmp(&b.kind))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use game_engine::rules::{Condition, Program};

    fn damage_rule(id: &str, enabled: bool, ticks: u32, amount: i32) -> Rule {
        Rule {
            id: id.into(),
            enabled,
            phase: Phase::PreCombat,
            priority: 0,
            when: Condition {
                attribute: Attribute::Hunger,
                lte: 0,
            },
            trigger: Trigger::Interval { ticks },
            actions: vec![Action::Damage { amount }],
        }
    }

    fn program(rules: Vec<Rule>) -> Program {
        Program::compile(rules).expect("测试规则应能编译")
    }

    #[test]
    fn rule_diff_reports_interval_change_60_to_30() {
        let saved = damage_rule("core:starvation", true, 60, 1);
        let current = damage_rule("core:starvation", true, 30, 1);
        let changes = diff_rule_definitions(&[saved], &[current]);
        assert_eq!(
            changes,
            vec![RuleFieldDiff {
                rule: "core:starvation".into(),
                field: "interval_ticks".into(),
                kind: RuleChangeKind::Modified,
                saved: Some("60".into()),
                current: Some("30".into()),
            }]
        );
    }

    #[test]
    fn rule_diff_reports_enabled_bit_and_action_changes() {
        let saved = damage_rule("core:starvation", true, 60, 1);
        let current = Rule {
            enabled: false,
            actions: vec![Action::Damage { amount: 2 }],
            ..damage_rule("core:starvation", true, 60, 1)
        };
        let changes = diff_rule_definitions(&[saved], &[current]);
        assert!(changes.iter().any(|change| {
            change.rule == "core:starvation"
                && change.field == "enabled"
                && change.kind == RuleChangeKind::Modified
                && change.saved.as_deref() == Some("true")
                && change.current.as_deref() == Some("false")
        }));
        assert!(changes.iter().any(|change| {
            change.rule == "core:starvation"
                && change.field == "damage_amount"
                && change.saved.as_deref() == Some("1")
                && change.current.as_deref() == Some("2")
        }));
        assert!(changes.iter().any(|change| {
            change.rule == "core:starvation" && change.field == "action"
        }));
    }

    #[test]
    fn rule_diff_reports_added_and_removed_rules_sorted_by_name() {
        let kept = damage_rule("core:kept", true, 60, 1);
        let removed = damage_rule("core:removed", true, 60, 1);
        let added = damage_rule("core:added", true, 60, 1);
        let changes = diff_rule_definitions(&[removed, kept.clone()], &[kept, added]);
        assert_eq!(changes.len(), 2);
        assert_eq!(changes[0].rule, "core:added");
        assert_eq!(changes[0].kind, RuleChangeKind::Added);
        assert!(changes[0].saved.is_none());
        assert!(changes[0].current.as_deref().is_some_and(|v| v.contains("enabled=true")));
        assert_eq!(changes[1].rule, "core:removed");
        assert_eq!(changes[1].kind, RuleChangeKind::Removed);
        assert!(changes[1].saved.is_some());
        assert!(changes[1].current.is_none());
    }

    #[test]
    fn module_subfingerprint_change_is_reported_by_module_id() {
        let saved_program = program(vec![damage_rule("core:starvation", true, 60, 1)]);
        let current_program = program(vec![damage_rule("core:starvation", true, 30, 1)]);
        let saved = module_program(&saved_program);
        let current = module_program(&current_program);
        assert_eq!(saved.id, MODULE_PROGRAM);
        assert_ne!(saved.fingerprint, current.fingerprint);
        let changes = diff_modules(
            std::slice::from_ref(&saved),
            std::slice::from_ref(&current),
        );
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].id, MODULE_PROGRAM);
        assert_eq!(changes[0].saved_schema, Some(IDENTITY_SECTION_SCHEMA));
        assert_eq!(changes[0].current_schema, Some(IDENTITY_SECTION_SCHEMA));
        assert_eq!(changes[0].saved_fingerprint, Some(hex32(&saved.fingerprint)));
        assert_eq!(
            changes[0].current_fingerprint,
            Some(hex32(&current.fingerprint))
        );
        assert!(changes[0].changed);
        assert!(diff_modules(
            std::slice::from_ref(&current),
            std::slice::from_ref(&current)
        )
        .is_empty());
    }

    #[test]
    fn definition_identity_round_trips_canonically_and_rejects_unsorted_bytes() {
        let identity = DefinitionIdentity::new(vec![
            module_program(&program(vec![damage_rule("core:starvation", true, 60, 1)])),
            module_simulation(Duration::from_nanos(16_666_667), true),
        ])
        .unwrap();
        assert_eq!(identity.modules.len(), 2);
        assert!(identity.modules[0].id < identity.modules[1].id);
        let bytes = identity.encode().unwrap();
        assert_eq!(DefinitionIdentity::decode(&bytes).unwrap(), identity);

        let mut unsorted = bytes.clone();
        let first_len = usize::from(u16::from_le_bytes([unsorted[4], unsorted[5]]));
        let second_offset = 6 + first_len + 2 + 32;
        let second_id_len =
            usize::from(u16::from_le_bytes([unsorted[second_offset], unsorted[second_offset + 1]]));
        let second_end = second_offset + 2 + second_id_len + 2 + 32;
        let mut swapped = Vec::new();
        swapped.extend_from_slice(&unsorted[..4]);
        swapped.extend_from_slice(&unsorted[second_offset..second_end]);
        swapped.extend_from_slice(&unsorted[4..second_offset]);
        assert!(DefinitionIdentity::decode(&swapped).is_err());
        unsorted.pop();
        assert!(DefinitionIdentity::decode(&unsorted).is_err());
    }
}
