//! §5.3 schema 2 声明规则编译：严格 JSONC、类型化计划、无 World 句柄。

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};

use super::compiler::{
    is_core_reserved_component, match_manifest_files, validate_namespaced_id, ManifestFileKind,
};
use super::parse::FileCtx;
use super::{
    parse_jsonc, Access, Audience, ComponentDefinition, DeclarationFile, Diagnostic, FieldId,
    FrozenDefinition, StableTypeId, ValueType,
};
use crate::modding::Api4Preflight;
use crate::rules::{MAX_ACTIONS, MAX_RULES, MAX_TICKS, MAX_WATCHERS};

const ROOT_KEYS: &[&str] = &["schema", "definitions", "overrides"];
const RULE_KEYS: &[&str] = &[
    "id", "phase", "priority", "query", "when", "trigger", "actions",
];
const QUERY_KEYS: &[&str] = &["all"];
const WHEN_KEYS: &[&str] = &["all"];
const CONDITION_KEYS: &[&str] = &["op", "left", "right"];
const OPERAND_KEYS: &[&str] = &["field"];
const TRIGGER_KEYS: &[&str] = &["kind", "ticks"];
const ACTION_KEYS: &[&str] = &["op", "write", "target", "step"];
const SCHEMA_VERSION: u32 = 2;

#[cfg(test)]
mod tests;

/// Schema 2 首版允许的通用 Rust 算子。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RuleOp {
    /// `core:eq`
    Eq,
    /// `core:lt`
    Lt,
    /// `core:lte`（`i32`，`<=`）
    Lte,
    /// `core:step_toward_i32`
    StepTowardI32,
}

impl RuleOp {
    /// JSONC 中的稳定操作名。
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Eq => "core:eq",
            Self::Lt => "core:lt",
            Self::Lte => "core:lte",
            Self::StepTowardI32 => "core:step_toward_i32",
        }
    }

    /// 从稳定操作名解析；未知操作返回 `None`。
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "core:eq" => Some(Self::Eq),
            "core:lt" => Some(Self::Lt),
            "core:lte" => Some(Self::Lte),
            "core:step_toward_i32" => Some(Self::StepTowardI32),
            _ => None,
        }
    }
}

/// 宿主请求参数形状。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HostRequestShape {
    /// 无参数。
    NoArgs,
    /// 必需的正 `i32` `amount`。
    PositiveI32Amount,
}

/// 宿主请求动作的已解析参数。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostRequestArgument {
    /// 无参数。
    None,
    /// 正 `i32` amount。
    PositiveI32(i32),
}

/// 宿主显式注册的请求动作签名。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostRequestCapability {
    /// 稳定操作名（包:名字，非 core/engine）。
    pub op: String,
    /// 语义版本（必须大于 0）。
    pub version: u32,
    /// 唯一获授权的完整规则 ID。
    pub rule_id: String,
    /// 允许出现的阶段。
    pub allowed_phases: Vec<RulePhase>,
    /// 参数形状。
    pub shape: HostRequestShape,
}

impl HostRequestCapability {
    /// 构造宿主请求签名。
    #[must_use]
    pub fn new(
        op: impl Into<String>,
        version: u32,
        rule_id: impl Into<String>,
        allowed_phases: impl IntoIterator<Item = RulePhase>,
        shape: HostRequestShape,
    ) -> Self {
        Self {
            op: op.into(),
            version,
            rule_id: rule_id.into(),
            allowed_phases: allowed_phases.into_iter().collect(),
            shape,
        }
    }
}

/// 宿主请求签名注册错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostCapabilityError {
    BuiltinOperation(String),
    InvalidOperationName(String),
    InvalidRuleId(String),
    ReservedNamespace(String),
    InvalidVersion,
    EmptyPhases,
    DuplicateOperation(String),
}

impl std::fmt::Display for HostCapabilityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BuiltinOperation(op) => write!(f, "宿主请求不能覆盖内置操作 {op}"),
            Self::InvalidOperationName(op) => write!(f, "非法宿主请求操作名 {op}"),
            Self::InvalidRuleId(rule) => write!(f, "非法授权规则 ID {rule}"),
            Self::ReservedNamespace(name) => write!(f, "命名空间保留，不能冒充：{name}"),
            Self::InvalidVersion => write!(f, "宿主请求语义版本必须大于 0"),
            Self::EmptyPhases => write!(f, "宿主请求至少允许一个阶段"),
            Self::DuplicateOperation(op) => write!(f, "宿主请求操作已注册：{op}"),
        }
    }
}

impl std::error::Error for HostCapabilityError {}

/// 宿主显式注册的能力允许列表；默认拒绝所有操作和宿主请求。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleCapabilities {
    allowed: BTreeSet<RuleOp>,
    allowed_phases: BTreeSet<RulePhase>,
    host_requests: BTreeMap<String, HostRequestCapability>,
}

