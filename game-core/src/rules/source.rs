//! 收集本体和目录包的声明，在完整名字表上应用覆盖，最后冻结。
mod file;
mod identity;
#[cfg(test)]
mod tests;
pub use identity::{rules_checksum_v1, world_identity};

/// 规则模块的定义子指纹，使用调用者传入的实际调度图。
pub fn fingerprint(program: &Program, plan: &game_engine::rules::Plan, survival: bool) -> [u8; 32] {
    identity::fingerprint(program, plan, survival)
}

use crate::package::{LoadedPackage, PackageData, RulePackage, RulePackages};
use bevy::prelude::World;
use file::{Fields, Override};
use game_engine::rules::{Action, Program, Rule, Trigger, MAX_RULES};
use std::collections::{BTreeMap, BTreeSet};

const DEATH: &str = include_str!("../static_data/data/rules/death.jsonc");
const STARVATION: &str = include_str!("../static_data/data/rules/starvation.jsonc");

pub(crate) fn validate_file(owner: &str, data: &PackageData) -> Result<(), String> {
    file::parse(owner, &data.path, &data.text).map(drop)
}

/// 建档选择；未指定的字段保留包覆盖后的值。
#[derive(Default, Clone, Copy)]
pub struct Options {
    pub survival: Option<bool>,
    pub interval_ticks: Option<u32>,
    pub damage_amount: Option<i32>,
}

