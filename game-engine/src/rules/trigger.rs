use super::MAX_TICKS;
use serde::de::{value::MapAccessDeserializer, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Trigger {
    OnEnter,
    Interval { ticks: u32 },
}

// 缺省允许，显式 null 拒绝。type 必须是字符串，禁止按枚举下标解码。
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

impl<'de> Deserialize<'de> for Trigger {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            r#type: String,
            #[serde(default, deserialize_with = "present")]
            ticks: Option<u32>,
        }
        struct Object;
        impl<'de> Visitor<'de> for Object {
            type Value = Raw;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("Trigger object")
            }
            fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                Raw::deserialize(MapAccessDeserializer::new(map))
            }
        }
        let raw = d.deserialize_map(Object)?;
        match (raw.r#type.as_str(), raw.ticks) {
            ("on_enter", None) => Ok(Trigger::OnEnter),
            ("interval", Some(ticks)) => Ok(Trigger::Interval { ticks }),
            _ => Err(serde::de::Error::custom(format!(
                "R002_INVALID_RANGE invalid trigger {}: expected on_enter without ticks or interval with ticks",
                raw.r#type
            ))),
        }
    }
}

/// 对可缺失的整数快照做比较。阈值无需取负或加减一。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Comparison {
    Lte(i32),
    Gte(i32),
}

impl Comparison {
    pub fn matches(self, value: Option<i32>) -> bool {
        value.is_some_and(|v| match self {
            Self::Lte(limit) => v <= limit,
            Self::Gte(limit) => v >= limit,
        })
    }
}

/// 每个主体、每条规则独立保存；缺项表示尚未进入。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Active {
    Entered,
    Due(u64),
}

/// 只计算下一状态和本次是否触发。由宿主在阶段提交时统一应用。
pub fn advance(
    old: Option<Active>,
    matches: bool,
    trigger: Trigger,
    now: u64,
) -> Result<(Option<Active>, bool), String> {
    use Active::*;
    if !matches {
        return Ok((None, false));
    }
    match (trigger, old) {
        (Trigger::OnEnter, None | Some(Entered)) => Ok((Some(Entered), old.is_none())),
        (Trigger::Interval { ticks }, _) if !(1..=MAX_TICKS).contains(&ticks) => {
            Err(format!("invalid trigger interval {ticks}"))
        }
        (Trigger::Interval { .. }, Some(Due(d))) if d > now => Ok((old, false)),
        (Trigger::Interval { ticks }, None | Some(Due(_)))
            if old.is_none() || old == Some(Due(now)) =>
        {
            let due = now
                .checked_add(u64::from(ticks))
                .ok_or("rule timer overflow")?;
            Ok((Some(Due(due)), old.is_some()))
        }
        _ => Err(format!("invalid trigger state {old:?} at {now}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inclusive_integer_boundaries_and_missing_values() {
        for limit in [i32::MIN, 0, i32::MAX] {
            for value in [i32::MIN, -1, 0, 1, i32::MAX] {
                assert_eq!(Comparison::Gte(limit).matches(Some(value)), value >= limit);
                assert_eq!(Comparison::Lte(limit).matches(Some(value)), value <= limit);
            }
            assert!(!Comparison::Gte(limit).matches(None));
            assert!(!Comparison::Lte(limit).matches(None));
        }
    }

    #[test]
    fn interval_resumes_without_reset_and_cancels_on_due_tick() {
        let trigger = Trigger::Interval { ticks: 2 };
        let due = Some(Active::Due(12));
        assert_eq!(advance(None, true, trigger, 10).unwrap(), (due, false));
        assert_eq!(advance(due, true, trigger, 11).unwrap(), (due, false));
        assert_eq!(advance(due, false, trigger, 12).unwrap(), (None, false));
        assert_eq!(
            advance(due, true, trigger, 12).unwrap(),
            (Some(Active::Due(14)), true)
        );
        assert!(advance(due, true, trigger, 13).is_err());
        assert!(advance(None, true, trigger, u64::MAX).is_err());
    }

    #[test]
    fn trigger_decodes_only_strict_objects() {
        let interval: Trigger = serde_json::from_str(r#"{"type":"interval","ticks":60}"#).unwrap();
        assert_eq!(interval, Trigger::Interval { ticks: 60 });
        let enter: Trigger = serde_json::from_str(r#"{"type":"on_enter"}"#).unwrap();
        assert_eq!(enter, Trigger::OnEnter);
        for bad in [
            r#"{"type":"interval","ticks":60,"type":"interval"}"#,
            r#"{"type":"interval","ticks":60.0}"#,
            r#"{"type":"interval","ticks":null}"#,
            r#"{"type":"on_enter","ticks":1}"#,
            r#"1"#,
        ] {
            assert!(serde_json::from_str::<Trigger>(bad).is_err(), "{bad}");
        }
    }
}