impl Default for RuleCapabilities {
    fn default() -> Self {
        Self::new()
    }
}

impl RuleCapabilities {
    /// 空操作允许列表；默认只启用 `engine:simulate`。
    #[must_use]
    pub fn new() -> Self {
        Self {
            allowed: BTreeSet::new(),
            allowed_phases: BTreeSet::from([RulePhase::EngineSimulate]),
            host_requests: BTreeMap::new(),
        }
    }

    /// 注册首版通用核心算子。
    #[must_use]
    pub fn with_core_ops() -> Self {
        let mut capabilities = Self::new();
        capabilities
            .register(RuleOp::Eq)
            .register(RuleOp::Lt)
            .register(RuleOp::Lte)
            .register(RuleOp::StepTowardI32);
        capabilities
    }

    /// 显式注册一个 Rust 能力。
    pub fn register(&mut self, op: RuleOp) -> &mut Self {
        self.allowed.insert(op);
        self
    }

    /// 是否允许调用该操作。
    #[must_use]
    pub fn allows(&self, op: RuleOp) -> bool {
        self.allowed.contains(&op)
    }

    /// 显式启用 `engine:reaction` 阶段。
    pub fn enable_reaction(&mut self) -> &mut Self {
        self.allowed_phases.insert(RulePhase::EngineReaction);
        self
    }

    /// 显式启用某个阶段。
    pub fn enable_phase(&mut self, phase: RulePhase) -> &mut Self {
        self.allowed_phases.insert(phase);
        self
    }

    /// 该阶段是否已启用。
    #[must_use]
    pub fn allows_phase(&self, phase: RulePhase) -> bool {
        self.allowed_phases.contains(&phase)
    }

    /// 注册宿主请求签名；拒绝覆盖内置或重复注册。
    pub fn register_host_request(
        &mut self,
        signature: HostRequestCapability,
    ) -> Result<&mut Self, HostCapabilityError> {
        if RuleOp::from_name(&signature.op).is_some() {
            return Err(HostCapabilityError::BuiltinOperation(signature.op));
        }
        if !valid_host_namespaced(&signature.op) {
            return Err(HostCapabilityError::InvalidOperationName(signature.op));
        }
        if is_reserved_namespace(&signature.op) {
            return Err(HostCapabilityError::ReservedNamespace(signature.op));
        }
        if !valid_host_namespaced(&signature.rule_id) {
            return Err(HostCapabilityError::InvalidRuleId(signature.rule_id));
        }
        // 宿主可以显式授权可信 core: 规则，但 engine: 仍由宿主保留，不能注册。
        if is_engine_namespace(&signature.rule_id) {
            return Err(HostCapabilityError::ReservedNamespace(signature.rule_id));
        }
        if signature.version == 0 {
            return Err(HostCapabilityError::InvalidVersion);
        }
        if signature.allowed_phases.is_empty() {
            return Err(HostCapabilityError::EmptyPhases);
        }
        if self.host_requests.contains_key(&signature.op) {
            return Err(HostCapabilityError::DuplicateOperation(signature.op));
        }
        self.host_requests.insert(signature.op.clone(), signature);
        Ok(self)
    }

    /// 按操作名读取宿主请求签名。
    #[must_use]
    pub fn host_request(&self, op: &str) -> Option<&HostRequestCapability> {
        self.host_requests.get(op)
    }

    /// 按操作名升序遍历已注册的宿主请求签名。
    pub fn host_requests(&self) -> impl Iterator<Item = &HostRequestCapability> {
        self.host_requests.values()
    }
}

fn valid_host_namespaced(value: &str) -> bool {
    let Some((package, name)) = value.split_once(':') else {
        return false;
    };
    let package_ok = !package.is_empty()
        && package.len() <= 64
        && package
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'));
    let bytes = name.as_bytes();
    let name_ok = !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_');
    package_ok && name_ok
}

fn is_reserved_namespace(value: &str) -> bool {
    matches!(
        value.split_once(':').map(|(package, _)| package),
        Some("core" | "engine")
    )
}

fn is_engine_namespace(value: &str) -> bool {
    matches!(
        value.split_once(':').map(|(package, _)| package),
        Some("engine")
    )
}

/// 通用逻辑阶段。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RulePhase {
    /// `engine:simulate`
    EngineSimulate,
    /// `engine:reaction`（需显式启用）
    EngineReaction,
}

impl RulePhase {
    /// JSONC 中的稳定阶段名。
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::EngineSimulate => "engine:simulate",
            Self::EngineReaction => "engine:reaction",
        }
    }

    /// 从稳定阶段名解析。
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "engine:simulate" => Some(Self::EngineSimulate),
            "engine:reaction" => Some(Self::EngineReaction),
            _ => None,
        }
    }
}

/// 常量操作数。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConstValue {
    /// `i32` 常量。
    I32(i32),
    /// `bool` 常量。
    Bool(bool),
}