/// 最终值在 program 中；来源按 (规则 ID, 字段名) 索引。
pub struct Resolved {
    pub program: Program,
    pub origins: BTreeMap<(String, &'static str), String>,
}

pub fn builtin(survival: bool) -> Result<Program, String> {
    from_packages(&[], survival)
}

/// 读取 Mods::apply 按拓扑顺序登记的目录包，避免重新打开源文件。
pub fn installed(world: &World, survival: bool) -> Result<Program, String> {
    let packages = world
        .get_resource::<RulePackages>()
        .map_or(&[][..], |p| &p.0);
    resolve(
        packages,
        Options {
            survival: Some(survival),
            ..Default::default()
        },
    )
    .map(|r| r.program)
}

pub fn from_packages(packages: &[LoadedPackage], survival: bool) -> Result<Program, String> {
    with_options(
        packages,
        Options {
            survival: Some(survival),
            ..Default::default()
        },
    )
    .map(|r| r.program)
}

/// 建档预览。按与 Mod 装配相同的依赖和字典序收集；其它 Mod 冲突仍由 Mods::apply 检查。
pub fn with_options(packages: &[LoadedPackage], options: Options) -> Result<Resolved, String> {
    let mut pending = BTreeMap::new();
    for package in packages {
        if pending.insert(package.id(), package).is_some() {
            return Err(format!("重复包 {}", package.id()));
        }
    }
    let mut ordered = Vec::new();
    let mut done = BTreeSet::new();
    while !pending.is_empty() {
        let Some((&id, &package)) = pending.iter().find(|(_, p)| {
            p.manifest
                .load_after
                .iter()
                .all(|d| done.contains(d.as_str()))
                && p.manifest
                    .load_after_optional
                    .iter()
                    .all(|d| !pending.contains_key(d.as_str()))
        }) else {
            return Err(format!(
                "缺少依赖或存在循环依赖：{}",
                pending.keys().copied().collect::<Vec<_>>().join(", ")
            ));
        };
        pending.remove(id);
        done.insert(id);
        ordered.push(package.into());
    }
    resolve(&ordered, options)
}

#[derive(Default)]
struct Builder {
    rules: BTreeMap<String, Rule>,
    origins: BTreeMap<(String, &'static str), String>,
    writers: BTreeMap<(String, &'static str), String>,
    patches: Vec<(String, String, Override)>,
}

impl Builder {
    fn collect(&mut self, owner: &str, path: &str, text: &str) -> Result<(), String> {
        let doc = file::parse(owner, path, text)?;
        if self.rules.len() + doc.definitions.len() > MAX_RULES {
            return Err(format!(
                "{owner}/{path}: R007_BUDGET 规则数量超过 {MAX_RULES}"
            ));
        }
        for (i, rule) in doc.definitions.into_iter().enumerate() {
            let location = format!("{owner}/{path}: $.definitions[{i}]");
            let id = rule.id.clone();
            if self.rules.contains_key(&id) {
                return Err(format!("{location}: 重复规则 {id}"));
            }
            for name in ["enabled", "interval_ticks", "damage_amount"] {
                match name {
                    "interval_ticks" if rule.trigger == Trigger::OnEnter => continue,
                    "damage_amount"
                        if !matches!(rule.actions.as_slice(), [Action::Damage { .. }]) =>
                    {
                        continue
                    }
                    _ => {}
                }
                self.origins.insert((id.clone(), name), location.clone());
            }
            self.rules.insert(id, rule);
        }
        for (i, patch) in doc.overrides.into_iter().enumerate() {
            self.patches.push((
                owner.into(),
                format!("{owner}/{path}: $.overrides[{i}]"),
                patch,
            ));
        }
        Ok(())
    }

    fn apply(
        &mut self,
        owner: &str,
        location: &str,
        patch: Override,
        dependencies: Option<&[String]>,
    ) -> Result<(), String> {
        let id = patch.target;
        let rule = self
            .rules
            .get_mut(&id)
            .ok_or_else(|| format!("{location}: 未知规则 {id}"))?;
        let namespace = id.split_once(':').unwrap().0;
        let allowed = |other: &str| {
            other == owner || dependencies.is_none_or(|deps| deps.iter().any(|d| d == other))
        };
        if namespace != "core" && !allowed(namespace) {
            return Err(format!("{location}: 覆盖 {id} 需要硬依赖 {namespace}"));
        }
        let mut write = |name| {
            let key = (id.clone(), name);
            if let Some(previous) = self.writers.get(&key) {
                if !allowed(previous) {
                    return Err(format!(
                        "{location}: {id}.{name} 与 {} 冲突",
                        self.origins[&key]
                    ));
                }
            }
            self.origins.insert(key.clone(), location.into());
            self.writers.insert(key, owner.into());
            Ok(())
        };
        if let Some(enabled) = patch.set.enabled {
            if id == "core:death" && !enabled {
                return Err(format!("{location}: 不能禁用 {id}"));
            }
            write("enabled")?;
            rule.enabled = enabled;
        }
        if let Some(value) = patch.set.interval_ticks {
            let Trigger::Interval { ticks } = &mut rule.trigger else {
                return Err(format!("{location}: {id} 不支持 interval_ticks"));
            };
            write("interval_ticks")?;
            *ticks = value;
        }
        if let Some(value) = patch.set.damage_amount {
            let [Action::Damage { amount }] = rule.actions.as_mut_slice() else {
                return Err(format!(
                    "{location}: {id} 的 damage_amount 需要唯一伤害操作"
                ));
            };
            write("damage_amount")?;
            *amount = value;
        }
        Ok(())
    }
}

fn resolve(packages: &[RulePackage], options: Options) -> Result<Resolved, String> {
    let mut builder = Builder::default();
    builder.collect("core", "rules/death.jsonc", DEATH)?;
    builder.collect("core", "rules/starvation.jsonc", STARVATION)?;
    let mut dependencies = BTreeMap::new();
    for package in packages {
        if package.id == "core" && !package.files.is_empty() {
            return Err("core 为保留命名空间".into());
        }
        dependencies.insert(&package.id, package.dependencies.as_slice());
        for file in &*package.files {
            builder.collect(&package.id, &file.path, &file.text)?;
        }
    }
    for (owner, location, patch) in std::mem::take(&mut builder.patches) {
        builder.apply(&owner, &location, patch, Some(dependencies[&owner]))?;
    }
    let set = Fields {
        enabled: options.survival,
        interval_ticks: options.interval_ticks,
        damage_amount: options.damage_amount,
    };
    if set != Fields::default() {
        set.validate()?;
        builder.apply(
            "world",
            "建档配置",
            Override {
                target: "core:starvation".into(),
                set,
            },
            None,
        )?;
    }
    Ok(Resolved {
        program: Program::compile(builder.rules.into_values().collect())
            .map_err(|e| e.to_string())?,
        origins: builder.origins,
    })
}
