//! 目录式 mod 包：从磁盘读到 `Mods` 集合的唯一入口。
//!
//! 包格式刻意保持「数据 + 声明」，不加载任何可执行代码：
//!
//! ```text
//! mods/
//!   fishing/
//!     mod.json                清单（严格 JSON，未知字段报错）
//!     data/voxel_objects.jsonc 静态数据补丁（JSONC）
//! ```
//!
//! 解析分两步：先把清单读成**拥有所有权**的 [`PackageManifest`]（可在 FFI 里
//! 持有、可测试），装配时再经 [`LoadedPackage::to_mod`] 转成 `'static` 的
//! [`ModManifest`] 交给 [`game_engine::modding::Mods`]。重复装配时复用最近的静态清单与补丁，
//! 不把可执行逻辑、脚本或会话状态存入缓存。
//!
//! 包不参与存档身份：存档冻结的是 mod 清单 `(id, version)` 与插件装配序列，
//! 包内容改了但 id/version 没变，读档照样放行——发布者必须升 version。

use std::collections::BTreeSet;
use std::fmt;
use std::marker::PhantomData;
use std::path::{Component, Path, PathBuf};

use bevy::prelude::*;
use game_engine::input::ACTION_NAME_MAX_BYTES;
use game_engine::modding::{
    Mod, ModContext, ModFieldSpec, ModFieldVis, ModManifest, ModPayloadSpec, ParamScope, ParamSpec,
    ParamType, VisibleIf,
};
use game_engine::spec::GameSpec;

use crate::static_data::{strip_jsonc, ObjectTableKind};

mod static_adapter;
mod ui;
pub(crate) use ui::collect_active_mod_ui;
pub use ui::ActiveModUi;

/// 清单文件名（相对包根目录）。
pub const PACKAGE_MANIFEST_FILE: &str = "mod.json";
/// 当前引擎 API 版本。
///
/// 包清单里的 `engine_api` 表示「按哪一版 API 写的」，落在
/// `[MIN_SUPPORTED_ENGINE_API, CURRENT_ENGINE_API]` 内即放行。
/// 只增不改的扩展（新字段、新载荷）只把它加一；
/// 破坏性变更才同时提高 [`MIN_SUPPORTED_ENGINE_API`]。
pub const CURRENT_ENGINE_API: u32 = 3;
/// 引擎仍然兼容的最低 `engine_api`。低于它的包按「需要更新」拒绝。
pub const MIN_SUPPORTED_ENGINE_API: u32 = 1;
/// 单次扫描的包数量上限。
pub const MAX_PACKAGES: usize = 64;
/// 数据补丁和规则文件各自的数量上限。
pub const MAX_DATA_FILES: usize = 64;
/// 每个包的 Lua 脚本数量上限。
pub const MAX_SCRIPT_FILES: usize = 64;
/// 单个 Lua 脚本大小上限。
pub const MAX_SCRIPT_FILE_BYTES: u64 = 256 * 1024;
/// 清单文件大小上限。
pub const MAX_MANIFEST_BYTES: u64 = 256 * 1024;
/// 单个数据补丁文件大小上限。
pub const MAX_DATA_FILE_BYTES: u64 = 1024 * 1024;
/// 数据补丁、规则和脚本共用的包预算。
pub const MAX_PACKAGE_BYTES: u64 = 8 * 1024 * 1024;
/// mod id / 依赖名 / 动作名 / 表现字段名的通用长度上限（字节）。
pub const MAX_PACKAGE_NAME_BYTES: usize = 64;

/// 包解析失败的大类。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackageErrorKind {
    /// 文件系统错误（缺目录 / 读失败）。
    Io,
    /// 清单缺失、不是合法 JSON、或字段类型不对。
    Manifest,
    /// 清单语义不合法（重名、越界、非法名字）。
    Schema,
    /// 数据补丁缺失或格式不对。
    Data,
    /// `engine_api` 不在当前引擎支持的区间内（过旧或过新）。
    EngineApi,
}

impl PackageErrorKind {
    /// 跨 FFI / UI 的稳定错误码。
    pub const fn code(self) -> &'static str {
        match self {
            Self::Io => "mod.package.io",
            Self::Manifest => "mod.package.manifest",
            Self::Schema => "mod.package.schema",
            Self::Data => "mod.package.data",
            Self::EngineApi => "mod.package.engine_api",
        }
    }
}

/// 一个包的错误（带包路径，便于 UI 定位）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageError {
    path: PathBuf,
    kind: PackageErrorKind,
    message: String,
    diagnostics: Option<game_engine::rules::BuildErrors>,
}

