//! RFC §14.3 规则追踪：默认关闭的可选有界观察资源。
//!
//! 追踪只在提交边界与既有故障出口采样，不安装额外并行系统，也不写入权威
//! 逻辑状态。记录只保存稳定主体 ID、规则/动作、输入摘要、触发计时、命令、
//! 冲突裁决与提交结果；不保存 Bevy `Entity` 或原始私有输入。

use std::collections::{BTreeMap, BTreeSet};

use bevy::prelude::{Resource, World};

use super::{
    Frame, RulePublication, RuntimeData, RuntimeFault, SharedObservation, SimulationState,
    SubjectOutcome,
};
use crate::definition::rules::HostRequestArgument;
use crate::definition::{FieldId, FieldValue, RulePhase, StableTypeId};
use crate::rules::Active;
use crate::simulation::eval::FieldKey;

/// 默认启用追踪时的记录容量上限。
pub const DEFAULT_TRACE_CAPACITY: usize = 256;
/// 追踪记录的硬上限；即使调用方请求更大容量也会被钳制到此值。
pub const MAX_TRACE_RECORDS: usize = 4096;

/// 输入字段摘要使用的确定性 64 位 FNV-1a 初始值。
const FNV64_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
/// 输入字段摘要使用的确定性 64 位 FNV-1a 乘数。
const FNV64_PRIME: u64 = 0x0000_0100_0000_01b3;

/// 单条动作对应的命令摘要。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuleTraceCommand {
    /// 对稳定字段的写入意图。
    Write {
        component_id: StableTypeId,
        field_id: FieldId,
        value: FieldValue,
    },
    /// 宿主请求动作意图。
    HostRequest {
        op: String,
        version: u32,
        argument: HostRequestArgument,
        phase: RulePhase,
    },
}

/// 一条已记录动作：动作序号与对应命令。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleTraceAction {
    /// 规则动作列表中的下标。
    pub action_index: usize,
    /// 动作生成的命令。
    pub command: RuleTraceCommand,
}

/// 提交冲突裁决结果；当前运行时对同字段多写拒绝提交。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuleTraceConflict {
    /// 同一稳定主体同一字段出现多个绝对写入。
    DuplicateWrite {
        stable_id: u64,
        component_id: StableTypeId,
        field_id: FieldId,
    },
}

/// 单条主体-规则追踪记录。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleTraceRecord {
    /// 候选固定步（即本次阶段试图提交到的 tick）。
    pub tick: u64,
    /// 规则阶段。
    pub phase: RulePhase,
    /// 稳定主体 ID；不是 Bevy `Entity`。
    pub stable_id: u64,
    /// 规则 ID。
    pub rule_id: String,
    /// 只读观察字段集合的确定性摘要，不保存原始输入值。
    pub input_digest: u64,
    /// 提交前的触发计时状态。
    pub trigger_before: Option<Active>,
    /// 提交后的触发计时状态。
    pub trigger_after: Option<Active>,
    /// 本次求值是否触发规则动作。
    pub fired: bool,
    /// 本次求值产生的有序动作/命令。
    pub actions: Vec<RuleTraceAction>,
    /// 该主体/规则涉及的冲突裁决；无冲突为 `None`。
    pub conflict: Option<RuleTraceConflict>,
    /// 该记录是否属于已成功提交的阶段；冲突或故障时为 `false`。
    pub committed: bool,
}

impl RuleTraceRecord {
    /// 提交前若为 interval 规则，对应的到期步。
    #[must_use]
    pub fn due_before(&self) -> Option<u64> {
        match self.trigger_before {
            Some(Active::Due(due)) => Some(due),
            Some(Active::Entered) | None => None,
        }
    }

    /// 提交后若为 interval 规则，对应的到期步。
    #[must_use]
    pub fn due_after(&self) -> Option<u64> {
        match self.trigger_after {
            Some(Active::Due(due)) => Some(due),
            Some(Active::Entered) | None => None,
        }
    }

