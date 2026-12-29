//! API4 严格 JSON 清单预检（RFC §4、§5.1、§13 / M1）。
//!
//! 本模块只做**内存输入**的清单层预检：不读磁盘、不安装系统、不写档。
//! 清单沿用现有 `mod.json` 的严格 JSON 语义（未知字段拒绝），并增加
//! `declarations` / `views` 文件入口，以及硬依赖闭包与声明引用权限查询。
//! 文件内容由后续声明编译器按包根目录读取，路径本身在这里完成跨平台安全检查。

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;

use super::{AppliedModSet, ModRef};
use crate::ids::fnv1a32;

/// API4 清单版本号。
pub const API4_ENGINE_API: u32 = 4;
/// 当前 API4 预检接受的最低引擎 API 版本。
pub const MIN_SUPPORTED_ENGINE_API: u32 = API4_ENGINE_API;
/// 当前 API4 预检接受的最高引擎 API 版本。
pub const CURRENT_ENGINE_API: u32 = API4_ENGINE_API;
/// 宿主可信名称空间；只能由宿主可信清单声明，数据包不能伪造。
pub const ENGINE_NAMESPACE: &str = "engine";
/// 宿主可信核心组件名称空间；普通数据包不得伪造，宿主通过可信来源提供声明。
pub const CORE_NAMESPACE: &str = "core";
/// 单次预检的包数量上限。
pub const MAX_API4_PACKAGES: usize = 64;
/// `declarations` / `rules` / `views` 各自的文件数量上限。
pub const MAX_API4_FILES: usize = 64;
/// 单个清单文本大小上限（字节）。
pub const MAX_MANIFEST_BYTES: usize = 256 * 1024;
/// 包名 / 依赖名 / 组名的长度上限（字节）。
pub const MAX_PACKAGE_NAME_BYTES: usize = 64;
/// 包内相对路径的长度上限（字节）。
pub const MAX_PATH_BYTES: usize = 512;

/// 一条内存清单输入。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestInput {
    /// 诊断用的来源标签（例如 `mods/lab/mod.json` 或 `manifest[0]`）。
    pub source: String,
    /// 严格 JSON 原文。
    pub text: String,
    /// 是否为宿主提供的可信 engine 清单；只有它为 true 时才允许 `engine` 命名空间。
    pub trusted_engine: bool,
    /// 是否为宿主提供的可信 core 清单；普通 `ManifestInput::new` 不能占用 `core`。
    pub trusted_core: bool,
}

impl ManifestInput {
    /// 普通数据包清单（不得占用 `engine` / `core` 名称空间）。
    pub fn new(source: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            text: text.into(),
            trusted_engine: false,
            trusted_core: false,
        }
    }

    /// 宿主可信 engine 清单（只允许使用 `engine` 名称空间）。
    pub fn trusted_engine(source: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            text: text.into(),
            trusted_engine: true,
            trusted_core: false,
        }
    }

    /// 宿主可信 core 清单（只允许使用 `core` 名称空间）。
    pub fn trusted_core(source: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            text: text.into(),
            trusted_engine: false,
            trusted_core: true,
        }
    }
}

/// 带包与字段定位的 API4 预检错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Api4Error {
    /// 已解析出的包 id；JSON 解析失败时为空串。
    pub package: String,
    /// 输入来源标签。
    pub source: String,
    /// 清单内字段路径，例如 `declarations[0]` 或 `load_after[1]`。
    pub field: String,
    /// 人类可读说明。
    pub message: String,
}

impl Api4Error {
    fn at(
        source: &str,
        package: &str,
        field: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            package: package.to_string(),
            source: source.to_string(),
            field: field.into(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for Api4Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}: {}", self.source, self.field, self.message)
    }
}

impl std::error::Error for Api4Error {}

/// 解析并校验后的 API4 清单。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Api4Manifest {
    pub id: String,
    pub version: u32,
    pub engine_api: u32,
    pub load_after: Vec<String>,
    pub load_after_optional: Vec<String>,
    pub conflicts: Vec<String>,
    pub exclusive_groups: Vec<String>,
    pub declarations: Vec<String>,
    pub rules: Vec<String>,
    pub views: Vec<String>,
    /// 是否来自宿主可信 engine 输入。
    pub trusted_engine: bool,
    /// 是否来自宿主可信 core 输入。
    pub trusted_core: bool,
}

/// 预检完成后的稳定装配计划。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Api4Preflight {
    manifests: BTreeMap<String, Api4Manifest>,
    sources: BTreeMap<String, String>,
    order: Vec<String>,
    hard_closures: BTreeMap<String, BTreeSet<String>>,
    applied: AppliedModSet,
    trusted_engine_present: bool,
    trusted_core_present: bool,
}

impl Api4Preflight {
    /// 按 id 取清单。
    pub fn manifest(&self, id: &str) -> Option<&Api4Manifest> {
        self.manifests.get(id)
    }

    /// 按 id 升序遍历清单。
    pub fn manifests(&self) -> impl Iterator<Item = &Api4Manifest> {
        self.manifests.values()
    }

    /// 稳定拓扑装配顺序（同层按 id 字典序；新就绪节点可抢占较大 id）。
    pub fn order(&self) -> &[String] {
        &self.order
    }

    /// 按稳定装配顺序遍历清单。
    pub fn ordered(&self) -> impl Iterator<Item = &Api4Manifest> {
        self.order.iter().filter_map(|id| self.manifests.get(id))
    }

