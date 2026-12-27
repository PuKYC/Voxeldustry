//! 生存规则的宿主 schema、死亡验证与规则程序类型。
use super::planner::Kernel;
use game_engine::rules::{
    BuildDiagnostic, BuildErrors, Comparison, Compiled, Definition, DiagnosticCode,
    DiagnosticLocation, Error, Trigger,
};
use serde::de::{value::MapAccessDeserializer, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;
use std::ops::Deref;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum Phase {
    PreCombat = 0,
    Reaction = 1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[repr(u8)]
pub enum Attribute {
    #[serde(rename = "core:health")]
    Health = 0,
    #[serde(rename = "core:hunger")]
    Hunger = 1,
}

// 只接受字符串，拒绝外部标签枚举的 {"reaction": null} 等等价表示。
impl<'de> Deserialize<'de> for Phase {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match String::deserialize(d)?.as_str() {
            "pre_combat" => Ok(Self::PreCombat),
            "reaction" => Ok(Self::Reaction),
            s => Err(serde::de::Error::custom(format!(
                "R003_BAD_PHASE unknown phase {s}, expected pre_combat or reaction"
            ))),
        }
    }
}

impl<'de> Deserialize<'de> for Attribute {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match String::deserialize(d)?.as_str() {
            "core:health" => Ok(Self::Health),
            "core:hunger" => Ok(Self::Hunger),
            s => Err(serde::de::Error::custom(format!(
                "R001_UNKNOWN_FACT {s}, expected core:health or core:hunger"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(tag = "type")]
pub enum Action {
    #[serde(rename = "core:damage")]
    Damage { amount: i32 },
    #[serde(rename = "core:request_death")]
    RequestDeath,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
pub struct Condition {
    pub attribute: Attribute,
    pub lte: i32,
}

impl Condition {
    pub fn matches(self, value: Option<i32>) -> bool {
        Comparison::Lte(self.lte).matches(value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
pub struct Rule {
    pub id: String,
    pub enabled: bool,
    pub phase: Phase,
    pub priority: i16,
    pub when: Condition,
    pub trigger: Trigger,
    pub actions: Vec<Action>,
}

/// 宿主生存规则的规范化程序。通用编译、依赖索引和分组由引擎提供。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program(Compiled<Rule>);

impl Program {
    pub fn compile(rules: Vec<Rule>) -> Result<Self, Error> {
        Compiled::compile(rules).map(Self)
    }

    pub fn compile_with_locations(
        rules: Vec<Rule>,
        locations: &BTreeMap<String, DiagnosticLocation>,
    ) -> Result<Self, Error> {
        Compiled::compile_with_locations(rules, locations).map(Self)
    }
}

impl Deref for Program {
    type Target = Compiled<Rule>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

// derive 默认也接受按字段位置排列的数组。先要求 map，再直接转发键值流，
// 保留重复键检测。
macro_rules! object {
    ($ty:ty, $decode:expr) => {
        impl<'de> Deserialize<'de> for $ty {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                struct Object;
                impl<'de> Visitor<'de> for Object {
                    type Value = $ty;
                    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        f.write_str(concat!(stringify!($ty), " object"))
                    }
                    fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                        ($decode)(MapAccessDeserializer::new(map))
                    }
                }
                d.deserialize_map(Object)
            }
        }
    };
}

macro_rules! record {
    ($ty:ident) => {
        object!($ty, $ty::deserialize);
        impl Serialize for $ty {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                $ty::serialize(self, s)
            }
        }
    };
}
record!(Condition);
record!(Rule);

// 缺省允许，显式 null 拒绝。type 必须是字符串，禁止按枚举下标解码。
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

object!(Action, |d| {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Raw {
        r#type: String,
        #[serde(default, deserialize_with = "present")]
        amount: Option<i32>,
    }
    let raw = Raw::deserialize(d)?;
    match (raw.r#type.as_str(), raw.amount) {
        ("core:damage", Some(amount)) => Ok(Action::Damage { amount }),
        ("core:request_death", None) => Ok(Action::RequestDeath),
        _ => Err(serde::de::Error::custom(format!(
            "R005_MISSING_BINDING unknown action {}: expected core:damage with amount or core:request_death without amount",
            raw.r#type
        ))),
    }
});

impl Rule {
    /// 两个操作均要求生命；读取饥饿时还需订阅生命组件的增删。
    pub fn required(&self) -> &'static [Attribute] {
        match self.when.attribute {
            Attribute::Health => &[Attribute::Health],
            Attribute::Hunger => &[Attribute::Health, Attribute::Hunger],
        }
    }
}

impl Rule {
    fn phase_name(phase: Phase) -> &'static str {
        match phase {
            Phase::PreCombat => "pre_combat",
            Phase::Reaction => "reaction",
        }
    }

    fn binding_diagnostics(&self) -> BuildErrors {
        let mut errors = BuildErrors::new();
        if self.id == "core:death"
            && (!self.enabled
                || self.when.attribute != Attribute::Health
                || self.actions != [Action::RequestDeath])
        {
            errors.push(
                BuildDiagnostic::new(
                    DiagnosticCode::ReservedOp,
                    "core:death requires enabled, core:health and one core:request_death",
                )
                .with_rule(&self.id)
                .with_operation("core:request_death")
                .with_field("core:death")
                .with_expected("enabled, when.attribute=core:health, actions=[core:request_death]")
                .with_actual(format!(
                    "enabled={}, attribute={:?}, actions={:?}",
                    self.enabled, self.when.attribute, self.actions
                ))
                .with_context("owner", "core:death"),
            );
            return errors;
        }
        for (i, action) in self.actions.iter().enumerate() {
            match *action {
                Action::Damage { amount } => {
                    if self.phase != Phase::PreCombat {
                        errors.push(
                            BuildDiagnostic::new(
                                DiagnosticCode::BadPhase,
                                format!(
                                    "core:damage in {} requires pre_combat",
                                    Self::phase_name(self.phase)
                                ),
                            )
                            .with_rule(&self.id)
                            .with_operation("core:damage")
                            .with_field(format!("actions/{i}"))
                            .with_phase(Self::phase_name(self.phase))
                            .with_allowed_phase("pre_combat"),
                        );
                    }
                    if amount <= 0 {
                        errors.push(
                            BuildDiagnostic::new(
                                DiagnosticCode::InvalidRange,
                                format!("actions/{i}/amount {amount} must be positive"),
                            )
                            .with_rule(&self.id)
                            .with_field(format!("actions/{i}/amount"))
                            .with_expected("> 0")
                            .with_actual(amount.to_string()),
                        );
                    }
                }
                Action::RequestDeath => {
                    if self.id != "core:death" {
                        errors.push(
                            BuildDiagnostic::new(
                                DiagnosticCode::ReservedOp,
                                "core:request_death reserved for core:death",
                            )
                            .with_rule(&self.id)
                            .with_operation("core:request_death")
                            .with_field(format!("actions/{i}"))
                            .with_expected("仅 core:death 可调用 core:request_death")
                            .with_actual(self.id.clone())
                            .with_context("owner", "core:death"),
                        );
                    }
                    if self.phase != Phase::Reaction || self.trigger != Trigger::OnEnter {
                        errors.push(
                            BuildDiagnostic::new(
                                DiagnosticCode::BadPhase,
                                "core:request_death requires reaction/on_enter",
                            )
                            .with_rule(&self.id)
                            .with_operation("core:request_death")
                            .with_field(format!("actions/{i}"))
                            .with_phase(Self::phase_name(self.phase))
                            .with_allowed_phase("reaction/on_enter")
                            .with_context("trigger", format!("{:?}", self.trigger)),
                        );
                    }
                }
            }
        }
        errors
    }
}

impl Definition for Rule {
    type Fact = Attribute;
    type Stage = Phase;
    type Kernel = Kernel;

    fn name(&self) -> &str {
        &self.id
    }
    fn enabled(&self) -> bool {
        self.enabled
    }
    fn stage(&self) -> Phase {
        self.phase
    }
    fn priority(&self) -> i16 {
        self.priority
    }
    fn trigger(&self) -> Trigger {
        self.trigger
    }
    fn action_count(&self) -> usize {
        self.actions.len()
    }
    fn required(&self) -> &[Attribute] {
        Rule::required(self)
    }
    fn kernel(&self) -> Kernel {
        Kernel::for_rule(self)
    }

    fn validate_binding(&self) -> Result<(), String> {
        let errors = self.binding_diagnostics();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.to_string())
        }
    }

    fn validate_diagnostics(&self) -> Result<(), BuildErrors> {
        let errors = self.binding_diagnostics();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}