impl ConstValue {
    /// 常量类型。
    #[must_use]
    pub const fn value_type(self) -> ValueType {
        match self {
            Self::I32(_) => ValueType::I32,
            Self::Bool(_) => ValueType::Bool,
        }
    }
}

/// 已解析到稳定类型与字段 ID 的字段地址。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldAddress {
    pub component: String,
    pub component_id: StableTypeId,
    pub field: String,
    pub field_id: FieldId,
    pub value_type: ValueType,
    pub unit: Option<String>,
    pub access: Access,
    pub min: Option<i32>,
    pub max: Option<i32>,
}

/// 类型化值表达式。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ValueExpr {
    /// 读取字段。
    Field(FieldAddress),
    /// 常量。
    Const(ConstValue),
}

impl ValueExpr {
    /// 表达式类型。
    #[must_use]
    pub fn value_type(&self) -> ValueType {
        match self {
            Self::Field(field) => field.value_type,
            Self::Const(value) => value.value_type(),
        }
    }

    fn unit(&self) -> Option<&str> {
        match self {
            Self::Field(field) => field.unit.as_deref(),
            Self::Const(_) => None,
        }
    }
}

/// 类型化比较条件。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConditionPlan {
    /// `core:eq`
    Eq { left: ValueExpr, right: ValueExpr },
    /// `core:lt`，两侧均为 `i32`。
    Lt { left: ValueExpr, right: ValueExpr },
    /// `core:lte`，两侧均为 `i32`。
    Lte { left: ValueExpr, right: ValueExpr },
}

/// 查询所要求的组件类型集合。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueryComponent {
    pub id: String,
    pub type_id: StableTypeId,
}

/// 类型化查询计划。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueryPlan {
    /// 无序组件集合；编译时按稳定类型 ID 升序排列，最多 `MAX_WATCHERS` 项。
    pub all: Vec<QueryComponent>,
}

/// 触发计划。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TriggerPlan {
    /// 条件曾满足后间隔指定固定步再次触发。
    Interval {
        /// 固定步数。
        ticks: u32,
    },
    /// 条件首次满足时触发一次；持续满足不重发，解除后再次满足再触发。
    OnEnter,
}

/// 类型化动作；动作顺序由 `Vec` 保留。
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(
    clippy::large_enum_variant,
    reason = "冻结计划保留内联操作数，避免改变公开的动作构造接口"
)]
pub enum ActionPlan {
    /// `core:step_toward_i32`
    StepTowardI32 {
        write: FieldAddress,
        target: ValueExpr,
        step: ValueExpr,
    },
    /// 宿主注册的通用请求动作。
    HostRequest {
        op: String,
        version: u32,
        rule_id: String,
        phase: RulePhase,
        argument: HostRequestArgument,
    },
}

/// 单条已编译规则。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RulePlan {
    pub id: String,
    pub phase: RulePhase,
    pub priority: i16,
    pub query: QueryPlan,
    /// 条件列表，保持输入顺序，最多 `MAX_WATCHERS` 项。
    pub when: Vec<ConditionPlan>,
    pub trigger: TriggerPlan,
    /// 动作列表，保持输入顺序。
    pub actions: Vec<ActionPlan>,
}

/// 全部已编译规则，按稳定规则 ID 升序；动作顺序保持不变。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompiledRules {
    rules: BTreeMap<String, RulePlan>,
}

impl CompiledRules {
    /// 按 ID 取规则。
    #[must_use]
    pub fn rule(&self, id: &str) -> Option<&RulePlan> {
        self.rules.get(id)
    }

    /// 按稳定 ID 升序遍历规则。
    pub fn rules(&self) -> impl Iterator<Item = &RulePlan> {
        self.rules.values()
    }

    /// 规则数量。
    #[must_use]
    pub fn len(&self) -> usize {
        self.rules.len()
    }

    /// 是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }
}

impl Api4Preflight {
    /// 按 API4 预检计划与冻结目录编译内存规则文件。
    pub fn compile_rules(
        &self,
        catalog: &FrozenDefinition,
        files: &[DeclarationFile],
        capabilities: &RuleCapabilities,
    ) -> Result<CompiledRules, Diagnostic> {
        compile_rules(self, catalog, files, capabilities)
    }
}

/// 编译按包与文件名标记的规则文件。
pub fn compile_rules(
    preflight: &Api4Preflight,
    catalog: &FrozenDefinition,
    files: &[DeclarationFile],
    capabilities: &RuleCapabilities,
) -> Result<CompiledRules, Diagnostic> {
    let ordered = match_manifest_files(preflight, files, ManifestFileKind::Rules)?;
    let mut rules = BTreeMap::new();
    for file in ordered {
        let value = parse_jsonc(file)?;
        let ctx = FileCtx::new(file);
        parse_document(&ctx, &value, preflight, catalog, capabilities, &mut rules)?;
    }
    Ok(CompiledRules { rules })
}