    /// 某包的硬依赖传递闭包（不包含包自身）。
    pub fn hard_closure(&self, id: &str) -> Option<&BTreeSet<String>> {
        self.hard_closures.get(id)
    }

    /// 与现有 `Mods::prepare` 同算法的清单集合与哈希。
    pub fn applied(&self) -> &AppliedModSet {
        &self.applied
    }

    /// 本次清单集合是否包含宿主可信 `engine` 清单。
    pub fn trusted_engine_present(&self) -> bool {
        self.trusted_engine_present
    }

    /// 本次清单集合是否包含宿主可信 `core` 清单。
    pub fn trusted_core_present(&self) -> bool {
        self.trusted_core_present
    }

    /// 判断 `from_package` 是否有权引用命名空间 ID `reference`（`包名:名字`）。
    ///
    /// - 本包声明总是允许；
    /// - 仅在本次预检包含宿主可信 `engine` 清单时，允许只读引用 `engine` 名称空间；
    /// - 其他包必须位于 `from_package` 的硬依赖传递闭包中；
    ///   可选依赖不授予声明引用权限。
    pub fn check_declaration_reference(
        &self,
        from_package: &str,
        reference: &str,
    ) -> Result<(), Api4Error> {
        let source = self
            .sources
            .get(from_package)
            .map(String::as_str)
            .unwrap_or("");
        if !self.manifests.contains_key(from_package) {
            return Err(Api4Error::at(
                source,
                from_package,
                "package",
                format!("包 {from_package} 不在本次预检集合中"),
            ));
        }
        let Some((target, name)) = reference.split_once(':') else {
            return Err(Api4Error::at(
                source,
                from_package,
                "reference",
                format!("声明引用 {reference} 必须为 包名:名字"),
            ));
        };
        validate_package_name(target).map_err(|what| {
            Api4Error::at(
                source,
                from_package,
                "reference",
                format!("引用包名 {what}"),
            )
        })?;
        validate_declaration_name(name).map_err(|what| {
            Api4Error::at(source, from_package, "reference", format!("引用名 {what}"))
        })?;
        if target == from_package {
            return Ok(());
        }
        if target == ENGINE_NAMESPACE {
            if self.trusted_engine_present {
                return Ok(());
            }
            return Err(Api4Error::at(
                source,
                from_package,
                "reference",
                format!("宿主可信 {ENGINE_NAMESPACE} 清单不存在，不能引用 {reference}"),
            ));
        }
        if target == CORE_NAMESPACE && !self.trusted_core_present {
            return Err(Api4Error::at(
                source,
                from_package,
                "reference",
                format!("宿主可信 {CORE_NAMESPACE} 清单不存在，不能引用 {reference}"),
            ));
        }
        if self
            .hard_closures
            .get(from_package)
            .is_some_and(|closure| closure.contains(target))
        {
            return Ok(());
        }
        Err(Api4Error::at(
            source,
            from_package,
            "reference",
            format!("包 {from_package} 不能在未声明硬依赖的情况下引用 {target} 的声明 {reference}"),
        ))
    }
}

