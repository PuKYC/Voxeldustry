use serde::de::{value::MapAccessDeserializer, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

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
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Trigger {
    OnEnter,
    Interval { ticks: u32 },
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

object!(Trigger, |d| {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Raw {
        r#type: String,
        #[serde(default, deserialize_with = "present")]
        ticks: Option<u32>,
    }
    let raw = Raw::deserialize(d)?;
    match (raw.r#type.as_str(), raw.ticks) {
        ("on_enter", None) => Ok(Trigger::OnEnter),
        ("interval", Some(ticks)) => Ok(Trigger::Interval { ticks }),
        _ => Err(serde::de::Error::custom(format!(
            "R002_INVALID_RANGE invalid trigger {}: expected on_enter without ticks or interval with ticks",
            raw.r#type
        ))),
    }
});

object!(Action, |d| {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Raw {
        r#type: String,
        #[serde(default, deserialize_with = "present")]
        amount: Option<i32>,
    }
    let raw = Raw::deserialize(d)?;
    match (raw.r#type.as_str(),raw.amount) {
        ("core:damage",Some(amount)) => Ok(Action::Damage { amount }),
        ("core:request_death",None) => Ok(Action::RequestDeath),
        _ => Err(serde::de::Error::custom(format!("R005_MISSING_BINDING unknown action {}: expected core:damage with amount or core:request_death without amount", raw.r#type))),
    }
});