fn parse_document(
    ctx: &FileCtx<'_>,
    value: &Value,
    preflight: &Api4Preflight,
    catalog: &FrozenDefinition,
    capabilities: &RuleCapabilities,
    rules: &mut BTreeMap<String, RulePlan>,
) -> Result<(), Diagnostic> {
    let object = ctx.object(value, "$")?;
    ctx.check_keys(object, "", ROOT_KEYS)?;
    let schema = ctx.u32(object, "", "schema")?;
    if schema != SCHEMA_VERSION {
        return Err(ctx.err(
            "schema",
            format!("仅支持 schema {SCHEMA_VERSION}，收到 {schema}"),
        ));
    }
    let (definitions_value, definitions_path) = ctx.value(object, "", "definitions")?;
    let definitions = ctx.array(definitions_value, &definitions_path)?;
    let (overrides_value, overrides_path) = ctx.value(object, "", "overrides")?;
    let overrides = ctx.array(overrides_value, &overrides_path)?;
    if !overrides.is_empty() {
        return Err(ctx.err(overrides_path, "暂不支持非空 overrides，首版只接受 []"));
    }
    for (index, item) in definitions.iter().enumerate() {
        let base = format!("{definitions_path}[{index}]");
        let rule = parse_rule(ctx, item, &base, preflight, catalog, capabilities)?;
        if rules.contains_key(&rule.id) {
            return Err(ctx.err(format!("{base}.id"), format!("重复规则 ID {}", rule.id)));
        }
        if rules.len() >= MAX_RULES {
            return Err(ctx.err(
                format!("{base}.id"),
                format!("规则数量超过上限 {MAX_RULES}"),
            ));
        }
        rules.insert(rule.id.clone(), rule);
    }
    Ok(())
}

struct ParseContext<'a> {
    preflight: &'a Api4Preflight,
    catalog: &'a FrozenDefinition,
    capabilities: &'a RuleCapabilities,
}

fn parse_rule(
    ctx: &FileCtx<'_>,
    value: &Value,
    base: &str,
    preflight: &Api4Preflight,
    catalog: &FrozenDefinition,
    capabilities: &RuleCapabilities,
) -> Result<RulePlan, Diagnostic> {
    let object = ctx.object(value, base)?;
    ctx.check_keys(object, base, RULE_KEYS)?;
    let id = ctx.string(object, base, "id")?;
    validate_namespaced_id(ctx, id, &format!("{base}.id"))?;
    let phase = parse_phase(ctx, object, base, capabilities)?;
    let priority = parse_priority(ctx, object, base)?;
    let query = parse_query(ctx, object, base, preflight, catalog)?;
    let query_ids: BTreeSet<&str> = query.all.iter().map(|item| item.id.as_str()).collect();
    let parse = ParseContext {
        preflight,
        catalog,
        capabilities,
    };
    let when = parse_when(ctx, object, base, &parse, &query_ids)?;
    let trigger = parse_trigger(ctx, object, base)?;
    let actions = parse_actions(ctx, object, base, &parse, &query_ids, id, phase)?;
    let rule = RulePlan {
        id: id.to_string(),
        phase,
        priority,
        query,
        when,
        trigger,
        actions,
    };
    validate_field_visibility(ctx, preflight, catalog, &rule, base)?;
    Ok(rule)
}

/// 普通规则引用其他包字段的保守可见性约束：同包字段与 `subscribers` 公开字段可用，
/// 其余跨包字段即使位于硬依赖闭包内也不得作为条件或动作操作数。
pub(crate) fn cross_package_field_allowed(
    package: &str,
    component: &str,
    audience: Audience,
) -> bool {
    let component_package = component
        .split_once(':')
        .map_or(component, |(target, _)| target);
    component_package == package || audience == Audience::Subscribers
}

pub(crate) fn package_has_host_field_trust(preflight: &Api4Preflight, package: &str) -> bool {
    preflight
        .manifest(package)
        .is_some_and(|manifest| manifest.trusted_core || manifest.trusted_engine)
}

fn validate_field_visibility(
    ctx: &FileCtx<'_>,
    preflight: &Api4Preflight,
    catalog: &FrozenDefinition,
    rule: &RulePlan,
    base: &str,
) -> Result<(), Diagnostic> {
    if package_has_host_field_trust(preflight, &ctx.file.package) {
        return Ok(());
    }
    for (index, condition) in rule.when.iter().enumerate() {
        let path = format!("{base}.when.all[{index}]");
        let (left, right) = match condition {
            ConditionPlan::Eq { left, right }
            | ConditionPlan::Lt { left, right }
            | ConditionPlan::Lte { left, right } => (left, right),
        };
        validate_operand_visibility(
            ctx,
            catalog,
            &ctx.file.package,
            left,
            &format!("{path}.left.field"),
        )?;
        validate_operand_visibility(
            ctx,
            catalog,
            &ctx.file.package,
            right,
            &format!("{path}.right.field"),
        )?;
    }
    for (index, action) in rule.actions.iter().enumerate() {
        if let ActionPlan::StepTowardI32 {
            write,
            target,
            step,
        } = action
        {
            let path = format!("{base}.actions[{index}]");
            validate_address_visibility(
                ctx,
                catalog,
                &ctx.file.package,
                write,
                &format!("{path}.write"),
            )?;
            validate_operand_visibility(
                ctx,
                catalog,
                &ctx.file.package,
                target,
                &format!("{path}.target.field"),
            )?;
            validate_operand_visibility(
                ctx,
                catalog,
                &ctx.file.package,
                step,
                &format!("{path}.step.field"),
            )?;
        }
    }
    Ok(())
}