    /// 提交前是否处于 `on_enter` 已进入状态。
    #[must_use]
    pub fn entered_before(&self) -> bool {
        matches!(self.trigger_before, Some(Active::Entered))
    }

    /// 提交后是否处于 `on_enter` 已进入状态。
    #[must_use]
    pub fn entered_after(&self) -> bool {
        matches!(self.trigger_after, Some(Active::Entered))
    }
}

/// 可选的有界规则追踪资源；默认关闭，记录满后丢弃新记录并累计溢出次数。
#[derive(Resource, Clone, Debug, PartialEq, Eq)]
pub struct RuleTrace {
    enabled: bool,
    capacity: usize,
    records: Vec<RuleTraceRecord>,
    overflowed: u64,
    faults: u64,
    last_fault: Option<RuntimeFault>,
}

impl Default for RuleTrace {
    fn default() -> Self {
        Self {
            enabled: false,
            capacity: DEFAULT_TRACE_CAPACITY,
            records: Vec::new(),
            overflowed: 0,
            faults: 0,
            last_fault: None,
        }
    }
}

impl RuleTrace {
    /// 构造默认关闭的追踪资源。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 构造关闭但预设容量的追踪资源。
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity: capacity.min(MAX_TRACE_RECORDS),
            ..Self::default()
        }
    }

    /// 构造已启用且预设容量的追踪资源。
    #[must_use]
    pub fn enabled_with_capacity(capacity: usize) -> Self {
        Self {
            enabled: true,
            capacity: capacity.min(MAX_TRACE_RECORDS),
            ..Self::default()
        }
    }

    /// 启用追踪，沿用当前容量配置。
    pub fn enable(&mut self) {
        self.enabled = true;
    }

    /// 启用追踪并设置容量（钳制到硬上限）。
    pub fn enable_with_capacity(&mut self, capacity: usize) {
        self.set_capacity(capacity);
        self.enabled = true;
    }

    /// 关闭追踪；已有记录保留但不再采样。
    pub fn disable(&mut self) {
        self.enabled = false;
    }

    /// 当前是否启用。
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// 实际生效的容量上限（不超过硬上限）。
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.effective_capacity()
    }

    /// 设置容量并钳制到硬上限；缩容时丢弃尾部记录并计入溢出统计。
    pub fn set_capacity(&mut self, capacity: usize) {
        self.capacity = capacity.min(MAX_TRACE_RECORDS);
        let cap = self.capacity;
        if self.records.len() > cap {
            let dropped = self.records.len() - cap;
            self.records.truncate(cap);
            self.overflowed = self.overflowed.saturating_add(dropped as u64);
        }
    }

    /// 当前保存的记录。
    #[must_use]
    pub fn records(&self) -> &[RuleTraceRecord] {
        &self.records
    }

    /// 记录数量。
    #[must_use]
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// 是否没有记录。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// 因容量不足丢弃的记录总数。
    #[must_use]
    pub fn overflowed(&self) -> u64 {
        self.overflowed
    }

    /// 故障出口捕获的故障次数。
    #[must_use]
    pub fn faults(&self) -> u64 {
        self.faults
    }

    /// 最近一次故障出口捕获到的故障。
    #[must_use]
    pub fn last_fault(&self) -> Option<&RuntimeFault> {
        self.last_fault.as_ref()
    }

    /// 清空记录与统计，保留启用状态和容量配置。
    pub fn clear(&mut self) {
        self.records.clear();
        self.overflowed = 0;
        self.faults = 0;
        self.last_fault = None;
    }

    fn effective_capacity(&self) -> usize {
        self.capacity.min(MAX_TRACE_RECORDS)
    }

    fn push_record(&mut self, record: RuleTraceRecord) {
        if self.records.len() < self.effective_capacity() {
            self.records.push(record);
        } else {
            self.overflowed = self.overflowed.saturating_add(1);
        }
    }
}