/// 严格 JSON 清单预检入口。
pub fn preflight(manifests: &[ManifestInput]) -> Result<Api4Preflight, Api4Error> {
    if manifests.len() > MAX_API4_PACKAGES {
        return Err(Api4Error::at(
            "manifests",
            "",
            "manifests",
            format!("包数量 {} 超过上限 {MAX_API4_PACKAGES}", manifests.len()),
        ));
    }

    let mut entries = Vec::with_capacity(manifests.len());
    let mut seen_ids = BTreeMap::new();
    for (index, input) in manifests.iter().enumerate() {
        let (manifest, source) = parse_manifest(input, index)?;
        if seen_ids.insert(manifest.id.clone(), index).is_some() {
            return Err(Api4Error::at(
                &source,
                &manifest.id,
                "id",
                format!("mod id 重复：{}", manifest.id),
            ));
        }
        entries.push((manifest, source));
    }
    entries.sort_by(|a, b| a.0.id.cmp(&b.0.id));

    let sources: BTreeMap<String, String> = entries
        .iter()
        .map(|(manifest, source)| (manifest.id.clone(), source.clone()))
        .collect();
    let by_id: BTreeMap<String, Api4Manifest> = entries
        .iter()
        .map(|(manifest, _)| (manifest.id.clone(), manifest.clone()))
        .collect();

    // 冲突双方都必须存在；错误配对按 id 排序，保证与输入顺序无关。
    for (manifest, _) in &entries {
        for other in &manifest.conflicts {
            if by_id.contains_key(other) {
                let (a, b) = if manifest.id <= *other {
                    (manifest.id.as_str(), other.as_str())
                } else {
                    (other.as_str(), manifest.id.as_str())
                };
                return Err(Api4Error::at(
                    &sources[&manifest.id],
                    &manifest.id,
                    "conflicts",
                    format!("mod {a} 与 {b} 冲突"),
                ));
            }
        }
    }

    // 互斥组：同一组最多一个成员。
    let mut groups: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (manifest, _) in &entries {
        for group in &manifest.exclusive_groups {
            groups
                .entry(group.as_str())
                .or_default()
                .push(manifest.id.as_str());
        }
    }
    for (group, members) in groups {
        if members.len() > 1 {
            let a = members[0];
            let b = members[1];
            return Err(Api4Error::at(
                &sources[b],
                b,
                "exclusive_groups",
                format!("mod {a} 与 {b} 同属互斥组 {group}"),
            ));
        }
    }

    // 硬依赖必须全部存在；可选依赖缺失允许。
    for (manifest, source) in &entries {
        for (index, dependency) in manifest.load_after.iter().enumerate() {
            if !by_id.contains_key(dependency) {
                return Err(Api4Error::at(
                    source,
                    &manifest.id,
                    format!("load_after[{index}]"),
                    format!(
                        "mod {} 硬依赖 {dependency}，但它不在清单集合里",
                        manifest.id
                    ),
                ));
            }
        }
    }

    // 依赖边：硬依赖 + 存在的可选依赖；同层按 id 字典序选择。
    let mut dependencies: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut dependents: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (manifest, _) in &entries {
        let mut deps = BTreeSet::new();
        for dependency in &manifest.load_after {
            deps.insert(dependency.as_str());
        }
        for dependency in &manifest.load_after_optional {
            if by_id.contains_key(dependency) {
                deps.insert(dependency.as_str());
            }
        }
        for &dependency in &deps {
            dependents
                .entry(dependency)
                .or_default()
                .insert(manifest.id.as_str());
        }
        dependencies.insert(manifest.id.as_str(), deps);
    }

    let mut indegree: BTreeMap<&str, usize> = dependencies
        .iter()
        .map(|(&id, deps)| (id, deps.len()))
        .collect();
    let mut ready: BTreeSet<&str> = indegree
        .iter()
        .filter_map(|(&id, &count)| (count == 0).then_some(id))
        .collect();
    let mut order = Vec::with_capacity(entries.len());
    while let Some(id) = ready.pop_first() {
        order.push(id.to_string());
        if let Some(children) = dependents.get(id) {
            for &child in children {
                let count = indegree.get_mut(child).expect("known dependent");
                *count -= 1;
                if *count == 0 {
                    ready.insert(child);
                }
            }
        }
    }
    if order.len() != entries.len() {
        let cycle = find_cycle(&entries, &by_id).unwrap_or_else(|| vec![entries[0].0.id.clone()]);
        let module = cycle.first().cloned().unwrap_or_default();
        let source = sources.get(&module).map(String::as_str).unwrap_or("");
        return Err(Api4Error::at(
            source,
            &module,
            "load_after",
            format!("mod 加载顺序存在环：{}", cycle.join(" -> ")),
        ));
    }

    // 硬依赖闭包：只沿 load_after 传递，不包含可选依赖。
    let mut hard_closures = BTreeMap::new();
    for (manifest, _) in &entries {
        let mut closure = BTreeSet::new();
        let mut stack: Vec<&str> = manifest.load_after.iter().map(String::as_str).collect();
        while let Some(dependency) = stack.pop() {
            if closure.insert(dependency.to_string()) {
                if let Some(target) = by_id.get(dependency) {
                    stack.extend(target.load_after.iter().map(String::as_str));
                }
            }
        }
        hard_closures.insert(manifest.id.clone(), closure);
    }

    // 与 Mods::prepare 保持同一 mod_set_hash 算法与排序语义。
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for id in &order {
        let manifest = &by_id[id];
        let token = format!("{}:{}", manifest.id, manifest.version);
        hash ^= u64::from(fnv1a32(token.as_bytes()));
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let mods = by_id
        .values()
        .map(|manifest| ModRef {
            id: manifest.id.clone(),
            version: manifest.version,
        })
        .collect();
    let applied = AppliedModSet {
        mod_set_hash: hash,
        mods,
    };
    let trusted_engine_present = by_id
        .get(ENGINE_NAMESPACE)
        .is_some_and(|manifest| manifest.trusted_engine);
    let trusted_core_present = by_id
        .get(CORE_NAMESPACE)
        .is_some_and(|manifest| manifest.trusted_core);

    Ok(Api4Preflight {
        manifests: by_id,
        sources,
        order,
        hard_closures,
        applied,
        trusted_engine_present,
        trusted_core_present,
    })
}

/// 便捷入口：按 `manifest[0]`、`manifest[1]`… 作为来源标签预检原始 JSON 文本。
pub fn preflight_json(manifests: &[&str]) -> Result<Api4Preflight, Api4Error> {
    let inputs: Vec<ManifestInput> = manifests
        .iter()
        .enumerate()
        .map(|(index, text)| ManifestInput::new(format!("manifest[{index}]"), *text))
        .collect();
    preflight(&inputs)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    id: String,
    version: u32,
    engine_api: u32,
    #[serde(default)]
    load_after: Vec<String>,
    #[serde(default)]
    load_after_optional: Vec<String>,
    #[serde(default)]
    conflicts: Vec<String>,
    #[serde(default)]
    exclusive_groups: Vec<String>,
    #[serde(default)]
    declarations: Vec<String>,
    #[serde(default)]
    rules: Vec<String>,
    #[serde(default)]
    views: Vec<String>,
}

fn parse_manifest(
    input: &ManifestInput,
    index: usize,
) -> Result<(Api4Manifest, String), Api4Error> {
    let source = if input.source.is_empty() {
        format!("manifest[{index}]")
    } else {
        input.source.clone()
    };
    if input.text.len() > MAX_MANIFEST_BYTES {
        return Err(Api4Error::at(
            &source,
            "",
            "$",
            format!("清单超过 {MAX_MANIFEST_BYTES} 字节"),
        ));
    }
    if !input.text.trim_start().starts_with('{') {
        return Err(Api4Error::at(&source, "", "$", "清单根必须是 JSON 对象"));
    }
    let raw: RawManifest = serde_json::from_str(&input.text).map_err(|error| {
        Api4Error::at(&source, "", "$", format!("清单不是合法严格 JSON：{error}"))
    })?;
    let RawManifest {
        id,
        version,
        engine_api,
        load_after,
        load_after_optional,
        conflicts,
        exclusive_groups,
        declarations,
        rules,
        views,
        ..
    } = raw;

    validate_package_name(&id)
        .map_err(|what| Api4Error::at(&source, &id, "id", format!("mod id {what}")))?;
    if id == ENGINE_NAMESPACE {
        if !input.trusted_engine {
            return Err(Api4Error::at(
                &source,
                &id,
                "id",
                format!("{ENGINE_NAMESPACE} 名称空间由宿主保留，数据包不能伪造"),
            ));
        }
    } else if id == CORE_NAMESPACE {
        if !input.trusted_core {
            return Err(Api4Error::at(
                &source,
                &id,
                "id",
                format!("{CORE_NAMESPACE} 名称空间由宿主保留，数据包不能伪造"),
            ));
        }
    } else if input.trusted_engine || input.trusted_core {
        return Err(Api4Error::at(
            &source,
            &id,
            "id",
            format!("宿主可信清单只能使用 {ENGINE_NAMESPACE} 或 {CORE_NAMESPACE} 名称空间"),
        ));
    }
    if version == 0 {
        return Err(Api4Error::at(&source, &id, "version", "version 必须大于 0"));
    }
    check_engine_api(engine_api)
        .map_err(|message| Api4Error::at(&source, &id, "engine_api", message))?;

    validate_name_list(&load_after, "load_after", &source, &id, true)?;
    validate_name_list(
        &load_after_optional,
        "load_after_optional",
        &source,
        &id,
        true,
    )?;
    validate_name_list(&conflicts, "conflicts", &source, &id, true)?;
    validate_name_list(&exclusive_groups, "exclusive_groups", &source, &id, false)?;

    let mut seen_paths = BTreeMap::new();
    let declarations = validate_paths(
        "declarations",
        "data",
        &declarations,
        &source,
        &id,
        &mut seen_paths,
    )?;
    let rules = validate_paths("rules", "rules", &rules, &source, &id, &mut seen_paths)?;
    let views = validate_paths("views", "views", &views, &source, &id, &mut seen_paths)?;

    Ok((
        Api4Manifest {
            id,
            version,
            engine_api,
            load_after,
            load_after_optional,
            conflicts,
            exclusive_groups,
            declarations,
            rules,
            views,
            trusted_engine: input.trusted_engine,
            trusted_core: input.trusted_core,
        },
        source,
    ))
}

fn check_engine_api(declared: u32) -> Result<(), String> {
    if declared < MIN_SUPPORTED_ENGINE_API {
        return Err(format!(
            "清单 engine_api {declared} 低于当前 API4 解析器支持的最低版本 {MIN_SUPPORTED_ENGINE_API}，需要更新此 mod 或使用兼容解析器"
        ));
    }
    if declared > CURRENT_ENGINE_API {
        return Err(format!(
            "清单 engine_api {declared} 高于当前 API4 解析器版本 {CURRENT_ENGINE_API}，需要更新引擎"
        ));
    }
    Ok(())
}

fn validate_package_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > MAX_PACKAGE_NAME_BYTES {
        return Err(format!("必须非空且不超过 {MAX_PACKAGE_NAME_BYTES} 字节"));
    }
    if matches!(name, "." | "..") {
        return Err("不能是 \".\" 或 \"..\"".to_string());
    }
    if !name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
    {
        return Err("只能包含 ASCII 字母、数字、下划线、短横线和点".to_string());
    }
    Ok(())
}