fn validate_operand_visibility(
    ctx: &FileCtx<'_>,
    catalog: &FrozenDefinition,
    package: &str,
    operand: &ValueExpr,
    path: &str,
) -> Result<(), Diagnostic> {
    match operand {
        ValueExpr::Field(address) => {
            validate_address_visibility(ctx, catalog, package, address, path)
        }
        ValueExpr::Const(_) => Ok(()),
    }
}

fn validate_address_visibility(
    ctx: &FileCtx<'_>,
    catalog: &FrozenDefinition,
    package: &str,
    address: &FieldAddress,
    path: &str,
) -> Result<(), Diagnostic> {
    let Some(component) = catalog.component(&address.component) else {
        return Ok(());
    };
    let Some(field) = component.field(&address.field) else {
        return Ok(());
    };
    if cross_package_field_allowed(package, &address.component, field.audience) {
        return Ok(());
    }
    Err(ctx.err(
        path,
        format!(
            "普通规则禁止引用其他包受限字段 {}.{}（audience={}，未获专门宿主授权）；仅允许同包字段或外部 subscribers 公开字段",
            address.component,
            address.field,
            audience_name(field.audience)
        ),
    ))
}

fn audience_name(audience: Audience) -> &'static str {
    match audience {
        Audience::ServerOnly => "server_only",
        Audience::Owner => "owner",
        Audience::Subscribers => "subscribers",
    }
}

fn parse_phase(
    ctx: &FileCtx<'_>,
    object: &Map<String, Value>,
    base: &str,
    capabilities: &RuleCapabilities,
) -> Result<RulePhase, Diagnostic> {
    let name = ctx.string(object, base, "phase")?;
    let phase = RulePhase::from_name(name).ok_or_else(|| {
        ctx.err(
            format!("{base}.phase"),
            format!("未知阶段 {name}，仅支持 engine:simulate / engine:reaction"),
        )
    })?;
    if !capabilities.allows_phase(phase) {
        return Err(ctx.err(
            format!("{base}.phase"),
            format!("阶段 {} 未显式启用", phase.name()),
        ));
    }
    Ok(phase)
}

fn parse_priority(
    ctx: &FileCtx<'_>,
    object: &Map<String, Value>,
    base: &str,
) -> Result<i16, Diagnostic> {
    let value = ctx.i32(object, base, "priority")?;
    i16::try_from(value).map_err(|_| ctx.err(format!("{base}.priority"), "priority 超出 i16 范围"))
}

fn parse_query(
    ctx: &FileCtx<'_>,
    object: &Map<String, Value>,
    base: &str,
    preflight: &Api4Preflight,
    catalog: &FrozenDefinition,
) -> Result<QueryPlan, Diagnostic> {
    let (query_value, query_path) = ctx.value(object, base, "query")?;
    let query = ctx.object(query_value, &query_path)?;
    ctx.check_keys(query, &query_path, QUERY_KEYS)?;
    let (all_value, all_path) = ctx.value(query, &query_path, "all")?;
    let all = ctx.array(all_value, &all_path)?;
    if all.is_empty() {
        return Err(ctx.err(all_path, "query.all 至少包含一个组件"));
    }
    if all.len() > MAX_WATCHERS {
        return Err(ctx.err(
            all_path,
            format!("query.all 数量 {} 超过上限 {MAX_WATCHERS}", all.len()),
        ));
    }
    let mut seen = BTreeSet::new();
    let mut components = Vec::with_capacity(all.len());
    for (index, item) in all.iter().enumerate() {
        let path = format!("{all_path}[{index}]");
        let id = ctx.str_value(item, &path)?;
        let component = resolve_component(ctx, preflight, catalog, id, &path)?;
        if !seen.insert(id) {
            return Err(ctx.err(path, format!("query.all 重复组件 {id}")));
        }
        components.push(QueryComponent {
            id: component.id.clone(),
            type_id: component.type_id,
        });
    }
    components.sort_by_key(|component| component.type_id);
    Ok(QueryPlan { all: components })
}

