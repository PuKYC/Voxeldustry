//! 收集本体和目录包的声明，在完整名字表上应用覆盖，最后冻结。
mod file;
mod identity;
#[cfg(test)]
mod tests;
pub use identity::{rules_checksum_v1, rules_checksum_v2, world_identity};

use crate::rules::{Action, Attribute, Program, Rule, Trigger, MAX_RULES};
use game_engine::rules::{BuildDiagnostic, BuildErrors, DiagnosticCode, DiagnosticLocation};
/// 规则模块的定义子指纹，使用调用者传入的实际调度图。
pub fn fingerprint(program: &Program, plan: &crate::rules::Plan, survival: bool) -> [u8; 32] {
    identity::fingerprint(program, plan, survival)
}

use crate::package::{LoadedPackage, PackageData, RulePackage, RulePackages};
use bevy::prelude::World;
use file::{Fields, Override, SourcedOverride};
use std::collections::{BTreeMap, BTreeSet};

const DEATH: &str = include_str!("../static_data/data/rules/death.jsonc");
const STARVATION: &str = include_str!("../static_data/data/rules/starvation.jsonc");

pub(crate) fn validate_file_detailed(owner: &str, data: &PackageData) -> Result<(), BuildErrors> {
    file::parse_document(owner, &data.path, &data.text, 0).map(drop)
}

/// 建档选择；未指定的字段保留包覆盖后的值。
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    pub survival: Option<bool>,
    pub interval_ticks: Option<u32>,
    pub damage_amount: Option<i32>,
}

impl Options {
    pub fn survival(enabled: bool) -> Self {
        Self {
            survival: Some(enabled),
            ..Self::default()
        }
    }

    /// 宿主只传递显式修改的值；范围与 JSONC 覆盖一致。
    pub fn set_integer(&mut self, key: &str, value: i64) -> Result<(), String> {
        self.set_integer_detailed(key, value)
            .map_err(|errors| errors.to_string())
    }

    /// 结构化版本：保留旧字符串入口的同时给出完整诊断。
    pub fn set_integer_detailed(&mut self, key: &str, value: i64) -> Result<(), BuildErrors> {
        let max = match key {
            "interval_ticks" => i64::from(crate::rules::MAX_TICKS),
            "damage_amount" => i64::from(i32::MAX),
            _ => {
                let diagnostic = BuildDiagnostic::new(
                    DiagnosticCode::InvalidRange,
                    format!("建档配置：不支持 core:starvation.{key}"),
                )
                .with_rule("core:starvation")
                .with_field(key)
                .with_expected("interval_ticks 或 damage_amount")
                .with_actual(format!("core:starvation.{key}"))
                .with_final_origin("建档配置")
                .with_context("source", "creation_options");
                return Err(BuildErrors::from_diagnostic(
                    diagnostic.with_location(world_location(&format!("set/{key}"))),
                ));
            }
        };
        if !(1..=max).contains(&value) {
            let diagnostic = BuildDiagnostic::new(
                DiagnosticCode::InvalidRange,
                format!("建档配置 core:starvation.{key} = {value}"),
            )
            .with_rule("core:starvation")
            .with_field(key)
            .with_expected(format!("1..={max}"))
            .with_actual(value.to_string())
            .with_final_origin("建档配置")
            .with_context("source", "creation_options")
            .with_location(world_location(&format!("set/{key}")));
            return Err(BuildErrors::from_diagnostic(diagnostic));
        }
        if key == "interval_ticks" {
            self.interval_ticks = Some(value as u32);
        } else {
            self.damage_amount = Some(value as i32);
        }
        Ok(())
    }
}

fn world_location(field: &str) -> DiagnosticLocation {
    let mut location = DiagnosticLocation::new("", "建档配置", format!("/{field}"));
    location.package_order = u32::MAX;
    location
}

pub struct PreviewField<'a> {
    pub rule: &'a str,
    pub key: &'static str,
    pub value: i64,
    pub origin: &'a str,
    pub min: i64,
    pub max: i64,
}