impl PackageError {
    fn new(path: impl Into<PathBuf>, kind: PackageErrorKind, message: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            kind,
            message: message.into(),
            diagnostics: None,
        }
    }

    fn with_diagnostics(
        path: impl Into<PathBuf>,
        kind: PackageErrorKind,
        diagnostics: game_engine::rules::BuildErrors,
    ) -> Self {
        Self {
            path: path.into(),
            kind,
            message: diagnostics.to_string(),
            diagnostics: Some(diagnostics),
        }
    }

    /// 规则文件的完整结构化诊断；非规则错误返回 None。
    pub fn diagnostics(&self) -> Option<&game_engine::rules::BuildErrors> {
        self.diagnostics.as_ref()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn kind(&self) -> PackageErrorKind {
        self.kind
    }

    pub fn code(&self) -> &'static str {
        self.kind.code()
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for PackageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "mod 包 {}：{}", self.path.display(), self.message)
    }
}

impl std::error::Error for PackageError {}

/// 参数类型（拥有所有权版本，用于反序列化）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PackageParamType {
    Bool,
    Int {
        min: i64,
        max: i64,
        step: i64,
    },
    Fixed {
        scale: u32,
        min: i64,
        max: i64,
        step: i64,
    },
    Enum {
        values: Vec<String>,
    },
}

/// 参数作用域。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackageParamScope {
    World,
    Debug,
}

/// 一条包参数声明。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageParam {
    pub key: String,
    pub ty: PackageParamType,
    pub default: i64,
    pub scope: PackageParamScope,
    pub group: String,
    pub visible_if: Option<(String, i64)>,
}

/// 一个表现字段声明。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageField {
    pub key: u16,
    pub name: String,
    pub visibility: ModFieldVis,
    pub required_bits: u32,
}

/// 一个表现子种类声明。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackagePayload {
    pub name: String,
    pub fields: Vec<PackageField>,
}

/// 一个 Lua 脚本文件（已读取为文本，尚未编译）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageScript {
    /// 相对包根目录的路径（清单里写的原样）。
    pub path: String,
    /// UTF-8 源码。
    pub source: String,
}

/// 一个数据补丁文件（已校验存在与顶层 schema）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageData {
    /// 相对包根目录的路径（清单里写的原样）。
    pub path: String,
    /// 原始 JSON/JSONC 文本。只有 data 路径会登记为 `ObjectLayer`。
    pub text: String,
}

/// 只允许绑定本包声明的动作。未绑定的动作仍可供 UI 或其他模块消费。
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct PackageInputBinding {
    pub action: String,
    pub trigger: InputTrigger,
    pub event: Option<String>,
    pub ability: Option<String>,
    /// 仅用于 ActorInputCaps 提示，实际请求由角色状态图裁决。
    pub capability: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InputTrigger {
    Pressed,
    Released,
    Held,
}

/// 解析后、尚未 `'static` 化的清单。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageManifest {
    pub id: String,
    pub version: u32,
    pub engine_api: u32,
    pub load_after: Vec<String>,
    pub load_after_optional: Vec<String>,
    pub conflicts: Vec<String>,
    pub exclusive_groups: Vec<String>,
    pub actions: Vec<String>,
    pub input_bindings: Vec<PackageInputBinding>,
    pub params: Vec<PackageParam>,
    pub presentation: Vec<PackagePayload>,
    /// 数据补丁路径（相对包根目录，清单里写的原样）。
    pub data: Vec<String>,
    pub rules: Vec<String>,
    /// Lua 脚本路径（相对包根目录，清单里写的原样）。
    pub scripts: Vec<String>,
}

/// 一个已解析的包。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedPackage {
    /// 包根目录（扫描时得到；FFI 报错 / UI 展示用）。
    pub source: PathBuf,
    pub manifest: PackageManifest,
    pub data: Vec<PackageData>,
    pub rules: Vec<PackageData>,
    /// 已读取的 Lua 脚本，按清单顺序；装配时交给 `ScriptSources`。
    pub scripts: Vec<PackageScript>,
}

impl LoadedPackage {
    /// 包 id。
    pub fn id(&self) -> &str {
        &self.manifest.id
    }

    /// 版本。
    pub fn version(&self) -> u32 {
        self.manifest.version
    }

    /// 改成 `'static` 的 mod，交给 `Mods::push`。
    ///
    /// 仅限冷路径。最近 MAX_PACKAGES 个包按 id 查找、按内容复用。
    /// 变更或淘汰后重新生成的静态数据仍会驻留到进程退出。
    pub fn to_mod<S: GameSpec>(&self) -> PackageMod<S> {
        static_adapter::adapt(self)
    }
}