fn resolve_component<'a>(
    ctx: &FileCtx<'_>,
    preflight: &Api4Preflight,
    catalog: &'a FrozenDefinition,
    id: &str,
    path: &str,
) -> Result<&'a ComponentDefinition, Diagnostic> {
    preflight
        .check_declaration_reference(&ctx.file.package, id)
        .map_err(|error| ctx.err(path, format!("组件引用越权或无效：{}", error.message)))?;
    catalog
        .component(id)
        .ok_or_else(|| ctx.err(path, format!("冻结目录中不存在组件 {id}")))
}

fn parse_when(
    ctx: &FileCtx<'_>,
    object: &Map<String, Value>,
    base: &str,
    parse: &ParseContext<'_>,
    query_ids: &BTreeSet<&str>,
) -> Result<Vec<ConditionPlan>, Diagnostic> {
    let (when_value, when_path) = ctx.value(object, base, "when")?;
    let when = ctx.object(when_value, &when_path)?;
    ctx.check_keys(when, &when_path, WHEN_KEYS)?;
    let (all_value, all_path) = ctx.value(when, &when_path, "all")?;
    let all = ctx.array(all_value, &all_path)?;
    if all.is_empty() {
        return Err(ctx.err(all_path, "when.all 至少包含一个条件"));
    }
    if all.len() > MAX_WATCHERS {
        return Err(ctx.err(
            all_path,
            format!("when.all 数量 {} 超过上限 {MAX_WATCHERS}", all.len()),
        ));
    }
    let mut conditions = Vec::with_capacity(all.len());
    for (index, item) in all.iter().enumerate() {
        let path = format!("{all_path}[{index}]");
        conditions.push(parse_condition(ctx, item, &path, parse, query_ids)?);
    }
    Ok(conditions)
}

fn parse_condition(
    ctx: &FileCtx<'_>,
    value: &Value,
    base: &str,
    parse: &ParseContext<'_>,
    query_ids: &BTreeSet<&str>,
) -> Result<ConditionPlan, Diagnostic> {
    let object = ctx.object(value, base)?;
    ctx.check_keys(object, base, CONDITION_KEYS)?;
    let op_name = ctx.string(object, base, "op")?;
    let op = RuleOp::from_name(op_name)
        .ok_or_else(|| ctx.err(format!("{base}.op"), format!("未知操作 {op_name}")))?;
    if !parse.capabilities.allows(op) {
        return Err(ctx.err(
            format!("{base}.op"),
            format!("操作 {op_name} 未在宿主能力允许列表"),
        ));
    }
    if !matches!(op, RuleOp::Eq | RuleOp::Lt | RuleOp::Lte) {
        return Err(ctx.err(format!("{base}.op"), format!("操作 {op_name} 不能用于条件")));
    }
    let (left_value, left_path) = ctx.value(object, base, "left")?;
    let left = parse_value_expr(ctx, left_value, &left_path, parse, query_ids)?;
    let (right_value, right_path) = ctx.value(object, base, "right")?;
    let right = parse_value_expr(ctx, right_value, &right_path, parse, query_ids)?;
    match op {
        RuleOp::Eq => {
            let left_type = left.value_type();
            let right_type = right.value_type();
            if left_type != right_type || !matches!(left_type, ValueType::I32 | ValueType::Bool) {
                return Err(ctx.err(
                    right_path,
                    format!(
                        "core:eq 类型不匹配：{:?} 与 {:?}，仅支持同类型 i32 / bool",
                        left_type, right_type
                    ),
                ));
            }
            check_units(ctx, left.unit(), right.unit(), &right_path)?;
            Ok(ConditionPlan::Eq { left, right })
        }
        RuleOp::Lt | RuleOp::Lte => {
            let op_name = op.name();
            if left.value_type() != ValueType::I32 {
                return Err(ctx.err(left_path, format!("{op_name} 左值要求 i32")));
            }
            if right.value_type() != ValueType::I32 {
                return Err(ctx.err(right_path, format!("{op_name} 右值要求 i32")));
            }
            check_units(ctx, left.unit(), right.unit(), &right_path)?;
            if op == RuleOp::Lt {
                Ok(ConditionPlan::Lt { left, right })
            } else {
                Ok(ConditionPlan::Lte { left, right })
            }
        }
        RuleOp::StepTowardI32 => {
            Err(ctx.err(format!("{base}.op"), "core:step_toward_i32 只能用于动作"))
        }
    }
}

fn check_units(
    ctx: &FileCtx<'_>,
    left: Option<&str>,
    right: Option<&str>,
    path: &str,
) -> Result<(), Diagnostic> {
    if let (Some(left), Some(right)) = (left, right) {
        if left != right {
            return Err(ctx.err(path, format!("单位不匹配：{left} 与 {right}")));
        }
    }
    Ok(())
}