fn validate_declaration_name(name: &str) -> Result<(), String> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_PACKAGE_NAME_BYTES {
        return Err(format!("必须非空且不超过 {MAX_PACKAGE_NAME_BYTES} 字节"));
    }
    if !bytes[0].is_ascii_lowercase() {
        return Err("必须以小写 ASCII 字母开头".to_string());
    }
    if !bytes
        .iter()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_')
    {
        return Err("只能包含小写 ASCII 字母、数字和下划线".to_string());
    }
    Ok(())
}

fn validate_name_list(
    values: &[String],
    field: &str,
    source: &str,
    package: &str,
    forbid_self: bool,
) -> Result<(), Api4Error> {
    let mut seen = BTreeSet::new();
    for (index, value) in values.iter().enumerate() {
        let path = format!("{field}[{index}]");
        validate_package_name(value).map_err(|what| {
            Api4Error::at(
                source,
                package,
                &path,
                format!("{field} 里的 \"{value}\" {what}"),
            )
        })?;
        if forbid_self && value == package {
            return Err(Api4Error::at(
                source,
                package,
                &path,
                format!("{field} 不能引用自己"),
            ));
        }
        if !seen.insert(value.as_str()) {
            return Err(Api4Error::at(
                source,
                package,
                &path,
                format!("{field} 里的 \"{value}\" 重复"),
            ));
        }
    }
    Ok(())
}