/// 玩家建档时按输入顺序报告的第一个选择错误。
#[derive(Debug, PartialEq, Eq)]
pub enum WorldPackageError {
    /// 重复选择的完整插件 ID。
    Duplicate(String),
    /// 不是目录包的完整插件 ID。
    Unknown(String),
    /// 本地没有安装的包名（不含前缀）。
    Missing(String),
}

/// 仅接受已安装的目录包，保持请求顺序；空选择代表基础世界。
pub fn select_world_packages(
    ids: &[String],
    installed: &[LoadedPackage],
) -> Result<Vec<LoadedPackage>, WorldPackageError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut by_name = std::collections::BTreeMap::new();
    for package in installed {
        // 与原来的顺序查找一致，同名时以第一个为准。
        by_name.entry(package.id()).or_insert(package);
    }
    let mut packages = Vec::with_capacity(ids.len());
    let mut seen = BTreeSet::new();
    for id in ids {
        if !seen.insert(id.as_str()) {
            return Err(WorldPackageError::Duplicate(id.clone()));
        }
        let name = id
            .strip_prefix("package:")
            .ok_or_else(|| WorldPackageError::Unknown(id.clone()))?;
        let &package = by_name
            .get(name)
            .ok_or_else(|| WorldPackageError::Missing(name.to_owned()))?;
        packages.push(package.clone());
    }
    Ok(packages)
}

/// 目录式包转成的 native mod。
pub struct PackageMod<S: GameSpec> {
    manifest: &'static ModManifest,
    layers: Vec<&'static str>,
    rules: RulePackage,
    bindings: Vec<PackageInputBinding>,
    _spec: PhantomData<S>,
}

impl<S: GameSpec> Mod<S> for PackageMod<S> {
    fn manifest(&self) -> &'static ModManifest {
        self.manifest
    }

    fn install(&self, ctx: &mut ModContext<'_, S>) {
        if !self.bindings.is_empty() {
            ctx.app()
                .world_mut()
                .get_resource_or_init::<InputPackages>()
                .0
                .push((self.manifest, self.bindings.clone()));
        }
        ctx.app()
            .world_mut()
            .get_resource_or_init::<RulePackages>()
            .0
            .push(self.rules.clone());
        for layer in &self.layers {
            ctx.add_object_layer(layer);
        }
    }
}

/// 只携带解析规则所需的包元数据和原文；不将规则文本泄漏到静态适配器。
#[derive(Clone)]
pub(crate) struct RulePackage {
    pub id: String,
    pub dependencies: Vec<String>,
    pub files: std::sync::Arc<[PackageData]>,
}

impl From<&LoadedPackage> for RulePackage {
    fn from(package: &LoadedPackage) -> Self {
        Self {
            id: package.id().to_owned(),
            dependencies: package.manifest.load_after.clone(),
            files: package.rules.as_slice().into(),
        }
    }
}

#[derive(bevy::prelude::Resource, Default)]
pub(crate) struct RulePackages(pub Vec<RulePackage>);