/// 类型别名：便于按通用名称引用追踪结构。
pub type SimulationTrace = RuleTrace;
/// 类型别名：单条追踪记录。
pub type TraceRecord = RuleTraceRecord;
/// 类型别名：动作记录。
pub type TraceAction = RuleTraceAction;
/// 类型别名：命令记录。
pub type TraceCommand = RuleTraceCommand;
/// 类型别名：冲突记录。
pub type TraceConflict = RuleTraceConflict;

/// 提交阶段在调用 `run_commit` 前采样的未提交追踪批次。
pub(crate) struct PendingCommit {
    records: Vec<RuleTraceRecord>,
    overflowed: u64,
}

/// 在 `commit_phase` 调用真正提交前只读采样；关闭追踪时直接返回 `None`。
pub(crate) fn prepare_commit(world: &World, phase: RulePhase) -> Option<PendingCommit> {
    let free_slots = {
        let trace = world.get_resource::<RuleTrace>()?;
        if !trace.enabled {
            return None;
        }
        trace
            .effective_capacity()
            .saturating_sub(trace.records.len())
    };
    let runtime = world.get_resource::<RuntimeData>()?;
    let state = world.get_resource::<SimulationState>()?;
    let observation = world.get_resource::<SharedObservation>()?;
    let frame = world.get_resource::<Frame>()?;
    let Some(snapshot) = observation.get(phase) else {
        return Some(PendingCommit {
            records: Vec::new(),
            overflowed: 0,
        });
    };
    let phase_rules = match phase {
        RulePhase::EngineSimulate => runtime.simulate_rules.as_slice(),
        RulePhase::EngineReaction => runtime.reaction_rules.as_slice(),
    };
    let mut publications: Vec<(usize, &RulePublication)> = Vec::new();
    for &rule_index in phase_rules {
        let Some(slot) = frame.slots.get(rule_index) else {
            continue;
        };
        let publication = match slot.output.get() {
            Some(Ok(publication)) => publication,
            _ => continue,
        };
        publications.push((rule_index, publication));
    }
    let total = publications.iter().fold(0u64, |total, (_, publication)| {
        total.saturating_add(publication.subjects.len() as u64)
    });
    let mut remaining_slots = free_slots;
    let mut records = Vec::new();
    for &(rule_index, publication) in &publications {
        if remaining_slots == 0 {
            break;
        }
        let Some(rule) = runtime.rules.get(rule_index) else {
            continue;
        };
        let observed = snapshot
            .rules
            .get(rule_index)
            .map(|observed| &observed.batch);
        for (subject_index, subject) in publication.subjects.iter().enumerate() {
            if remaining_slots == 0 {
                break;
            }
            let before = state.active_for(subject.stable_id, &rule.id);
            let after = subject.next_active;
            let input_digest = observed
                .and_then(|batch| {
                    let &(id, _, offset) = batch.subjects.get(subject_index)?;
                    if id.0 != subject.stable_id {
                        return None;
                    }
                    // 只为已启用追踪且在容量之内的记录重建规范字段序。
                    let fields = batch
                        .keys
                        .iter()
                        .enumerate()
                        .map(|(slot, &(component_id, field_id))| {
                            let value = super::field_value(batch.values[offset + slot])?;
                            Some((
                                FieldKey {
                                    component_id,
                                    field_id,
                                },
                                value,
                            ))
                        })
                        .collect::<Option<BTreeMap<_, _>>>()?;
                    Some(digest_fields(&fields))
                })
                .unwrap_or(0);
            records.push(RuleTraceRecord {
                tick: snapshot.tick,
                phase,
                stable_id: subject.stable_id,
                rule_id: rule.id.clone(),
                input_digest,
                trigger_before: before,
                trigger_after: after,
                fired: fired(before, after, snapshot.tick),
                actions: collect_actions(publication, subject),
                conflict: None,
                committed: false,
            });
            remaining_slots -= 1;
        }
    }
    mark_duplicate_writes(&mut records, &publications);
    let stored = records.len() as u64;
    Some(PendingCommit {
        records,
        overflowed: total.saturating_sub(stored),
    })
}