fn validate_paths(
    kind: &'static str,
    root: &str,
    values: &[String],
    source: &str,
    package: &str,
    seen_all: &mut BTreeMap<String, &'static str>,
) -> Result<Vec<String>, Api4Error> {
    if values.len() > MAX_API4_FILES {
        return Err(Api4Error::at(
            source,
            package,
            kind,
            format!("{kind} 文件数量 {} 超过上限 {MAX_API4_FILES}", values.len()),
        ));
    }
    let mut seen = BTreeSet::new();
    let mut paths = Vec::with_capacity(values.len());
    for (index, path) in values.iter().enumerate() {
        let field = format!("{kind}[{index}]");
        validate_relative_path(kind, root, path)
            .map_err(|message| Api4Error::at(source, package, &field, message))?;
        if !seen.insert(path.as_str()) {
            return Err(Api4Error::at(
                source,
                package,
                &field,
                format!("{kind} 路径 \"{path}\" 重复"),
            ));
        }
        if let Some(previous) = seen_all.insert(path.clone(), kind) {
            return Err(Api4Error::at(
                source,
                package,
                &field,
                format!("文件路径 \"{path}\" 已被 {previous} 声明"),
            ));
        }
        paths.push(path.clone());
    }
    Ok(paths)
}

fn validate_relative_path(kind: &str, root: &str, path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err(format!("{kind} 路径必须是非空包内相对路径"));
    }
    if path.len() > MAX_PATH_BYTES {
        return Err(format!("{kind} 路径 \"{path}\" 超过 {MAX_PATH_BYTES} 字节"));
    }
    if path.chars().any(char::is_control) {
        return Err(format!("{kind} 路径 \"{path}\" 含控制字符"));
    }
    if path.contains('\\') {
        return Err(format!("{kind} 路径 \"{path}\" 不能包含反斜杠"));
    }
    if path.starts_with('/') || path.contains(':') {
        return Err(format!("{kind} 路径 \"{path}\" 必须是包内相对路径"));
    }
    let parts: Vec<&str> = path.split('/').collect();
    if parts
        .iter()
        .any(|part| part.is_empty() || matches!(*part, "." | ".."))
    {
        return Err(format!(
            "{kind} 路径 \"{path}\" 不能包含空段、\".\" 或 \"..\""
        ));
    }
    if parts.first().copied() != Some(root) || parts.len() < 2 {
        return Err(format!("{kind} 路径 \"{path}\" 必须位于 {root}/ 下"));
    }
    let extension = parts
        .last()
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, ext)| ext);
    if !matches!(extension, Some("json" | "jsonc")) {
        return Err(format!(
            "{kind} 路径 \"{path}\" 必须使用 .json 或 .jsonc 扩展名"
        ));
    }
    Ok(())
}

