use game_engine::rules::{Program, Rule, MAX_TICKS};
use serde::de::{value::MapAccessDeserializer, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};

// serde 的普通结构体同时接受数组；通过 map 转发保留重复键和行列诊断。
macro_rules! object {
    ($name:ident) => {
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                struct Object;
                impl<'de> Visitor<'de> for Object {
                    type Value = $name;
                    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        f.write_str("object")
                    }
                    fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<$name, M::Error> {
                        $name::deserialize(MapAccessDeserializer::new(map))
                    }
                }
                d.deserialize_map(Object)
            }
        }
    };
}

#[derive(Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
pub(super) struct Document {
    schema: u32,
    pub definitions: Vec<Rule>,
    pub overrides: Vec<Override>,
}
object!(Document);

#[derive(Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
pub(super) struct Override {
    pub target: String,
    pub set: Fields,
}
object!(Override);

#[derive(Deserialize, Default, PartialEq)]
#[serde(remote = "Self", deny_unknown_fields)]
pub(super) struct Fields {
    #[serde(default, deserialize_with = "present")]
    pub enabled: Option<bool>,
    #[serde(default, deserialize_with = "present")]
    pub interval_ticks: Option<u32>,
    #[serde(default, deserialize_with = "present")]
    pub damage_amount: Option<i32>,
}
object!(Fields);

fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

impl Fields {
    pub fn validate(&self) -> Result<(), String> {
        if *self == Self::default() {
            return Err("set 不能为空".into());
        }
        if self
            .interval_ticks
            .is_some_and(|n| !(1..=MAX_TICKS).contains(&n))
        {
            return Err(format!("interval_ticks 必须在 1..={MAX_TICKS}"));
        }
        if self.damage_amount.is_some_and(|n| n <= 0) {
            return Err("damage_amount 必须为正".into());
        }
        Ok(())
    }
}

pub(super) fn parse(owner: &str, path: &str, text: &str) -> Result<Document, String> {
    let clean;
    let json = if path.ends_with(".jsonc") {
        clean = crate::static_data::strip_jsonc(text);
        &clean
    } else {
        text
    };
    let mut de = serde_json::Deserializer::from_str(json);
    let doc: Document =
        serde_path_to_error::deserialize(&mut de).map_err(|e| format!("{owner}/{path}: $: {e}"))?;
    de.end().map_err(|e| format!("{owner}/{path}: $: {e}"))?;
    if doc.schema != 1 {
        return Err(format!("{owner}/{path}: $.schema 不支持 {}", doc.schema));
    }
    for (i, rule) in doc.definitions.iter().enumerate() {
        let location = format!("{owner}/{path}: $.definitions[{i}]");
        if !rule
            .id
            .split_once(':')
            .is_some_and(|(prefix, _)| prefix == owner)
        {
            return Err(format!("{location}.id 命名空间越权：{}", rule.id));
        }
        // 覆盖不能掩盖无效声明；监视器总预算则只对最终程序检查。
        Program::compile(vec![rule.clone()]).map_err(|e| format!("{location}: {e}"))?;
    }
    for (i, patch) in doc.overrides.iter().enumerate() {
        patch
            .set
            .validate()
            .map_err(|e| format!("{owner}/{path}: $.overrides[{i}].set: {e}"))?;
    }
    Ok(doc)
}