#[derive(Resource, Default)]
pub(crate) struct InputPackages(pub Vec<(&'static ModManifest, Vec<PackageInputBinding>)>);

/// 读一个包目录。目录里必须正好有 [`PACKAGE_MANIFEST_FILE`]。
pub fn load_package(dir: &Path) -> Result<LoadedPackage, PackageError> {
    let manifest_path = dir.join(PACKAGE_MANIFEST_FILE);
    let metadata = std::fs::metadata(&manifest_path).map_err(|error| {
        PackageError::new(
            &manifest_path,
            PackageErrorKind::Io,
            format!("读不到 {PACKAGE_MANIFEST_FILE}：{error}"),
        )
    })?;
    if metadata.len() > MAX_MANIFEST_BYTES {
        return Err(PackageError::new(
            &manifest_path,
            PackageErrorKind::Manifest,
            format!("清单超过 {MAX_MANIFEST_BYTES} 字节"),
        ));
    }
    let text = std::fs::read_to_string(&manifest_path).map_err(|error| {
        PackageError::new(
            &manifest_path,
            PackageErrorKind::Io,
            format!("读取清单失败：{error}"),
        )
    })?;
    let raw: RawManifest = serde_json::from_str(&text).map_err(|error| {
        PackageError::new(
            &manifest_path,
            PackageErrorKind::Manifest,
            format!("清单不是合法 JSON：{error}"),
        )
    })?;
    let manifest = validate_manifest(&manifest_path, raw)?;

    let mut data = Vec::with_capacity(manifest.data.len());
    let mut total = 0u64;
    for relative in &manifest.data {
        let relative = Path::new(relative);
        let path = resolve_data_path(dir, relative)?;
        let metadata = std::fs::metadata(&path).map_err(|error| {
            PackageError::new(
                &path,
                PackageErrorKind::Data,
                format!("数据补丁 {} 不存在：{error}", relative.display()),
            )
        })?;
        if metadata.len() > MAX_DATA_FILE_BYTES {
            return Err(PackageError::new(
                &path,
                PackageErrorKind::Data,
                format!("数据补丁超过 {MAX_DATA_FILE_BYTES} 字节"),
            ));
        }
        total += metadata.len();
        if total > MAX_PACKAGE_BYTES {
            return Err(PackageError::new(
                &path,
                PackageErrorKind::Data,
                format!("包内数据补丁总大小超过 {MAX_PACKAGE_BYTES} 字节"),
            ));
        }
        let text = std::fs::read_to_string(&path).map_err(|error| {
            PackageError::new(&path, PackageErrorKind::Data, format!("读取失败：{error}"))
        })?;
        validate_data_patch(&path, &text)?;
        data.push(PackageData {
            path: relative.display().to_string(),
            text,
        });
    }

    let mut rules = Vec::with_capacity(manifest.rules.len());
    let mut seen = BTreeSet::new();
    for relative in &manifest.rules {
        let path = resolve_data_path(dir, Path::new(relative))?;
        let error = |message: String| PackageError::new(&path, PackageErrorKind::Data, message);
        let canonical = path.canonicalize().map_err(|e| error(e.to_string()))?;
        let root = dir.canonicalize().map_err(|e| error(e.to_string()))?;
        if !canonical.is_file()
            || !canonical.starts_with(root.join("rules"))
            || !seen.insert(canonical.clone())
        {
            return Err(error(format!("重复规则文件或指向 rules/ 之外：{relative}")));
        }
        use std::io::Read;
        let file = std::fs::File::open(canonical).map_err(|e| error(e.to_string()))?;
        let mut text = String::new();
        let bytes = file
            .take(MAX_DATA_FILE_BYTES + 1)
            .read_to_string(&mut text)
            .map_err(|e| error(e.to_string()))? as u64;
        total += bytes;
        if bytes > MAX_DATA_FILE_BYTES || total > MAX_PACKAGE_BYTES {
            return Err(error(format!("规则文件或包超过大小上限：{relative}")));
        }
        let file = PackageData {
            path: relative.clone(),
            text,
        };
        crate::rules::source::validate_file_detailed(&manifest.id, &file).map_err(|errors| {
            PackageError::with_diagnostics(&path, PackageErrorKind::Data, errors)
        })?;
        rules.push(file);
    }

    let mut scripts = Vec::with_capacity(manifest.scripts.len());
    for relative in &manifest.scripts {
        let relative_path = Path::new(relative);
        let path = resolve_data_path(dir, relative_path)?;
        let metadata = std::fs::metadata(&path).map_err(|error| {
            PackageError::new(
                &path,
                PackageErrorKind::Data,
                format!("脚本 {} 不存在：{error}", relative_path.display()),
            )
        })?;
        total = total.saturating_add(metadata.len());
        if total > MAX_PACKAGE_BYTES {
            return Err(PackageError::new(
                &path,
                PackageErrorKind::Data,
                "包超过总大小上限",
            ));
        }
        if metadata.len() > MAX_SCRIPT_FILE_BYTES {
            return Err(PackageError::new(
                &path,
                PackageErrorKind::Data,
                format!("脚本超过 {MAX_SCRIPT_FILE_BYTES} 字节"),
            ));
        }
        let source = std::fs::read_to_string(&path).map_err(|error| {
            PackageError::new(
                &path,
                PackageErrorKind::Data,
                format!("读取脚本失败：{error}"),
            )
        })?;
        scripts.push(PackageScript {
            path: relative.clone(),
            source,
        });
    }

    Ok(LoadedPackage {
        source: dir.to_path_buf(),
        manifest,
        data,
        rules,
        scripts,
    })
}

/// 扫描一个 mods 根目录。
///
/// - 根目录本身有 `mod.json` → 当成单个包；
/// - 否则把每个**子目录**当成包，没有 `mod.json` 的子目录跳过；
/// - 任一包失败 → 整体失败（半套 mod 比缺 mod 更危险）。
pub fn scan_package_root(root: &Path) -> Result<Vec<LoadedPackage>, Vec<PackageError>> {
    if root.join(PACKAGE_MANIFEST_FILE).is_file() {
        return load_package(root)
            .map(|package| vec![package])
            .map_err(|error| vec![error]);
    }
    let entries = std::fs::read_dir(root).map_err(|error| {
        vec![PackageError::new(
            root,
            PackageErrorKind::Io,
            format!("读不到 mods 目录：{error}"),
        )]
    })?;
    let mut dirs = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            vec![PackageError::new(
                root,
                PackageErrorKind::Io,
                format!("遍历 mods 目录失败：{error}"),
            )]
        })?;
        let path = entry.path();
        if path.is_dir() && path.join(PACKAGE_MANIFEST_FILE).is_file() {
            dirs.push(path);
        }
    }
    dirs.sort();
    if dirs.len() > MAX_PACKAGES {
        return Err(vec![PackageError::new(
            root,
            PackageErrorKind::Schema,
            format!("mod 包数量 {} 超过上限 {MAX_PACKAGES}", dirs.len()),
        )]);
    }

    let mut packages = Vec::with_capacity(dirs.len());
    let mut errors = Vec::new();
    for dir in dirs {
        match load_package(&dir) {
            Ok(package) => packages.push(package),
            Err(error) => errors.push(error),
        }
    }
    if !errors.is_empty() {
        errors.sort_by(|a, b| a.path.cmp(&b.path));
        return Err(errors);
    }

    packages.sort_by(|a, b| a.manifest.id.cmp(&b.manifest.id));
    let mut seen = BTreeSet::new();
    for package in &packages {
        if !seen.insert(package.manifest.id.clone()) {
            return Err(vec![PackageError::new(
                &package.source,
                PackageErrorKind::Schema,
                format!("mod id \"{}\" 重复", package.manifest.id),
            )]);
        }
    }
    Ok(packages)
}