/// 提交结束后结算采样批次：成功才标记 `committed = true`，失败保持未提交并记录冲突。
pub(crate) fn finish_commit(
    world: &mut World,
    pending: Option<PendingCommit>,
    result: Result<(), &RuntimeFault>,
) {
    let Some(mut pending) = pending else {
        return;
    };
    match result {
        Ok(()) => {
            for record in &mut pending.records {
                record.committed = true;
            }
        }
        Err(fault) => mark_failed(&mut pending.records, fault),
    }
    let Some(mut trace) = world.get_resource_mut::<RuleTrace>() else {
        return;
    };
    if !trace.enabled {
        return;
    }
    trace.overflowed = trace.overflowed.saturating_add(pending.overflowed);
    for record in pending.records {
        trace.push_record(record);
    }
}

/// 在既有故障出口记录故障摘要；不改变任何逻辑状态或故障首错语义。
pub(crate) fn record_fault(world: &mut World, fault: &RuntimeFault) {
    let Some(mut trace) = world.get_resource_mut::<RuleTrace>() else {
        return;
    };
    if !trace.enabled {
        return;
    }
    trace.faults = trace.faults.saturating_add(1);
    trace.last_fault = Some(fault.clone());
}

fn digest_fields(fields: &BTreeMap<FieldKey, FieldValue>) -> u64 {
    let mut hash = FNV64_OFFSET;
    fnv_write(&mut hash, &(fields.len() as u64).to_le_bytes());
    for (key, value) in fields {
        fnv_write(&mut hash, &key.component_id.get().to_le_bytes());
        fnv_write(&mut hash, &key.field_id.get().to_le_bytes());
        match value {
            FieldValue::I32(value) => {
                fnv_write(&mut hash, &[0]);
                fnv_write(&mut hash, &value.to_le_bytes());
            }
            FieldValue::Bool(value) => {
                fnv_write(&mut hash, &[1, u8::from(*value)]);
            }
        }
    }
    hash
}

fn fnv_write(hash: &mut u64, bytes: &[u8]) {
    for &byte in bytes {
        *hash ^= u64::from(byte);
        *hash = hash.wrapping_mul(FNV64_PRIME);
    }
}

fn fired(before: Option<Active>, after: Option<Active>, tick: u64) -> bool {
    match (before, after) {
        (None, Some(Active::Entered)) => true,
        (Some(Active::Due(due)), Some(Active::Due(next))) => due == tick && next > tick,
        _ => false,
    }
}

fn collect_actions(
    publication: &RulePublication,
    subject: &SubjectOutcome,
) -> Vec<RuleTraceAction> {
    let mut actions = Vec::new();
    for write in &publication.actions.writes[subject.writes.clone()] {
        actions.push(RuleTraceAction {
            action_index: write.action_index,
            command: RuleTraceCommand::Write {
                component_id: write.component_id,
                field_id: write.field_id,
                value: write.value,
            },
        });
    }
    for request in &publication.actions.requests[subject.requests.clone()] {
        actions.push(RuleTraceAction {
            action_index: request.action_index,
            command: RuleTraceCommand::HostRequest {
                op: request.op.clone(),
                version: request.version,
                argument: request.argument,
                phase: request.phase,
            },
        });
    }
    actions.sort_by_key(|action| action.action_index);
    actions
}

fn write_key(record: &RuleTraceRecord) -> impl Iterator<Item = (u64, StableTypeId, FieldId)> + '_ {
    record
        .actions
        .iter()
        .filter_map(move |action| match &action.command {
            RuleTraceCommand::Write {
                component_id,
                field_id,
                ..
            } => Some((record.stable_id, *component_id, *field_id)),
            RuleTraceCommand::HostRequest { .. } => None,
        })
}