fn parse_value_expr(
    ctx: &FileCtx<'_>,
    value: &Value,
    path: &str,
    parse: &ParseContext<'_>,
    query_ids: &BTreeSet<&str>,
) -> Result<ValueExpr, Diagnostic> {
    match value {
        Value::Object(object) => {
            ctx.check_keys(object, path, OPERAND_KEYS)?;
            let reference = ctx.string(object, path, "field")?;
            let field = resolve_field(ctx, parse, query_ids, reference, &format!("{path}.field"))?;
            Ok(ValueExpr::Field(field))
        }
        Value::Bool(boolean) => Ok(ValueExpr::Const(ConstValue::Bool(*boolean))),
        Value::Number(number) => {
            let integer = number
                .as_i64()
                .and_then(|value| i32::try_from(value).ok())
                .ok_or_else(|| ctx.err(path, "常量仅支持 i32 整数或 bool"))?;
            Ok(ValueExpr::Const(ConstValue::I32(integer)))
        }
        _ => Err(ctx.err(path, "操作数必须为字段引用、i32 整数或 bool")),
    }
}

fn resolve_field(
    ctx: &FileCtx<'_>,
    parse: &ParseContext<'_>,
    query_ids: &BTreeSet<&str>,
    reference: &str,
    path: &str,
) -> Result<FieldAddress, Diagnostic> {
    let Some((component_id, field_name)) = reference.rsplit_once('.') else {
        return Err(ctx.err(path, format!("字段引用 {reference} 必须为 组件.字段")));
    };
    if !query_ids.contains(component_id) {
        return Err(ctx.err(
            path,
            format!("字段 {reference} 的组件 {component_id} 未包含在 query.all 中"),
        ));
    }
    let component = resolve_component(ctx, parse.preflight, parse.catalog, component_id, path)?;
    let field = component
        .fields
        .get(field_name)
        .ok_or_else(|| ctx.err(path, format!("组件 {component_id} 没有字段 {field_name}")))?;
    Ok(FieldAddress {
        component: component.id.clone(),
        component_id: component.type_id,
        field: field.name.clone(),
        field_id: field.id,
        value_type: field.value_type,
        unit: field.unit.clone(),
        access: component.access,
        min: field.min,
        max: field.max,
    })
}

fn parse_trigger(
    ctx: &FileCtx<'_>,
    object: &Map<String, Value>,
    base: &str,
) -> Result<TriggerPlan, Diagnostic> {
    let (trigger_value, trigger_path) = ctx.value(object, base, "trigger")?;
    let trigger = ctx.object(trigger_value, &trigger_path)?;
    ctx.check_keys(trigger, &trigger_path, TRIGGER_KEYS)?;
    let kind = ctx.string(trigger, &trigger_path, "kind")?;
    match kind {
        "interval" => {
            let ticks = ctx.u32(trigger, &trigger_path, "ticks")?;
            if !(1..=MAX_TICKS).contains(&ticks) {
                return Err(ctx.err(
                    format!("{trigger_path}.ticks"),
                    format!("interval ticks {ticks} 必须在 1..={MAX_TICKS}"),
                ));
            }
            Ok(TriggerPlan::Interval { ticks })
        }
        "on_enter" => {
            if trigger.contains_key("ticks") {
                return Err(ctx.err(format!("{trigger_path}.ticks"), "on_enter 触发不接受 ticks"));
            }
            Ok(TriggerPlan::OnEnter)
        }
        other => Err(ctx.err(
            format!("{trigger_path}.kind"),
            format!("未知触发类型 {other}，仅支持 interval / on_enter"),
        )),
    }
}

fn parse_actions(
    ctx: &FileCtx<'_>,
    object: &Map<String, Value>,
    base: &str,
    parse: &ParseContext<'_>,
    query_ids: &BTreeSet<&str>,
    rule_id: &str,
    phase: RulePhase,
) -> Result<Vec<ActionPlan>, Diagnostic> {
    let (actions_value, actions_path) = ctx.value(object, base, "actions")?;
    let actions = ctx.array(actions_value, &actions_path)?;
    if actions.is_empty() || actions.len() > MAX_ACTIONS {
        return Err(ctx.err(
            actions_path,
            format!("actions 数量必须在 1..={MAX_ACTIONS}"),
        ));
    }
    let mut plans = Vec::with_capacity(actions.len());
    for (index, item) in actions.iter().enumerate() {
        let path = format!("{actions_path}[{index}]");
        plans.push(parse_action(
            ctx, item, &path, parse, query_ids, rule_id, phase,
        )?);
    }
    Ok(plans)
}

fn parse_action(
    ctx: &FileCtx<'_>,
    value: &Value,
    base: &str,
    parse: &ParseContext<'_>,
    query_ids: &BTreeSet<&str>,
    rule_id: &str,
    phase: RulePhase,
) -> Result<ActionPlan, Diagnostic> {
    let object = ctx.object(value, base)?;
    let op_name = ctx.string(object, base, "op")?;
    if let Some(op) = RuleOp::from_name(op_name) {
        ctx.check_keys(object, base, ACTION_KEYS)?;
        if !parse.capabilities.allows(op) {
            return Err(ctx.err(
                format!("{base}.op"),
                format!("操作 {op_name} 未在宿主能力允许列表"),
            ));
        }
        if op != RuleOp::StepTowardI32 {
            return Err(ctx.err(
                format!("{base}.op"),
                format!("动作只支持 core:step_toward_i32，收到 {op_name}"),
            ));
        }
        return parse_step_action(ctx, object, base, parse, query_ids);
    }
    let Some(signature) = parse.capabilities.host_request(op_name) else {
        return Err(ctx.err(format!("{base}.op"), format!("未知操作 {op_name}")));
    };
    parse_host_request_action(ctx, object, base, op_name, signature, rule_id, phase)
}