// ─────────────────────────── 反序列化模型 ───────────────────────────

#[derive(Debug, serde::Deserialize)]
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
    actions: Vec<String>,
    #[serde(default)]
    input_bindings: Vec<PackageInputBinding>,
    #[serde(default)]
    params: Vec<RawParam>,
    #[serde(default)]
    presentation: Vec<RawPayload>,
    #[serde(default)]
    data: Vec<PathBuf>,
    #[serde(default, deserialize_with = "present_rules")]
    rules: Option<Vec<PathBuf>>,
    #[serde(default)]
    scripts: Vec<PathBuf>,
}

fn present_rules<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Vec<PathBuf>>, D::Error> {
    <Vec<PathBuf> as serde::Deserialize>::deserialize(d).map(Some)
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawParam {
    key: String,
    #[serde(rename = "type")]
    ty: RawParamType,
    default: i64,
    scope: RawScope,
    #[serde(default)]
    group: String,
    #[serde(default)]
    visible_if: Option<RawVisibleIf>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum RawParamType {
    Bool,
    Int {
        min: i64,
        max: i64,
        #[serde(default = "default_step")]
        step: i64,
    },
    Fixed {
        scale: u32,
        min: i64,
        max: i64,
        #[serde(default = "default_step")]
        step: i64,
    },
    Enum {
        values: Vec<String>,
    },
}

fn default_step() -> i64 {
    1
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum RawScope {
    World,
    Debug,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawVisibleIf {
    key: String,
    equals: i64,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPayload {
    name: String,
    #[serde(default)]
    fields: Vec<RawField>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawField {
    key: u16,
    name: String,
    #[serde(default)]
    visibility: RawVisibility,
    #[serde(default)]
    required_bits: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum RawVisibility {
    #[default]
    All,
    Required,
    ServerOnly,
}

// ─────────────────────────── 校验 ───────────────────────────

/// `engine_api` 区间判定。拆成纯函数，便于用任意区间做边界测试。
///
/// 过旧与过新给出不同文案：前者提示作者更新 mod，后者提示玩家更新游戏。
fn check_engine_api(declared: u32, min: u32, current: u32) -> Result<(), String> {
    if declared < min {
        return Err(format!(
            "清单 engine_api {declared} 低于当前引擎支持的最低版本 {min}，需要更新此 mod"
        ));
    }
    if declared > current {
        return Err(format!(
            "清单 engine_api {declared} 高于当前引擎版本 {current}，需要更新游戏"
        ));
    }
    Ok(())
}

fn validate_manifest(path: &Path, raw: RawManifest) -> Result<PackageManifest, PackageError> {
    let schema = |message: String| PackageError::new(path, PackageErrorKind::Schema, message);

    validate_name(&raw.id).map_err(|what| schema(format!("mod id {}", what)))?;
    if raw.version == 0 {
        return Err(schema("version 必须大于 0".to_string()));
    }
    check_engine_api(raw.engine_api, MIN_SUPPORTED_ENGINE_API, CURRENT_ENGINE_API)
        .map_err(|message| PackageError::new(path, PackageErrorKind::EngineApi, message))?;

    validate_name_list(&raw.load_after, "load_after", &schema)?;
    validate_name_list(&raw.load_after_optional, "load_after_optional", &schema)?;
    validate_name_list(&raw.conflicts, "conflicts", &schema)?;
    validate_name_list(&raw.exclusive_groups, "exclusive_groups", &schema)?;
    if raw.load_after.iter().any(|name| name == &raw.id)
        || raw.load_after_optional.iter().any(|name| name == &raw.id)
    {
        return Err(schema("load_after 不能引用自己".to_string()));
    }
    if raw.conflicts.iter().any(|name| name == &raw.id) {
        return Err(schema("conflicts 不能引用自己".to_string()));
    }

    validate_actions(&raw.actions).map_err(&schema)?;
    if !raw.input_bindings.is_empty() && raw.engine_api < 3 {
        return Err(schema("input_bindings 需要 engine_api >= 3".into()));
    }
    let params = validate_params(raw.params).map_err(&schema)?;
    let presentation = validate_payloads(raw.presentation).map_err(&schema)?;
    let data = validate_data_paths(raw.data).map_err(&schema)?;
    if raw.rules.is_some() && (raw.engine_api < 2 || raw.id == "core") {
        return Err(schema(
            "rules 需要 engine_api >= 2，且 core 为保留命名空间".into(),
        ));
    }
    let rules = validate_data_paths(raw.rules.unwrap_or_default()).map_err(&schema)?;
    for path in &rules {
        if !path.starts_with("rules/")
            || path.contains('\\')
            || !matches!(
                Path::new(path).extension().and_then(|s| s.to_str()),
                Some("json" | "jsonc")
            )
        {
            return Err(schema(format!(
                "规则路径必须是 rules/ 内的 .json 或 .jsonc：{path}"
            )));
        }
    }
    let scripts = validate_script_paths(raw.scripts).map_err(&schema)?;

    Ok(PackageManifest {
        id: raw.id,
        version: raw.version,
        engine_api: raw.engine_api,
        load_after: raw.load_after,
        load_after_optional: raw.load_after_optional,
        conflicts: raw.conflicts,
        exclusive_groups: raw.exclusive_groups,
        actions: raw.actions,
        input_bindings: raw.input_bindings,
        params,
        presentation,
        data,
        rules,
        scripts,
    })
}

fn validate_actions(actions: &[String]) -> Result<(), String> {
    let mut action_names = BTreeSet::new();
    for action in actions {
        if action.is_empty()
            || action.len() > ACTION_NAME_MAX_BYTES
            || action.chars().any(char::is_control)
        {
            return Err(format!(
                "动作名 \"{action}\" 非法（必须非空、不超过 {ACTION_NAME_MAX_BYTES} 字节、且不含控制字符）"
            ));
        }
        if !action_names.insert(action.as_str()) {
            return Err(format!("动作名 \"{action}\" 在包内重复"));
        }
    }
    Ok(())
}

fn validate_params(raw: Vec<RawParam>) -> Result<Vec<PackageParam>, String> {
    let mut params: Vec<PackageParam> = Vec::with_capacity(raw.len());
    let mut param_keys = BTreeSet::new();
    for param in raw {
        validate_package_param(&param)?;
        if !param_keys.insert(param.key.clone()) {
            return Err(format!("参数 key \"{}\" 在包内重复", param.key));
        }
        let RawParam {
            key,
            ty,
            default,
            scope,
            group,
            visible_if,
        } = param;
        let ty = match ty {
            RawParamType::Bool => PackageParamType::Bool,
            RawParamType::Int { min, max, step } => PackageParamType::Int { min, max, step },
            RawParamType::Fixed {
                scale,
                min,
                max,
                step,
            } => PackageParamType::Fixed {
                scale,
                min,
                max,
                step,
            },
            RawParamType::Enum { values } => PackageParamType::Enum { values },
        };
        let scope = match scope {
            RawScope::World => PackageParamScope::World,
            RawScope::Debug => PackageParamScope::Debug,
        };
        params.push(PackageParam {
            key,
            ty,
            default,
            scope,
            group,
            visible_if: visible_if.map(|visible| (visible.key, visible.equals)),
        });
    }
    // 允许前向引用；所有参数自身的校验优先于引用检查。
    for param in &params {
        if let Some((key, _)) = &param.visible_if {
            if !param_keys.contains(key) {
                return Err(format!(
                    "参数 \"{}\" 的 visible_if 引用了未声明的 key \"{key}\"",
                    param.key
                ));
            }
        }
    }
    Ok(params)
}

fn validate_payloads(raw: Vec<RawPayload>) -> Result<Vec<PackagePayload>, String> {
    let mut presentation = Vec::with_capacity(raw.len());
    let mut payload_names = BTreeSet::new();
    for payload in raw {
        if payload.name.is_empty() || payload.name.len() > MAX_PACKAGE_NAME_BYTES {
            return Err(format!(
                "表现子种类名 \"{}\" 必须非空且不超过 {MAX_PACKAGE_NAME_BYTES} 字节",
                payload.name
            ));
        }
        if !payload_names.insert(payload.name.clone()) {
            return Err(format!("表现子种类 \"{}\" 在包内重复", payload.name));
        }
        let fields = validate_fields(&payload.name, payload.fields)?;
        presentation.push(PackagePayload {
            name: payload.name,
            fields,
        });
    }
    Ok(presentation)
}

fn validate_fields(payload_name: &str, raw: Vec<RawField>) -> Result<Vec<PackageField>, String> {
    let mut field_keys = BTreeSet::new();
    let mut field_names = BTreeSet::new();
    let mut fields = Vec::with_capacity(raw.len());
    for field in raw {
        if field.name.is_empty() || field.name.len() > MAX_PACKAGE_NAME_BYTES {
            return Err(format!(
                "表现字段名 \"{}\" 必须非空且不超过 {MAX_PACKAGE_NAME_BYTES} 字节",
                field.name
            ));
        }
        if !field_keys.insert(field.key) {
            return Err(format!(
                "表现子种类 \"{}\" 的字段 key {} 重复",
                payload_name, field.key
            ));
        }
        if !field_names.insert(field.name.clone()) {
            return Err(format!(
                "表现子种类 \"{}\" 的字段名 \"{}\" 重复",
                payload_name, field.name
            ));
        }
        let (visibility, required_bits) = match field.visibility {
            RawVisibility::All => (ModFieldVis::All, 0),
            RawVisibility::ServerOnly => (ModFieldVis::ServerOnly, 0),
            RawVisibility::Required => {
                if field.required_bits == 0 {
                    return Err(format!(
                        "表现字段 \"{}\" 是 required，但 required_bits 为 0",
                        field.name
                    ));
                }
                (ModFieldVis::Required, field.required_bits)
            }
        };
        if field.visibility != RawVisibility::Required && field.required_bits != 0 {
            return Err(format!(
                "表现字段 \"{}\" 不是 required，但 required_bits 非 0",
                field.name
            ));
        }
        fields.push(PackageField {
            key: field.key,
            name: field.name,
            visibility,
            required_bits,
        });
    }
    Ok(fields)
}

fn validate_data_paths(paths: Vec<PathBuf>) -> Result<Vec<String>, String> {
    if paths.len() > MAX_DATA_FILES {
        return Err(format!(
            "数据补丁数量 {} 超过上限 {MAX_DATA_FILES}",
            paths.len()
        ));
    }
    let mut data = Vec::with_capacity(paths.len());
    let mut seen_data = BTreeSet::new();
    for path in paths {
        if path.as_os_str().is_empty()
            || path
                .components()
                .any(|component| !matches!(component, Component::Normal(_)))
        {
            return Err(format!(
                "数据补丁路径 \"{}\" 必须是包内相对路径",
                path.display()
            ));
        }
        let text = path.to_string_lossy().to_string();
        if !seen_data.insert(text.clone()) {
            return Err(format!("数据补丁路径 \"{text}\" 重复"));
        }
        data.push(text);
    }
    Ok(data)
}

fn validate_script_paths(paths: Vec<PathBuf>) -> Result<Vec<String>, String> {
    if paths.len() > MAX_SCRIPT_FILES {
        return Err(format!(
            "脚本数量 {} 超过上限 {MAX_SCRIPT_FILES}",
            paths.len()
        ));
    }
    let mut scripts = Vec::with_capacity(paths.len());
    let mut seen_scripts = BTreeSet::new();
    for path in paths {
        if path.as_os_str().is_empty()
            || path
                .components()
                .any(|component| !matches!(component, Component::Normal(_)))
        {
            return Err(format!(
                "脚本路径 \"{}\" 必须是包内相对路径",
                path.display()
            ));
        }
        if path.extension().and_then(|ext| ext.to_str()) != Some("lua") {
            return Err(format!("脚本路径 \"{}\" 必须以 .lua 结尾", path.display()));
        }
        let text = path.to_string_lossy().to_string();
        if !seen_scripts.insert(text.clone()) {
            return Err(format!("脚本路径 \"{text}\" 重复"));
        }
        scripts.push(text);
    }
    Ok(scripts)
}

fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > MAX_PACKAGE_NAME_BYTES {
        return Err(format!("必须非空且不超过 {MAX_PACKAGE_NAME_BYTES} 字节"));
    }
    if !name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
    {
        return Err("只能包含 ASCII 字母、数字、下划线、短横线和点".to_string());
    }
    Ok(())
}

fn validate_name_list(
    values: &[String],
    field: &str,
    schema: &impl Fn(String) -> PackageError,
) -> Result<(), PackageError> {
    let mut seen = BTreeSet::new();
    for value in values {
        validate_name(value).map_err(|what| schema(format!("{field} 里的 \"{value}\" {what}")))?;
        if !seen.insert(value.clone()) {
            return Err(schema(format!("{field} 里的 \"{value}\" 重复")));
        }
    }
    Ok(())
}

fn validate_package_param(param: &RawParam) -> Result<(), String> {
    validate_name(&param.key).map_err(|what| format!("参数 key \"{}\" {what}", param.key))?;
    if param.group.len() > MAX_PACKAGE_NAME_BYTES {
        return Err(format!(
            "参数 \"{}\" 的 group 超过 {MAX_PACKAGE_NAME_BYTES} 字节",
            param.key
        ));
    }
    let value_in_range = |value: i64, min: i64, max: i64| value >= min && value <= max;
    match &param.ty {
        RawParamType::Bool => {
            if param.default != 0 && param.default != 1 {
                return Err(format!("布尔参数 \"{}\" 的默认值必须是 0 或 1", param.key));
            }
        }
        RawParamType::Int { min, max, step } => {
            if min > max {
                return Err(format!("参数 \"{}\" 的 min 大于 max", param.key));
            }
            if *step <= 0 {
                return Err(format!("参数 \"{}\" 的 step 必须大于 0", param.key));
            }
            if !value_in_range(param.default, *min, *max) {
                return Err(format!("参数 \"{}\" 的默认值不在范围内", param.key));
            }
        }
        RawParamType::Fixed {
            scale,
            min,
            max,
            step,
        } => {
            if *scale == 0 {
                return Err(format!("参数 \"{}\" 的 scale 必须大于 0", param.key));
            }
            if min > max {
                return Err(format!("参数 \"{}\" 的 min 大于 max", param.key));
            }
            if *step <= 0 {
                return Err(format!("参数 \"{}\" 的 step 必须大于 0", param.key));
            }
            if !value_in_range(param.default, *min, *max) {
                return Err(format!("参数 \"{}\" 的默认值不在范围内", param.key));
            }
        }
        RawParamType::Enum { values } => {
            if values.is_empty() {
                return Err(format!("枚举参数 \"{}\" 至少需要一个值", param.key));
            }
            if values
                .iter()
                .any(|value| value.is_empty() || value.len() > MAX_PACKAGE_NAME_BYTES)
            {
                return Err(format!(
                    "枚举参数 \"{}\" 的值必须非空且不超过 {MAX_PACKAGE_NAME_BYTES} 字节",
                    param.key
                ));
            }
            if param.default < 0 || param.default as usize >= values.len() {
                return Err(format!("枚举参数 \"{}\" 的默认值下标越界", param.key));
            }
        }
    }
    if let Some(visible) = &param.visible_if {
        validate_name(&visible.key)
            .map_err(|what| format!("参数 \"{}\" 的 visible_if.key {what}", param.key))?;
    }
    Ok(())
}

fn resolve_data_path(dir: &Path, relative: &Path) -> Result<PathBuf, PackageError> {
    let path = dir.join(relative);
    let canonical_dir = std::fs::canonicalize(dir).map_err(|error| {
        PackageError::new(
            dir,
            PackageErrorKind::Io,
            format!("无法解析包目录：{error}"),
        )
    })?;
    let canonical = std::fs::canonicalize(&path).map_err(|error| {
        PackageError::new(
            &path,
            PackageErrorKind::Data,
            format!("数据补丁 {} 不存在：{error}", relative.display()),
        )
    })?;
    if !canonical.starts_with(&canonical_dir) {
        return Err(PackageError::new(
            &path,
            PackageErrorKind::Data,
            format!("数据补丁 {} 指向包目录之外", relative.display()),
        ));
    }
    Ok(path)
}

fn validate_data_patch(path: &Path, text: &str) -> Result<(), PackageError> {
    let value: serde_json::Value = serde_json::from_str(&strip_jsonc(text)).map_err(|error| {
        PackageError::new(
            path,
            PackageErrorKind::Data,
            format!("补丁不是合法 JSONC：{error}"),
        )
    })?;
    let object = value
        .as_object()
        .ok_or_else(|| PackageError::new(path, PackageErrorKind::Data, "补丁顶层必须是对象"))?;
    let table = object
        .get("table")
        .and_then(|value| value.as_str())
        .ok_or_else(|| {
            PackageError::new(path, PackageErrorKind::Data, "补丁缺少字符串字段 table")
        })?;
    if ObjectTableKind::parse(table).is_none() {
        return Err(PackageError::new(
            path,
            PackageErrorKind::Data,
            format!("未知 table \"{table}\""),
        ));
    }
    if !object.get("patch").is_some_and(|value| value.is_array()) {
        return Err(PackageError::new(
            path,
            PackageErrorKind::Data,
            "补丁缺少数组字段 patch",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