/// 最终值在 program 中；来源按 (规则 ID, 字段名) 索引。
#[derive(Debug)]
pub struct Resolved {
    pub program: Program,
    pub origins: BTreeMap<(String, &'static str), String>,
    rule_origins: BTreeMap<String, super::RuleOrigin>,
    rule_locations: BTreeMap<String, DiagnosticLocation>,
    field_locations: BTreeMap<(String, &'static str), DiagnosticLocation>,
}

impl Resolved {
    /// 从最终程序读取，避免预览和存档对覆盖顺序各作解释。
    pub fn fields(&self) -> impl Iterator<Item = PreviewField<'_>> {
        self.program.rules().iter().flat_map(move |rule| {
            let ticks = match rule.trigger {
                Trigger::Interval { ticks } => Some(i64::from(ticks)),
                Trigger::OnEnter => None,
            };
            let damage = match rule.actions.as_slice() {
                [Action::Damage { amount }] => Some(i64::from(*amount)),
                _ => None,
            };
            [
                ("enabled", Some(i64::from(rule.enabled)), 0, 1),
                (
                    "interval_ticks",
                    ticks,
                    1,
                    i64::from(crate::rules::MAX_TICKS),
                ),
                ("damage_amount", damage, 1, i64::from(i32::MAX)),
            ]
            .into_iter()
            .filter_map(move |(key, value, min, max)| {
                Some(PreviewField {
                    rule: &rule.id,
                    key,
                    value: value?,
                    min,
                    max,
                    origin: &self.origins[&(rule.id.clone(), key)],
                })
            })
        })
    }

    /// 检查当前规则程序在给定插件 profile 下是否有完整绑定。
    pub fn binding_diagnostics(&self, profile: &[&str]) -> BuildErrors {
        check_profile_bindings(&self.program, &self.rule_locations, profile)
    }

    pub fn into_prepared(self) -> super::PreparedRules {
        let enabled = self
            .program
            .rules()
            .iter()
            .any(|r| r.id == "core:starvation" && r.enabled);
        let mut rule_origins = self.rule_origins;
        let mut rule_locations = self.rule_locations;
        for ((rule, field), origin) in self.origins {
            let key = super::frozen::field_key(&rule, field);
            let Some(location) = self
                .field_locations
                .get(&(rule.clone(), field))
                .or_else(|| rule_locations.get(&rule))
                .cloned()
            else {
                continue;
            };
            rule_origins
                .entry(key.clone())
                .or_insert(super::RuleOrigin {
                    package: location.package.clone(),
                    file: location.file.clone(),
                    location: origin,
                });
            rule_locations.entry(key).or_insert(location);
        }
        super::PreparedRules::new_with_origins_and_locations(
            self.program,
            enabled,
            rule_origins,
            rule_locations,
        )
    }
}

pub fn builtin(survival: bool) -> Result<Program, String> {
    from_packages(&[], survival)
}

#[test]
fn preview_tracks_explicit_values_and_inherited_sources() {
    let mut options = Options::survival(false);
    for (key, value) in [
        ("interval_ticks", 0),
        ("interval_ticks", i64::MAX),
        ("damage_amount", -1),
        ("damage_amount", i64::from(i32::MAX) + 1),
        ("priority", 1),
    ] {
        let error = options.set_integer(key, value).unwrap_err();
        assert!(error.contains(key));
    }
    options.set_integer("interval_ticks", 29).unwrap();
    let preview = with_options(&[], options).unwrap();
    let rows: Vec<_> = preview
        .fields()
        .filter(|f| f.rule == "core:starvation")
        .collect();
    assert_eq!(rows.len(), 3);
    assert_eq!((rows[0].value, rows[1].value), (0, 29));
    assert_eq!(rows[1].origin, "建档配置");
    assert!(rows[2].origin.contains("starvation.jsonc"));
    let expected = super::PreparedRules::new(preview.program.clone(), false);
    assert_eq!(
        preview.into_prepared().fingerprint(),
        expected.fingerprint()
    );
}

/// 读取 Mods::apply 按拓扑顺序登记的目录包，避免重新打开源文件。
pub fn installed(world: &World, survival: bool) -> Result<Program, String> {
    installed_with_options(world, Options::survival(survival)).map(|r| r.program)
}

pub fn installed_with_options(world: &World, options: Options) -> Result<Resolved, String> {
    installed_with_options_detailed(world, options).map_err(|errors| errors.to_string())
}

pub fn installed_with_options_detailed(
    world: &World,
    options: Options,
) -> Result<Resolved, BuildErrors> {
    let packages = world
        .get_resource::<RulePackages>()
        .map_or(&[][..], |p| &p.0);
    resolve(
        &packages.iter().map(clone_rule_package).collect::<Vec<_>>(),
        options,
        None,
    )
}

/// 带 profile 的预检入口，供装配失败时报告 R005 缺失绑定。
pub(crate) fn installed_with_options_for_profile(
    world: &World,
    options: Options,
    profile: &[&str],
) -> Result<Resolved, BuildErrors> {
    let packages = world
        .get_resource::<RulePackages>()
        .map_or(&[][..], |p| &p.0);
    resolve(
        &packages.iter().map(clone_rule_package).collect::<Vec<_>>(),
        options,
        Some(profile),
    )
}

fn clone_rule_package(package: &RulePackage) -> RulePackage {
    RulePackage {
        id: package.id.clone(),
        dependencies: package.dependencies.clone(),
        files: package.files.clone(),
    }
}

pub fn from_packages(packages: &[LoadedPackage], survival: bool) -> Result<Program, String> {
    with_options(packages, Options::survival(survival)).map(|r| r.program)
}

pub fn from_packages_detailed(
    packages: &[LoadedPackage],
    survival: bool,
) -> Result<Program, BuildErrors> {
    with_options_detailed(packages, Options::survival(survival)).map(|r| r.program)
}

/// 建档预览。按与 Mod 装配相同的依赖和字典序收集；其它 Mod 冲突仍由 Mods::apply 检查。
pub fn with_options(packages: &[LoadedPackage], options: Options) -> Result<Resolved, String> {
    with_options_detailed(packages, options).map_err(|errors| errors.to_string())
}

pub fn with_options_detailed(
    packages: &[LoadedPackage],
    options: Options,
) -> Result<Resolved, BuildErrors> {
    with_options_for_profile(packages, options, None)
}

pub(crate) fn with_options_for_profile(
    packages: &[LoadedPackage],
    options: Options,
    profile: Option<&[&str]>,
) -> Result<Resolved, BuildErrors> {
    let ordered = order_packages(packages)?;
    let rule_packages: Vec<_> = ordered.into_iter().map(RulePackage::from).collect();
    resolve(&rule_packages, options, profile)
}

fn manifest_error(
    package: &str,
    pointer: &str,
    message: impl Into<String>,
    field: &str,
    actual: Option<String>,
) -> BuildDiagnostic {
    let mut diagnostic = BuildDiagnostic::new(DiagnosticCode::InvalidRange, message)
        .with_location(DiagnosticLocation::new(package, "mod.json", pointer))
        .with_field(field);
    if let Some(actual) = actual {
        diagnostic = diagnostic.with_actual(actual);
    }
    diagnostic
}

fn order_packages(packages: &[LoadedPackage]) -> Result<Vec<&LoadedPackage>, BuildErrors> {
    let mut errors = BuildErrors::new();
    let mut pending = BTreeMap::new();
    for package in packages {
        if pending.insert(package.id(), package).is_some() {
            errors.push(manifest_error(
                package.id(),
                "/id",
                format!("重复包 {}", package.id()),
                "id",
                Some(package.id().to_string()),
            ));
        }
    }
    let mut groups = BTreeMap::new();
    for (&id, package) in &pending {
        for dep in &package.manifest.load_after {
            if !pending.contains_key(dep.as_str()) {
                errors.push(manifest_error(
                    id,
                    "/load_after",
                    format!("缺少依赖 {dep}"),
                    "load_after",
                    Some(dep.clone()),
                ));
            }
        }
        for other in &package.manifest.conflicts {
            if pending.contains_key(other.as_str()) {
                errors.push(manifest_error(
                    id,
                    "/conflicts",
                    format!("与 {other} 冲突"),
                    "conflicts",
                    Some(other.clone()),
                ));
            }
        }
        for group in &package.manifest.exclusive_groups {
            if let Some(other) = groups.insert(group, id) {
                errors.push(manifest_error(
                    id,
                    "/exclusive_groups",
                    format!("与 {other} 同属互斥组 {group}"),
                    "exclusive_groups",
                    Some(group.clone()),
                ));
            }
        }
    }
    let mut ordered = Vec::with_capacity(pending.len());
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
            let remaining = pending.keys().copied().collect::<Vec<_>>().join(", ");
            let first = *pending.keys().next().unwrap();
            errors.push(manifest_error(
                first,
                "/load_after",
                format!("缺少依赖或存在循环依赖：{remaining}"),
                "load_after",
                Some(remaining),
            ));
            break;
        };
        pending.remove(id);
        done.insert(id);
        ordered.push(package);
    }
    if errors.is_empty() {
        Ok(ordered)
    } else {
        Err(errors)
    }
}