fn mark_duplicate_writes(
    records: &mut [RuleTraceRecord],
    publications: &[(usize, &RulePublication)],
) {
    let watched: BTreeSet<(u64, StableTypeId, FieldId)> =
        records.iter().flat_map(write_key).collect();
    if watched.is_empty() {
        return;
    }
    let mut counts: BTreeMap<(u64, StableTypeId, FieldId), u64> =
        watched.iter().map(|key| (*key, 0)).collect();
    for (_, publication) in publications {
        for subject in &publication.subjects {
            for write in &publication.actions.writes[subject.writes.clone()] {
                let key = (subject.stable_id, write.component_id, write.field_id);
                if let Some(count) = counts.get_mut(&key) {
                    *count = count.saturating_add(1);
                }
            }
        }
    }
    for record in records {
        let duplicate = write_key(record).find(|key| counts.get(key).copied().unwrap_or(0) > 1);
        if let Some(key) = duplicate {
            record.conflict = Some(RuleTraceConflict::DuplicateWrite {
                stable_id: key.0,
                component_id: key.1,
                field_id: key.2,
            });
        }
    }
}

fn mark_failed(records: &mut [RuleTraceRecord], fault: &RuntimeFault) {
    for record in records.iter_mut() {
        record.committed = false;
    }
    let RuntimeFault::DuplicateWrite {
        stable_id,
        component_id,
        field_id,
    } = fault
    else {
        return;
    };
    let conflict = RuleTraceConflict::DuplicateWrite {
        stable_id: *stable_id,
        component_id: *component_id,
        field_id: *field_id,
    };
    let mut matched = false;
    for record in records.iter_mut() {
        if record.stable_id != *stable_id {
            continue;
        }
        let writes_target = record.actions.iter().any(|action| {
            matches!(
                &action.command,
                RuleTraceCommand::Write {
                    component_id: target_component,
                    field_id: target_field,
                    ..
                } if target_component == component_id && target_field == field_id
            )
        });
        if writes_target {
            record.conflict = Some(conflict.clone());
            matched = true;
        }
    }
    if !matched {
        if let Some(record) = records
            .iter_mut()
            .find(|record| record.stable_id == *stable_id && record.conflict.is_none())
        {
            record.conflict = Some(conflict);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::{
        CompiledSimulation, DeclarationFile, HostAuthorization, RuleCapabilities,
    };
    use crate::modding::{preflight_api4, ManifestInput};
    use crate::simulation::runtime::{capture, install, state, Budget};
    use bevy::prelude::{App, FixedUpdate, MinimalPlugins};

    const ENGINE_MANIFEST: &str = include_str!("../../../tests/fixtures/incubator/engine/mod.json");
    const ENGINE_IDENTITY: &str =
        include_str!("../../../tests/fixtures/incubator/engine/data/identity.jsonc");
    const LAB_MANIFEST: &str = include_str!("../../../tests/fixtures/incubator/lab/mod.json");
    const LAB_COMPONENTS: &str =
        include_str!("../../../tests/fixtures/incubator/lab/data/components.jsonc");
    const LAB_PROTOTYPES: &str =
        include_str!("../../../tests/fixtures/incubator/lab/data/prototypes.jsonc");
    const LAB_RULES: &str = include_str!("../../../tests/fixtures/incubator/lab/rules/heat.jsonc");
    const LAB_VIEWS: &str =
        include_str!("../../../tests/fixtures/incubator/lab/views/thermal.jsonc");

    const CONFLICT_RULES: &str = r#"{
      "schema": 2,
      "definitions": [
        {
          "id": "lab:heat_a",
          "phase": "engine:simulate",
          "priority": 0,
          "query": { "all": ["lab:thermal", "lab:heater"] },
          "when": {
            "all": [
              { "op": "core:eq", "left": { "field": "lab:heater.enabled" }, "right": true },
              {
                "op": "core:lt",
                "left": { "field": "lab:thermal.current_mc" },
                "right": { "field": "lab:thermal.target_mc" }
              }
            ]
          },
          "trigger": { "kind": "on_enter" },
          "actions": [{
            "op": "core:step_toward_i32",
            "write": "lab:thermal.current_mc",
            "target": { "field": "lab:thermal.target_mc" },
            "step": { "field": "lab:heater.step_mc" }
          }]
        },
        {
          "id": "lab:heat_b",
          "phase": "engine:simulate",
          "priority": 0,
          "query": { "all": ["lab:thermal", "lab:heater"] },
          "when": {
            "all": [
              { "op": "core:eq", "left": { "field": "lab:heater.enabled" }, "right": true },
              {
                "op": "core:lt",
                "left": { "field": "lab:thermal.current_mc" },
                "right": { "field": "lab:thermal.target_mc" }
              }
            ]
          },
          "trigger": { "kind": "on_enter" },
          "actions": [{
            "op": "core:step_toward_i32",
            "write": "lab:thermal.current_mc",
            "target": { "field": "lab:thermal.target_mc" },
            "step": { "field": "lab:heater.step_mc" }
          }]
        }
      ],
      "overrides": []
    }"#;

    fn declaration_files() -> Vec<DeclarationFile> {
        vec![
            DeclarationFile::new("engine", "data/identity.jsonc", ENGINE_IDENTITY),
            DeclarationFile::new("lab", "data/components.jsonc", LAB_COMPONENTS),
            DeclarationFile::new("lab", "data/prototypes.jsonc", LAB_PROTOTYPES),
        ]
    }

    fn compile_lab(source: &str) -> CompiledSimulation {
        preflight_api4(&[
            ManifestInput::trusted_engine("engine/mod.json", ENGINE_MANIFEST),
            ManifestInput::new("lab/mod.json", LAB_MANIFEST),
        ])
        .unwrap()
        .compile_simulation(
            &declaration_files(),
            &[DeclarationFile::new("lab", "rules/heat.jsonc", source)],
            &[DeclarationFile::new(
                "lab",
                "views/thermal.jsonc",
                LAB_VIEWS,
            )],
            &HostAuthorization::with_stable_entity_id(),
            &RuleCapabilities::with_core_ops(),
        )
        .unwrap()
    }

    fn fixed_host(simulation: CompiledSimulation, trace: Option<RuleTrace>) -> App {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        if let Some(trace) = trace {
            app.insert_resource(trace);
        }
        let dynamic = install(&mut app, simulation, Budget::default()).unwrap();
        app.finish();
        app.cleanup();
        let _ = dynamic
            .spawn_from_prototype(app.world_mut(), "lab:incubator")
            .unwrap();
        app
    }

    fn record(stable_id: u64) -> RuleTraceRecord {
        RuleTraceRecord {
            tick: 1,
            phase: RulePhase::EngineSimulate,
            stable_id,
            rule_id: "lab:heat".into(),
            input_digest: 7,
            trigger_before: None,
            trigger_after: None,
            fired: false,
            actions: Vec::new(),
            conflict: None,
            committed: false,
        }
    }

    #[test]
    fn trace_is_disabled_by_default_and_bounds_capacity() {
        let mut trace = RuleTrace::default();
        assert!(!trace.is_enabled());
        trace.enable();
        trace.set_capacity(MAX_TRACE_RECORDS + 10);
        assert_eq!(trace.capacity(), MAX_TRACE_RECORDS);
        trace.set_capacity(1);
        trace.push_record(record(1));
        trace.push_record(record(2));
        assert_eq!(trace.len(), 1);
        assert_eq!(trace.records()[0].stable_id, 1);
        assert_eq!(trace.overflowed(), 1);
    }

    #[test]
    fn input_digest_is_deterministic_and_changes_with_values() {
        let key = FieldKey {
            component_id: StableTypeId::new(7001),
            field_id: FieldId::new(1),
        };
        let mut a = BTreeMap::new();
        a.insert(key, FieldValue::I32(10));
        let mut b = BTreeMap::new();
        b.insert(key, FieldValue::I32(11));
        assert_eq!(digest_fields(&a), digest_fields(&a));
        assert_ne!(digest_fields(&a), digest_fields(&b));
    }

    #[test]
    fn fired_tracks_interval_due_and_on_enter() {
        assert!(fired(None, Some(Active::Entered), 1));
        assert!(!fired(Some(Active::Entered), Some(Active::Entered), 2));
        assert!(!fired(None, Some(Active::Due(6)), 1));
        assert!(fired(Some(Active::Due(6)), Some(Active::Due(11)), 6));
        assert!(!fired(Some(Active::Due(11)), Some(Active::Due(11)), 6));
    }

    #[test]
    fn fixed_update_trace_toggle_preserves_snapshots_and_reports_commit() {
        let mut off = fixed_host(compile_lab(LAB_RULES), None);
        let mut enabled = RuleTrace::with_capacity(8);
        enabled.enable();
        let mut on = fixed_host(compile_lab(LAB_RULES), Some(enabled));
        for _ in 0..6 {
            off.world_mut().run_schedule(FixedUpdate);
            on.world_mut().run_schedule(FixedUpdate);
        }
        let off_snapshot = capture(off.world()).unwrap();
        let on_snapshot = capture(on.world()).unwrap();
        assert_eq!(off_snapshot, on_snapshot);
        assert_eq!(off_snapshot.tick, 6);
        assert!(off.world().resource::<RuleTrace>().is_empty());
        let trace = on.world().resource::<RuleTrace>();
        assert_eq!(trace.len(), 6);
        assert_eq!(trace.overflowed(), 0);
        assert!(trace.records().iter().all(|record| record.committed));
        assert!(trace
            .records()
            .last()
            .is_some_and(|record| record.fired && record.tick == 6));
    }

    #[test]
    fn fixed_update_conflict_failure_never_reports_commit() {
        let mut enabled = RuleTrace::with_capacity(8);
        enabled.enable();
        let mut app = fixed_host(compile_lab(CONFLICT_RULES), Some(enabled));
        app.world_mut().run_schedule(FixedUpdate);
        let runtime = state(app.world()).unwrap();
        assert_eq!(runtime.tick(), 0);
        assert!(matches!(
            runtime.fault(),
            Some(RuntimeFault::DuplicateWrite { .. })
        ));
        let trace = app.world().resource::<RuleTrace>();
        assert_eq!(trace.len(), 2);
        assert_eq!(trace.faults(), 1);
        assert!(trace.records().iter().all(|record| !record.committed));
        assert!(trace.records().iter().all(|record| matches!(
            record.conflict,
            Some(RuleTraceConflict::DuplicateWrite { .. })
        )));
    }

    #[test]
    fn fixed_update_capacity_overflow_is_counted_without_changing_tick() {
        let mut enabled = RuleTrace::with_capacity(1);
        enabled.enable();
        let mut app = fixed_host(compile_lab(LAB_RULES), Some(enabled));
        for _ in 0..2 {
            app.world_mut().run_schedule(FixedUpdate);
        }
        let runtime = state(app.world()).unwrap();
        assert_eq!(runtime.tick(), 2);
        assert!(runtime.fault().is_none());
        let trace = app.world().resource::<RuleTrace>();
        assert_eq!(trace.len(), 1);
        assert_eq!(trace.overflowed(), 1);
        assert_eq!(trace.records()[0].tick, 1);
        assert!(trace.records()[0].committed);
    }
}