fn find_cycle(
    entries: &[(Api4Manifest, String)],
    by_id: &BTreeMap<String, Api4Manifest>,
) -> Option<Vec<String>> {
    fn visit(
        id: &str,
        by_id: &BTreeMap<String, Api4Manifest>,
        state: &mut BTreeMap<String, u8>,
        path: &mut Vec<String>,
    ) -> Option<Vec<String>> {
        state.insert(id.to_string(), 1);
        path.push(id.to_string());
        let manifest = by_id.get(id)?;
        let mut deps: BTreeSet<&str> = manifest.load_after.iter().map(String::as_str).collect();
        for dependency in &manifest.load_after_optional {
            if by_id.contains_key(dependency) {
                deps.insert(dependency.as_str());
            }
        }
        for dependency in deps {
            match state.get(dependency).copied().unwrap_or(0) {
                0 => {
                    if let Some(cycle) = visit(dependency, by_id, state, path) {
                        return Some(cycle);
                    }
                }
                1 => {
                    let start = path.iter().position(|node| node == dependency).unwrap_or(0);
                    let mut cycle = path[start..].to_vec();
                    cycle.push(dependency.to_string());
                    return Some(cycle);
                }
                _ => {}
            }
        }
        path.pop();
        state.insert(id.to_string(), 2);
        None
    }

    let mut state = BTreeMap::new();
    for (manifest, _) in entries {
        if state.get(&manifest.id).copied().unwrap_or(0) == 0 {
            let mut path = Vec::new();
            if let Some(cycle) = visit(&manifest.id, by_id, &mut state, &mut path) {
                return Some(cycle);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECTION_5_1: &str = r#"{
      "id": "lab",
      "version": 1,
      "engine_api": 4,
      "declarations": ["data/components.jsonc", "data/prototypes.jsonc"],
      "rules": ["rules/heat.jsonc"],
      "views": ["views/thermal.jsonc"]
    }"#;

    const ENGINE_IDENTITY: &str = r#"{
      "id": "engine",
      "version": 1,
      "engine_api": 4,
      "declarations": ["data/identity.jsonc"]
    }"#;

    fn manifest(id: &str, extra: &str) -> String {
        format!(r#"{{"id":"{id}","version":1,"engine_api":4{extra}}}"#)
    }

    fn error_for(manifests: &[ManifestInput]) -> Api4Error {
        preflight(manifests).expect_err("必须拒绝")
    }

    #[test]
    fn section_5_1_manifest_preflight_accepts_example() {
        let checked = preflight(&[
            ManifestInput::new("mods/lab/mod.json", SECTION_5_1),
            ManifestInput::trusted_engine("base/engine/mod.json", ENGINE_IDENTITY),
        ])
        .unwrap();

        let lab = checked.manifest("lab").unwrap();
        assert_eq!(lab.id, "lab");
        assert_eq!(lab.version, 1);
        assert_eq!(lab.engine_api, 4);
        assert_eq!(
            lab.declarations,
            ["data/components.jsonc", "data/prototypes.jsonc"]
        );
        assert_eq!(lab.rules, ["rules/heat.jsonc"]);
        assert_eq!(lab.views, ["views/thermal.jsonc"]);
        assert!(lab.load_after.is_empty());
        assert!(!lab.trusted_engine);

        assert!(checked.trusted_engine_present());
        assert!(checked.manifest("engine").unwrap().trusted_engine);
        assert_eq!(checked.order(), ["engine", "lab"]);
        let ordered: Vec<&str> = checked
            .ordered()
            .map(|manifest| manifest.id.as_str())
            .collect();
        assert_eq!(ordered, ["engine", "lab"]);
        let mods: Vec<ModRef> = checked.applied().mods.clone();
        assert_eq!(
            mods,
            [
                ModRef {
                    id: "engine".into(),
                    version: 1
                },
                ModRef {
                    id: "lab".into(),
                    version: 1
                }
            ]
        );
        assert!(checked.hard_closure("lab").unwrap().is_empty());

        // 输入顺序不影响稳定装配顺序与哈希。
        let reversed = preflight(&[
            ManifestInput::trusted_engine("base/engine/mod.json", ENGINE_IDENTITY),
            ManifestInput::new("mods/lab/mod.json", SECTION_5_1),
        ])
        .unwrap();
        assert_eq!(reversed.order(), checked.order());
        assert_eq!(reversed.applied(), checked.applied());
    }

    #[test]
    fn file_paths_are_confined_typed_and_unique() {
        for path in [
            "../data/x.jsonc",
            "/data/x.jsonc",
            "data/../x.jsonc",
            "data/./x.jsonc",
            "data//x.jsonc",
            "data\\\\x.jsonc",
            "data/x.txt",
            "rules/x.jsonc",
            "data/x",
        ] {
            let text =
                format!(r#"{{"id":"lab","version":1,"engine_api":4,"declarations":["{path}"]}}"#);
            let error = error_for(&[ManifestInput::new("lab/mod.json", text)]);
            assert_eq!(error.package, "lab");
            assert_eq!(error.field, "declarations[0]");
            assert!(
                error.message.contains("路径") || error.message.contains("declarations"),
                "{path}: {error}"
            );
        }
        for path in [
            "rules/../heat.jsonc",
            "rules//heat.jsonc",
            "rules/heat.lua",
            "heat.jsonc",
        ] {
            let text = format!(r#"{{"id":"lab","version":1,"engine_api":4,"rules":["{path}"]}}"#);
            let error = error_for(&[ManifestInput::new("lab/mod.json", text)]);
            assert_eq!(error.field, "rules[0]");
        }
        for path in [
            "views/../thermal.jsonc",
            "data/thermal.jsonc",
            "views/thermal.txt",
        ] {
            let text = format!(r#"{{"id":"lab","version":1,"engine_api":4,"views":["{path}"]}}"#);
            let error = error_for(&[ManifestInput::new("lab/mod.json", text)]);
            assert_eq!(error.field, "views[0]");
        }

        let duplicate = manifest(
            "lab",
            r#","declarations":["data/components.jsonc","data/components.jsonc"]"#,
        );
        let error = error_for(&[ManifestInput::new("lab/mod.json", duplicate)]);
        assert_eq!(error.field, "declarations[1]");
        assert!(error.message.contains("重复"), "{error}");

        let duplicate_rule = manifest("lab", r#","rules":["rules/heat.jsonc","rules/heat.jsonc"]"#);
        let error = error_for(&[ManifestInput::new("lab/mod.json", duplicate_rule)]);
        assert_eq!(error.field, "rules[1]");
        assert!(error.message.contains("重复"), "{error}");

        let duplicate_view = manifest(
            "lab",
            r#","views":["views/thermal.jsonc","views/thermal.jsonc"]"#,
        );
        let error = error_for(&[ManifestInput::new("lab/mod.json", duplicate_view)]);
        assert_eq!(error.field, "views[1]");
        assert!(error.message.contains("重复"), "{error}");
    }

    #[test]
    fn ids_versions_and_strict_json_are_checked() {
        let invalid_ids = [
            r#"{"id":"","version":1,"engine_api":4}"#,
            r#"{"id":"bad/name","version":1,"engine_api":4}"#,
            r#"{"id":"has space","version":1,"engine_api":4}"#,
            r#"{"id":".","version":1,"engine_api":4}"#,
            r#"{"id":"..","version":1,"engine_api":4}"#,
        ];
        for text in invalid_ids {
            let error = error_for(&[ManifestInput::new("bad/mod.json", text)]);
            assert_eq!(error.field, "id");
        }

        let zero_version = r#"{"id":"lab","version":0,"engine_api":4}"#;
        assert_eq!(
            error_for(&[ManifestInput::new("lab/mod.json", zero_version)]).field,
            "version"
        );

        for api in ["1", "3", "5"] {
            let text = format!(r#"{{"id":"lab","version":1,"engine_api":{api}}}"#);
            let error = error_for(&[ManifestInput::new("lab/mod.json", text)]);
            assert_eq!(error.field, "engine_api");
        }

        for bad_json in [
            r#"{"id":"lab","version":1,"engine_api":4,"unknown":true}"#,
            r#"{"id":"lab","version":1,"engine_api":4,"load_after":["lab"]}"#,
            r#"{"id":"lab","version":1,"engine_api":4,"conflicts":["lab"]}"#,
            r#"{"id":"lab","version":1,"engine_api":4,"load_after":["a","a"]}"#,
            r#"{"id":"lab","version":1,"engine_api":4,}"#,
            r#"{"id":"lab","version":1,"engine_api":4,"id":"other"}"#,
            r#"{"id":"lab","version":1,"engine_api":4"#,
            r#"["lab",1,4]"#,
            r#"["lab",1,4,"engine","data"]"#,
            r#"[]"#,
            r#"null"#,
        ] {
            assert!(
                preflight(&[ManifestInput::new("lab/mod.json", bad_json)]).is_err(),
                "{bad_json}"
            );
        }
        let unknown = r#"{"id":"lab","version":1,"engine_api":4,"unknown":true}"#;
        let error = error_for(&[ManifestInput::new("lab/mod.json", unknown)]);
        assert!(error.message.contains("JSON"), "{error}");

        for array_form in [r#"["lab",1,4]"#, r#"[]"#, r#"null"#, r#""lab""#] {
            let error = error_for(&[ManifestInput::new("lab/mod.json", array_form)]);
            assert_eq!(error.field, "$");
            assert!(error.message.contains("JSON 对象"), "{array_form}: {error}");
        }
    }

    #[test]
    fn engine_namespace_is_host_trusted_and_cannot_be_forged() {
        let forged = manifest("engine", "");
        let error = error_for(&[ManifestInput::new("mods/forged/mod.json", forged)]);
        assert_eq!(error.field, "id");
        assert!(error.message.contains("engine"), "{error}");
        assert!(error.message.contains("宿主"), "{error}");

        let wrong_host = manifest("lab", "");
        let error = error_for(&[ManifestInput::trusted_engine("base/mod.json", wrong_host)]);
        assert_eq!(error.field, "id");
        assert!(error.message.contains("宿主可信"), "{error}");

        let without_engine =
            preflight(&[ManifestInput::new("mods/lab/mod.json", SECTION_5_1)]).unwrap();
        let error = without_engine
            .check_declaration_reference("lab", "engine:identity")
            .unwrap_err();
        assert_eq!(error.field, "reference");
        assert!(error.message.contains("engine"), "{error}");

        let checked = preflight(&[
            ManifestInput::trusted_engine("base/engine/mod.json", ENGINE_IDENTITY),
            ManifestInput::new("mods/lab/mod.json", SECTION_5_1),
        ])
        .unwrap();
        assert!(checked
            .check_declaration_reference("lab", "engine:identity")
            .is_ok());
        assert!(checked
            .check_declaration_reference("lab", "lab:thermal")
            .is_ok());
        assert!(checked
            .check_declaration_reference("lab", "engine:Bad")
            .is_err());
        assert!(checked
            .check_declaration_reference("lab", "no_colon")
            .is_err());
    }

    #[test]
    fn dependencies_conflicts_cycles_and_order_are_diagnosed() {
        let missing = manifest("lab", r#","load_after":["missing"]"#);
        let error = error_for(&[ManifestInput::new("lab/mod.json", missing)]);
        assert_eq!(error.field, "load_after[0]");
        assert!(error.message.contains("missing"), "{error}");

        let optional_missing = manifest("lab", r#","load_after_optional":["missing"]"#);
        assert!(preflight(&[ManifestInput::new("lab/mod.json", optional_missing)]).is_ok());

        let conflict_a = manifest("a", r#","conflicts":["b"]"#);
        let conflict_b = manifest("b", "");
        let error = error_for(&[
            ManifestInput::new("a/mod.json", conflict_a),
            ManifestInput::new("b/mod.json", conflict_b),
        ]);
        assert_eq!(error.field, "conflicts");
        assert!(
            error.message.contains("a") && error.message.contains("b"),
            "{error}"
        );
        // 冲突对象不在集合中不报错。
        let lone_conflict = manifest("a", r#","conflicts":["b"]"#);
        assert!(preflight(&[ManifestInput::new("a/mod.json", lone_conflict)]).is_ok());

        let group_a = manifest("a", r#","exclusive_groups":["renderer"]"#);
        let group_b = manifest("b", r#","exclusive_groups":["renderer"]"#);
        let error = error_for(&[
            ManifestInput::new("a/mod.json", group_a),
            ManifestInput::new("b/mod.json", group_b),
        ]);
        assert_eq!(error.field, "exclusive_groups");
        assert!(error.message.contains("renderer"), "{error}");

        let cycle_a = manifest("a", r#","load_after":["b"]"#);
        let cycle_b = manifest("b", r#","load_after":["a"]"#);
        let error = error_for(&[
            ManifestInput::new("a/mod.json", cycle_a),
            ManifestInput::new("b/mod.json", cycle_b),
        ]);
        assert_eq!(error.field, "load_after");
        assert!(error.message.contains("环"), "{error}");
        assert!(
            error.message.contains("a -> b -> a") || error.message.contains("b -> a -> b"),
            "{error}"
        );

        let dup_a = manifest("a", "");
        let error = error_for(&[
            ManifestInput::new("a/mod.json", dup_a.clone()),
            ManifestInput::new("a/copy/mod.json", dup_a),
        ]);
        assert_eq!(error.field, "id");
        assert!(error.message.contains("重复"), "{error}");

        // 与现有 mod 排序语义一致：新就绪的 a 抢占较大的 z。
        let z = manifest("z", "");
        let a = manifest("a", r#","load_after_optional":["b","absent"]"#);
        let b = manifest("b", "");
        let checked = preflight(&[
            ManifestInput::new("z/mod.json", z),
            ManifestInput::new("a/mod.json", a),
            ManifestInput::new("b/mod.json", b),
        ])
        .unwrap();
        assert_eq!(checked.order(), ["b", "a", "z"]);
    }

    #[test]
    fn declaration_reference_permissions_follow_hard_dependency_closure() {
        let checked = preflight(&[
            ManifestInput::new(
                "lab/mod.json",
                manifest(
                    "lab",
                    r#","load_after":["mid"],"load_after_optional":["opt"]"#,
                ),
            ),
            ManifestInput::new("mid/mod.json", manifest("mid", r#","load_after":["base"]"#)),
            ManifestInput::new("base/mod.json", manifest("base", "")),
            ManifestInput::new("opt/mod.json", manifest("opt", "")),
        ])
        .unwrap();

        assert_eq!(
            checked.hard_closure("lab").unwrap(),
            &BTreeSet::from(["mid".to_string(), "base".to_string()])
        );
        assert_eq!(
            checked.hard_closure("mid").unwrap(),
            &BTreeSet::from(["base".to_string()])
        );
        assert!(checked.hard_closure("base").unwrap().is_empty());

        assert!(checked
            .check_declaration_reference("lab", "lab:thermal")
            .is_ok());
        assert!(checked
            .check_declaration_reference("lab", "mid:part")
            .is_ok());
        assert!(checked
            .check_declaration_reference("lab", "base:part")
            .is_ok());
        let engine_without_host = checked
            .check_declaration_reference("lab", "engine:identity")
            .unwrap_err();
        assert_eq!(engine_without_host.field, "reference");
        assert!(
            engine_without_host.message.contains("engine"),
            "{engine_without_host}"
        );

        let optional = checked
            .check_declaration_reference("lab", "opt:part")
            .unwrap_err();
        assert_eq!(optional.field, "reference");
        assert!(optional.message.contains("硬依赖"), "{optional}");

        let unrelated = checked
            .check_declaration_reference("base", "lab:thermal")
            .unwrap_err();
        assert!(unrelated.message.contains("硬依赖"), "{unrelated}");

        let unknown_from = checked
            .check_declaration_reference("ghost", "lab:thermal")
            .unwrap_err();
        assert_eq!(unknown_from.field, "package");
    }

    #[test]
    fn unsupported_api3_fields_are_rejected_strictly() {
        for field in [
            r#""actions":["heat"]"#,
            r#""data":["data/layer.jsonc"]"#,
            r#""scripts":["scripts/probe.lua"]"#,
            r#""params":[]"#,
            r#""presentation":[]"#,
            r#""input_bindings":[]"#,
        ] {
            let text = format!(r#"{{"id":"lab","version":1,"engine_api":4,{field}}}"#);
            let error = error_for(&[ManifestInput::new("lab/mod.json", text)]);
            assert!(error.message.contains("JSON"), "{field}: {error}");
        }

        let text = r#"{
          "id": "lab",
          "version": 1,
          "engine_api": 4,
          "declarations": ["data/components.jsonc"]
        }"#;
        let checked = preflight(&[ManifestInput::new("lab/mod.json", text)]).unwrap();
        assert_eq!(
            checked.manifest("lab").unwrap().declarations,
            ["data/components.jsonc"]
        );
    }

    #[test]
    fn core_namespace_requires_trusted_core_and_preserves_engine_trust() {
        let core_manifest =
            r#"{"id":"core","version":1,"engine_api":4,"declarations":["data/survival.jsonc"]}"#;
        let forged = error_for(&[ManifestInput::new("mods/core/mod.json", core_manifest)]);
        assert_eq!(forged.field, "id");
        assert!(forged.message.contains("core") && forged.message.contains("宿主"));

        let wrong_trust = error_for(&[ManifestInput::trusted_engine(
            "mods/core/mod.json",
            core_manifest,
        )]);
        assert_eq!(wrong_trust.field, "id");
        assert!(wrong_trust.message.contains("宿主"));

        let checked = preflight(&[
            ManifestInput::trusted_core("base/core/mod.json", core_manifest),
            ManifestInput::trusted_engine("base/engine/mod.json", ENGINE_IDENTITY),
            ManifestInput::new("mods/lab/mod.json", SECTION_5_1),
        ])
        .unwrap();
        assert!(checked.trusted_core_present());
        assert!(checked.trusted_engine_present());
        let core = checked.manifest("core").unwrap();
        assert!(core.trusted_core);
        assert!(!core.trusted_engine);
        assert!(!checked.manifest("lab").unwrap().trusted_core);
        let no_dependency = checked
            .check_declaration_reference("lab", "core:health")
            .unwrap_err();
        assert_eq!(no_dependency.field, "reference");
        assert!(no_dependency.message.contains("硬依赖"));
        assert!(checked
            .check_declaration_reference("lab", "engine:identity")
            .is_ok());

        let lab_with_core = r#"{
          "id": "lab",
          "version": 1,
          "engine_api": 4,
          "load_after": ["core"],
          "declarations": ["data/components.jsonc", "data/prototypes.jsonc"],
          "rules": ["rules/heat.jsonc"],
          "views": ["views/thermal.jsonc"]
        }"#;
        let with_dependency = preflight(&[
            ManifestInput::trusted_core("base/core/mod.json", core_manifest),
            ManifestInput::new("mods/lab/mod.json", lab_with_core),
        ])
        .unwrap();
        assert!(with_dependency
            .check_declaration_reference("lab", "core:health")
            .is_ok());

        let without_core =
            preflight(&[ManifestInput::new("mods/lab/mod.json", SECTION_5_1)]).unwrap();
        let missing = without_core
            .check_declaration_reference("lab", "core:health")
            .unwrap_err();
        assert_eq!(missing.field, "reference");
        assert!(missing.message.contains("core") && missing.message.contains("宿主可信"));
    }
}