/// 将内部 JSON pointer 转成旧来源字符串使用的 `$` 路径。
fn legacy_pointer(pointer: &str) -> String {
    let mut out = String::from("$");
    for segment in pointer.split('/').skip(1) {
        let segment = segment.replace("~1", "/").replace("~0", "~");
        if let Ok(index) = segment.parse::<usize>() {
            out.push_str(&format!("[{index}]"));
        } else {
            out.push('.');
            out.push_str(&segment);
        }
    }
    out
}

fn legacy_location(location: &DiagnosticLocation) -> String {
    format!(
        "{}: {}",
        location.source(),
        legacy_pointer(&location.pointer)
    )
}

struct PendingPatch {
    owner: String,
    patch: SourcedOverride,
}

#[derive(Default)]
struct Builder {
    rules: BTreeMap<String, Rule>,
    origins: BTreeMap<(String, &'static str), String>,
    rule_origins: BTreeMap<String, super::RuleOrigin>,
    rule_locations: BTreeMap<String, DiagnosticLocation>,
    field_locations: BTreeMap<(String, &'static str), DiagnosticLocation>,
    writers: BTreeMap<(String, &'static str), String>,
    writer_locations: BTreeMap<(String, &'static str), DiagnosticLocation>,
    patches: Vec<PendingPatch>,
    errors: BuildErrors,
    definition_counts: BTreeMap<String, usize>,
    package_orders: BTreeMap<String, u32>,
    total_definitions: usize,
}

impl Builder {
    fn collect(&mut self, owner: &str, path: &str, text: &str, package_order: u32) {
        self.package_orders
            .entry(owner.to_string())
            .or_insert(package_order);
        let doc = match file::parse_document(owner, path, text, package_order) {
            Ok(doc) => doc,
            Err(errors) => {
                self.errors.append(errors);
                return;
            }
        };
        *self.definition_counts.entry(owner.to_string()).or_default() += doc.definitions.len();
        self.total_definitions += doc.definitions.len();
        for source in doc.definitions {
            let id = source.rule.id.clone();
            if self.rules.contains_key(&id) {
                self.errors.push(
                    BuildDiagnostic::new(DiagnosticCode::InvalidRange, format!("重复规则 {id}"))
                        .with_rule(&id)
                        .with_field("id")
                        .with_expected("规则 ID 唯一")
                        .with_actual(&id)
                        .with_location(source.location.clone()),
                );
                continue;
            }
            let location = legacy_location(&source.location);
            self.rule_origins.insert(
                id.clone(),
                super::RuleOrigin {
                    package: owner.into(),
                    file: path.into(),
                    location,
                },
            );
            self.rule_locations
                .insert(id.clone(), source.location.clone());
            for name in ["enabled", "interval_ticks", "damage_amount"] {
                match name {
                    "interval_ticks" if source.rule.trigger == Trigger::OnEnter => continue,
                    "damage_amount"
                        if !matches!(source.rule.actions.as_slice(), [Action::Damage { .. }]) =>
                    {
                        continue
                    }
                    _ => {}
                }
                if let Some(location) = source.field_locations.get(name) {
                    self.field_locations
                        .insert((id.clone(), name), location.clone());
                    self.origins
                        .insert((id.clone(), name), legacy_location(location));
                } else {
                    self.origins
                        .insert((id.clone(), name), legacy_location(&source.location));
                }
            }
            self.rules.insert(id, source.rule);
        }
        for patch in doc.overrides {
            self.patches.push(PendingPatch {
                owner: owner.to_string(),
                patch,
            });
        }
    }

    fn check_budget(&mut self) {
        if self.total_definitions <= MAX_RULES {
            return;
        }
        let contributor = self
            .definition_counts
            .iter()
            .max_by(|(a_pkg, a_count), (b_pkg, b_count)| {
                a_count.cmp(b_count).then_with(|| b_pkg.cmp(a_pkg))
            })
            .map(|(package, count)| (package.clone(), *count));
        let mut diagnostic = BuildDiagnostic::new(
            DiagnosticCode::Budget,
            format!("规则数量 {} 超过上限 {MAX_RULES}", self.total_definitions),
        )
        .with_field("definitions")
        .with_expected(format!("<= {MAX_RULES}"))
        .with_actual(self.total_definitions.to_string())
        .with_context("limit", MAX_RULES.to_string())
        .with_context("used", self.total_definitions.to_string());
        if let Some((package, count)) = contributor {
            let order = self.package_orders.get(&package).copied().unwrap_or(0);
            diagnostic = diagnostic
                .with_location(
                    DiagnosticLocation::new(&package, "mod.json", "/definitions")
                        .with_package_order(order),
                )
                .with_field("definitions")
                .with_packages([package.clone()])
                .with_context("contributor", package)
                .with_context("contributor_count", count.to_string());
        }
        for (package, count) in &self.definition_counts {
            diagnostic
                .context
                .insert(format!("count.{package}"), count.to_string());
        }
        self.errors.push(diagnostic);
    }

    fn write(
        &mut self,
        owner: &str,
        dependencies: Option<&[String]>,
        patch: &SourcedOverride,
        rule: &str,
        field: &'static str,
        location: Option<&DiagnosticLocation>,
    ) -> bool {
        let key = (rule.to_string(), field);
        let current = location.cloned().unwrap_or_else(|| patch.location.clone());
        if let Some(previous) = self.writers.get(&key) {
            let allowed = owner == "world"
                || previous == owner
                || dependencies.is_some_and(|deps| deps.iter().any(|d| d == previous));
            if !allowed {
                let previous_location = self
                    .writer_locations
                    .get(&key)
                    .cloned()
                    .unwrap_or_else(|| patch.location.clone());
                let mut diagnostic = BuildDiagnostic::new(
                    DiagnosticCode::OverrideConflict,
                    format!(
                        "{} 覆盖 {rule}.{field} 与 {} 冲突：两个包之间没有硬依赖",
                        owner, previous
                    ),
                )
                .with_location(current.clone())
                .with_rule(rule)
                .with_field(field)
                .with_expected("无依赖包不得覆盖同一字段；先声明 load_after 硬依赖")
                .with_actual(format!("{previous} -> {owner}"))
                .with_packages([previous.clone(), owner.to_string()])
                .with_final_origin(previous_location.display_path())
                .with_related([previous_location.clone(), current.clone()])
                .with_context("previous_package", previous.clone())
                .with_context("current_package", owner)
                .with_context("previous_source", previous_location.display_path())
                .with_context("current_source", current.display_path())
                .with_context("target_rule", rule);
                if let Some(field_location) = location {
                    diagnostic.location = Some(field_location.clone());
                }
                self.errors.push(diagnostic);
                return false;
            }
        }
        let origin = if owner == "world" {
            "建档配置".to_string()
        } else {
            legacy_location(location.unwrap_or(&patch.location))
        };
        self.writers.insert(key.clone(), owner.to_string());
        self.writer_locations.insert(key.clone(), current);
        self.origins.insert(key.clone(), origin);
        if let Some(location) = location {
            self.field_locations.insert(key, location.clone());
        }
        true
    }

    fn apply(&mut self, owner: &str, dependencies: Option<&[String]>, patch: SourcedOverride) {
        let id = patch.patch.target.clone();
        if !self.rules.contains_key(&id) {
            self.errors.push(
                BuildDiagnostic::new(DiagnosticCode::InvalidRange, format!("未知规则 {id}"))
                    .with_location(patch.target_location.clone())
                    .with_field("target")
                    .with_expected("已声明或内置的规则 ID")
                    .with_actual(&id)
                    .with_context("package", owner),
            );
            return;
        }
        let namespace = id.split_once(':').map_or("", |(namespace, _)| namespace);
        let allowed = |other: &str| {
            other == owner || dependencies.is_none_or(|deps| deps.iter().any(|d| d == other))
        };
        if namespace != "core" && !allowed(namespace) {
            self.errors.push(
                BuildDiagnostic::new(
                    DiagnosticCode::MissingBinding,
                    format!("覆盖 {id} 需要硬依赖 {namespace}"),
                )
                .with_location(patch.target_location.clone())
                .with_rule(&id)
                .with_field("target")
                .with_expected(format!("load_after 包含 {namespace}"))
                .with_actual(owner.to_string())
                .with_packages([owner.to_string(), namespace.to_string()])
                .with_context("missing_plugin", namespace)
                .with_context("declarer", owner),
            );
            return;
        }
        if let Some(enabled) = patch.patch.set.enabled {
            if id == "core:death" && !enabled {
                self.errors.push(
                    BuildDiagnostic::new(DiagnosticCode::ReservedOp, "不能禁用 core:death")
                        .with_location(
                            patch
                                .field_locations
                                .get("enabled")
                                .cloned()
                                .unwrap_or_else(|| patch.location.clone()),
                        )
                        .with_rule(&id)
                        .with_field("enabled")
                        .with_operation("core:request_death")
                        .with_expected("core:death 保持启用")
                        .with_actual("enabled=false")
                        .with_context("owner", "core:death"),
                );
            } else if self.write(
                owner,
                dependencies,
                &patch,
                &id,
                "enabled",
                patch.field_locations.get("enabled"),
            ) {
                if let Some(rule) = self.rules.get_mut(&id) {
                    rule.enabled = enabled;
                }
            }
        }
        if let Some(value) = patch.patch.set.interval_ticks {
            let supported = matches!(
                self.rules.get(&id).map(|rule| rule.trigger),
                Some(Trigger::Interval { .. })
            );
            if !supported {
                self.errors.push(
                    BuildDiagnostic::new(
                        DiagnosticCode::InvalidRange,
                        format!("{id} 不支持 interval_ticks"),
                    )
                    .with_location(
                        patch
                            .field_locations
                            .get("interval_ticks")
                            .cloned()
                            .unwrap_or_else(|| patch.location.clone()),
                    )
                    .with_rule(&id)
                    .with_field("interval_ticks")
                    .with_expected("仅 interval 触发器支持覆盖")
                    .with_actual(value.to_string()),
                );
            } else if self.write(
                owner,
                dependencies,
                &patch,
                &id,
                "interval_ticks",
                patch.field_locations.get("interval_ticks"),
            ) {
                if let Some(Trigger::Interval { ticks }) =
                    self.rules.get_mut(&id).map(|rule| &mut rule.trigger)
                {
                    *ticks = value;
                }
            }
        }
        if let Some(value) = patch.patch.set.damage_amount {
            let supported = self
                .rules
                .get(&id)
                .is_some_and(|rule| matches!(rule.actions.as_slice(), [Action::Damage { .. }]));
            if !supported {
                self.errors.push(
                    BuildDiagnostic::new(
                        DiagnosticCode::InvalidRange,
                        format!("{id} 的 damage_amount 需要唯一伤害操作"),
                    )
                    .with_location(
                        patch
                            .field_locations
                            .get("damage_amount")
                            .cloned()
                            .unwrap_or_else(|| patch.location.clone()),
                    )
                    .with_rule(&id)
                    .with_field("damage_amount")
                    .with_expected("规则包含唯一 core:damage 操作")
                    .with_actual(value.to_string()),
                );
            } else if self.write(
                owner,
                dependencies,
                &patch,
                &id,
                "damage_amount",
                patch.field_locations.get("damage_amount"),
            ) {
                if let Some(rule) = self.rules.get_mut(&id) {
                    if let [Action::Damage { amount }] = rule.actions.as_mut_slice() {
                        *amount = value;
                    }
                }
            }
        }
    }
}

fn compile_pointer(field: &str) -> Option<String> {
    match field {
        "" | "core:death" => Some(String::new()),
        "id" | "enabled" | "actions" => Some(format!("/{field}")),
        "when.attribute" => Some("/when/attribute".to_string()),
        "trigger.ticks" => Some("/trigger/ticks".to_string()),
        field if field.starts_with("actions/") => Some(format!("/{field}")),
        field if field.starts_with("when.") => Some(format!("/when/{}", &field["when.".len()..])),
        _ => None,
    }
}

fn attach_compile_locations(builder: &mut Builder, errors: BuildErrors) {
    for mut diagnostic in errors.into_vec() {
        if let Some(rule) = diagnostic.rule.clone() {
            if let Some(base) = builder.rule_locations.get(&rule).cloned() {
                if let Some(field) = diagnostic.field.as_deref() {
                    let key = match field {
                        "when.attribute" => Some("when.attribute"),
                        "trigger.ticks" => None,
                        "actions" | "actions/0" | "actions/0/amount" | "id" => None,
                        other => {
                            if other.starts_with("actions/") {
                                None
                            } else {
                                Some(other)
                            }
                        }
                    }
                    .and_then(|name| match name {
                        "enabled" => Some("enabled"),
                        "interval_ticks" => Some("interval_ticks"),
                        "damage_amount" => Some("damage_amount"),
                        _ => None,
                    });
                    if let Some(location) = key
                        .and_then(|name| builder.field_locations.get(&(rule.clone(), name)))
                        .cloned()
                    {
                        diagnostic.location = Some(location);
                    } else if let Some(suffix) = compile_pointer(field) {
                        let pointer = if suffix.is_empty() {
                            base.pointer.clone()
                        } else {
                            format!("{}{suffix}", base.pointer)
                        };
                        diagnostic.location = Some(base.with_pointer(pointer));
                    } else {
                        diagnostic.location = Some(base);
                    }
                } else {
                    diagnostic.location = Some(base);
                }
            }
        }
        builder.errors.push(diagnostic);
    }
}

/// 检查启用规则在当前 profile 下的属性、操作和处理器绑定。
///
/// 首版规则本体由 `gameplay`（阶段/输入绑定）与 `death`（伤害、死亡与规则运行时）
/// 提供；缺失时报告插件与规则声明者，位置仍是包相对路径。
pub fn check_profile_bindings(
    program: &Program,
    locations: &BTreeMap<String, DiagnosticLocation>,
    profile: &[&str],
) -> BuildErrors {
    let mut errors = BuildErrors::new();
    let has = |plugin: &str| profile.contains(&plugin);
    for rule in program.rules().iter().filter(|rule| rule.enabled) {
        let mut missing: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
        if !has("gameplay") {
            missing
                .entry("gameplay")
                .or_default()
                .push("phases/runtime".to_string());
        }
        for attribute in rule.required() {
            match attribute {
                Attribute::Health => {
                    if !has("death") {
                        missing
                            .entry("death")
                            .or_default()
                            .push("core:health".to_string());
                    }
                }
                Attribute::Hunger => {
                    if !has("gameplay") {
                        missing
                            .entry("gameplay")
                            .or_default()
                            .push("core:hunger".to_string());
                    }
                }
            }
        }
        for action in &rule.actions {
            let (plugin, item) = match action {
                Action::Damage { .. } => ("death", "core:damage"),
                Action::RequestDeath => ("death", "core:request_death"),
            };
            if !has(plugin) {
                missing.entry(plugin).or_default().push(item.to_string());
            }
        }
        let location = locations.get(&rule.id);
        let declarer = location
            .map(|location| location.package.clone())
            .filter(|package| !package.is_empty())
            .unwrap_or_else(|| {
                rule.id
                    .split_once(':')
                    .map_or("unknown", |(package, _)| package)
                    .to_string()
            });
        for (plugin, mut items) in missing {
            items.sort();
            items.dedup();
            let operation = items.iter().find(|item| item.starts_with("core:")).cloned();
            let mut diagnostic = BuildDiagnostic::new(
                DiagnosticCode::MissingBinding,
                format!(
                    "启用规则 {} 所需绑定缺少插件 {plugin}（由 {declarer} 声明）：{}",
                    rule.id,
                    items.join(", ")
                ),
            )
            .with_rule(&rule.id)
            .with_field("binding")
            .with_expected(format!("profile 包含插件 {plugin}"))
            .with_actual("profile 缺少该插件")
            .with_packages([declarer.clone()])
            .with_context("missing_plugin", plugin)
            .with_context("declarer", declarer.clone())
            .with_context("missing_bindings", items.join(", "))
            .with_context("rule", rule.id.clone());
            if let Some(operation) = operation {
                diagnostic = diagnostic.with_operation(operation);
            }
            if let Some(location) = location {
                diagnostic = diagnostic
                    .with_location(location.clone())
                    .with_context("source", location.display_path());
            }
            errors.push(diagnostic);
        }
    }
    errors
}

fn resolve(
    packages: &[RulePackage],
    options: Options,
    profile: Option<&[&str]>,
) -> Result<Resolved, BuildErrors> {
    let mut builder = Builder::default();
    builder.collect("core", "rules/death.jsonc", DEATH, 0);
    builder.collect("core", "rules/starvation.jsonc", STARVATION, 0);
    let mut dependencies = BTreeMap::new();
    for (package_order, package) in (1u32..).zip(packages) {
        if package.id == "core" && !package.files.is_empty() {
            builder.errors.push(
                BuildDiagnostic::new(DiagnosticCode::ReservedOp, "core 为保留命名空间")
                    .with_location(DiagnosticLocation::new(&package.id, "mod.json", "/id"))
                    .with_packages([package.id.clone()])
                    .with_context("owner", "core"),
            );
        }
        builder
            .package_orders
            .insert(package.id.clone(), package_order);
        dependencies.insert(package.id.clone(), package.dependencies.clone());
        for file in &*package.files {
            builder.collect(&package.id, &file.path, &file.text, package_order);
        }
    }
    builder.check_budget();
    let patches = std::mem::take(&mut builder.patches);
    for pending in patches {
        let deps = dependencies
            .get(&pending.owner)
            .cloned()
            .unwrap_or_default();
        builder.apply(&pending.owner, Some(&deps), pending.patch);
    }
    let set = Fields {
        enabled: options.survival,
        interval_ticks: options.interval_ticks,
        damage_amount: options.damage_amount,
    };
    if set != Fields::default() {
        let validation = set.diagnostics();
        if !validation.is_empty() {
            for mut diagnostic in validation.into_vec() {
                let field = diagnostic.field.clone().unwrap_or_else(|| "set".into());
                diagnostic.location = Some(world_location(&field));
                diagnostic.rule = Some("core:starvation".into());
                diagnostic.final_origin = Some("建档配置".into());
                diagnostic
                    .context
                    .insert("target".into(), "core:starvation".into());
                builder.errors.push(diagnostic);
            }
        } else {
            let mut field_locations = BTreeMap::new();
            let location = world_location("");
            for name in ["enabled", "interval_ticks", "damage_amount"] {
                field_locations.insert(name, world_location(&format!("set/{name}")));
            }
            builder.apply(
                "world",
                None,
                SourcedOverride {
                    patch: Override {
                        target: "core:starvation".into(),
                        set,
                    },
                    location: location.clone(),
                    target_location: world_location("set"),
                    field_locations,
                },
            );
        }
    }
    let compiled = Program::compile_with_locations(
        builder.rules.values().cloned().collect(),
        &builder.rule_locations,
    );
    let program = match compiled {
        Ok(program) => Some(program),
        Err(error) => {
            attach_compile_locations(&mut builder, error.into_errors());
            None
        }
    };
    if let (Some(program), Some(profile)) = (&program, profile) {
        builder.errors.append(check_profile_bindings(
            program,
            &builder.rule_locations,
            profile,
        ));
    }
    if !builder.errors.is_empty() {
        return Err(builder.errors);
    }
    let Some(program) = program else {
        return Err(BuildErrors::from_diagnostic(BuildDiagnostic::new(
            DiagnosticCode::PlanInvalid,
            "规则编译未产生程序",
        )));
    };
    Ok(Resolved {
        program,
        origins: builder.origins,
        rule_origins: builder.rule_origins,
        rule_locations: builder.rule_locations,
        field_locations: builder.field_locations,
    })
}