fn parse_step_action(
    ctx: &FileCtx<'_>,
    object: &Map<String, Value>,
    base: &str,
    parse: &ParseContext<'_>,
    query_ids: &BTreeSet<&str>,
) -> Result<ActionPlan, Diagnostic> {
    let write_reference = ctx.string(object, base, "write")?;
    let write_path = format!("{base}.write");
    let write = resolve_field(ctx, parse, query_ids, write_reference, &write_path)?;
    if write.access == Access::ReadOnly {
        return Err(ctx.err(write_path, format!("禁止写只读字段 {write_reference}")));
    }
    if is_core_reserved_component(&write.component, write.component_id) {
        return Err(ctx.err(
            write_path,
            format!(
                "禁止通过 core:step_toward_i32 写 core 保留组件 {}",
                write.component
            ),
        ));
    }
    if write.value_type != ValueType::I32 {
        return Err(ctx.err(write_path, "core:step_toward_i32 写入字段必须是 i32"));
    }
    let (target_value, target_path) = ctx.value(object, base, "target")?;
    let target = parse_value_expr(ctx, target_value, &target_path, parse, query_ids)?;
    if target.value_type() != ValueType::I32 {
        return Err(ctx.err(target_path, "target 必须是 i32"));
    }
    let (step_value, step_path) = ctx.value(object, base, "step")?;
    let step = parse_value_expr(ctx, step_value, &step_path, parse, query_ids)?;
    if step.value_type() != ValueType::I32 {
        return Err(ctx.err(step_path, "step 必须是 i32"));
    }
    validate_positive_step(ctx, &step, &step_path)?;
    check_units(ctx, write.unit.as_deref(), target.unit(), &target_path)?;
    check_units(ctx, write.unit.as_deref(), step.unit(), &step_path)?;
    check_units(ctx, target.unit(), step.unit(), &step_path)?;
    Ok(ActionPlan::StepTowardI32 {
        write,
        target,
        step,
    })
}

fn parse_host_request_action(
    ctx: &FileCtx<'_>,
    object: &Map<String, Value>,
    base: &str,
    op_name: &str,
    signature: &HostRequestCapability,
    rule_id: &str,
    phase: RulePhase,
) -> Result<ActionPlan, Diagnostic> {
    if signature.rule_id != rule_id {
        return Err(ctx.err(
            format!("{base}.op"),
            format!("宿主请求 {op_name} 未授权给规则 {rule_id}"),
        ));
    }
    if !signature.allowed_phases.contains(&phase) {
        return Err(ctx.err(
            format!("{base}.op"),
            format!("宿主请求 {op_name} 不允许用于阶段 {}", phase.name()),
        ));
    }
    let argument = match signature.shape {
        HostRequestShape::NoArgs => {
            ctx.check_keys(object, base, &["op"])?;
            HostRequestArgument::None
        }
        HostRequestShape::PositiveI32Amount => {
            ctx.check_keys(object, base, &["op", "amount"])?;
            let amount = ctx.i32(object, base, "amount")?;
            if amount <= 0 {
                return Err(ctx.err(
                    format!("{base}.amount"),
                    format!("宿主请求 amount 必须为正 i32，收到 {amount}"),
                ));
            }
            HostRequestArgument::PositiveI32(amount)
        }
    };
    Ok(ActionPlan::HostRequest {
        op: op_name.to_string(),
        version: signature.version,
        rule_id: rule_id.to_string(),
        phase,
        argument,
    })
}

fn validate_positive_step(
    ctx: &FileCtx<'_>,
    step: &ValueExpr,
    path: &str,
) -> Result<(), Diagnostic> {
    match step {
        ValueExpr::Const(ConstValue::I32(value)) if *value > 0 => Ok(()),
        ValueExpr::Const(ConstValue::I32(value)) => {
            Err(ctx.err(path, format!("步长必须为正整数，收到常量 {value}")))
        }
        ValueExpr::Field(field) if field.min.is_some_and(|min| min >= 1) => Ok(()),
        ValueExpr::Field(field) => Err(ctx.err(
            path,
            format!(
                "步长字段 {} 必须声明 min >= 1，实际为 {:?}",
                field.field, field.min
            ),
        )),
        ValueExpr::Const(ConstValue::Bool(_)) => Err(ctx.err(path, "步长必须是正整数")),
    }
}
