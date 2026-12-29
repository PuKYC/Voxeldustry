//! 世界档插件注册表与 profile 解析。
//!
//! 装配不再是写死的插件清单：每个插件有一个稳定 id、声明它依赖的 id，
//! profile 只给出一组 id；解析器按 cargo feature 的方式自动补齐依赖并按
//! 注册表顺序做确定性拓扑排序，最后逐个调用 `build`。
//!
//! 依赖图必须覆盖代码里的隐式前提（`assert!(app.is_plugin_added::<...>())`、
//! 系统参数需要的资源、`.after(...)` 的目标系统）。注册表本身是唯一来源，
//! 新增插件时同时补 `requires`，不要只在 `add_default_plugins` 里加一行。

use bevy::prelude::*;

use game_engine::identity::StableIdPlugin;
use game_engine::modules::{
    plan_modules, ModulePlanError, ModuleRole, ModuleSpec, SemanticVersion,
};

use super::modules::{install_spatial_plan, AOI_MODULE, SPATIAL_MODULE};

use crate::gameplay::{BlockEditPlugin, CameraPlugin, DeathPlugin, GameplayPlugin, MovementPlugin};
use crate::input::GameInputPlugin;
use crate::prediction::PredictionPlugin;
use crate::presentation::voxel_mesh::VoxelMeshRefreshPlugin;
use crate::presentation::{register_synced_components, PresentationPlugin};
use crate::voxel::terrain::{TerrainMode, TerrainPlugin};
use crate::voxel::GameVoxelPlugin;
use crate::world::WorldPlugin;

/// 一个可装配插件的构造器条目。
///
/// `id` 是 profile 里的稳定名字；`requires` 是硬依赖（自动补齐）；
/// `default_on` 决定它是否进入默认 profile；`build` 就是原来
/// `add_default_plugins` 里对应的那几行 `add_plugins`。
///
/// `build` 可以保留运行期条件（例如 streaming 只在 `TerrainMode::Streaming`
/// 时真正装管线）；解析器只负责依赖顺序，不替插件判断是否该装配。
#[derive(Debug, Clone, Copy)]
pub struct PluginEntry {
    pub id: &'static str,
    pub requires: &'static [&'static str],
    pub conflicts: &'static [&'static str],
    pub contract_version: u32,
    pub version: SemanticVersion,
    pub available: bool,
    pub roles: &'static [ModuleRole],
    pub default_on: bool,
    pub build: fn(&mut App),
}

const HOST_CONTRACT_VERSION: u32 = 1;
const HOST_MODULE_VERSION: SemanticVersion = SemanticVersion::new(1, 0, 0);
const NO_CONFLICTS: &[&str] = &[];
const ALL_ROLES: &[ModuleRole] = &[
    ModuleRole::Authority,
    ModuleRole::Replica,
    ModuleRole::ReadOnly,
];
const PLAY_ROLES: &[ModuleRole] = &[ModuleRole::Authority, ModuleRole::Replica];

impl PluginEntry {
    const fn host(
        id: &'static str,
        requires: &'static [&'static str],
        default_on: bool,
        roles: &'static [ModuleRole],
        build: fn(&mut App),
    ) -> Self {
        Self {
            id,
            requires,
            conflicts: NO_CONFLICTS,
            contract_version: HOST_CONTRACT_VERSION,
            version: HOST_MODULE_VERSION,
            available: true,
            roles,
            default_on,
            build,
        }
    }
}

impl ModuleSpec for PluginEntry {
    fn id(&self) -> &'static str {
        self.id
    }

    fn contract_version(&self) -> u32 {
        self.contract_version
    }

    fn version(&self) -> SemanticVersion {
        self.version
    }

    fn requires(&self) -> &'static [&'static str] {
        self.requires
    }

    fn conflicts(&self) -> &'static [&'static str] {
        self.conflicts
    }

    fn available(&self) -> bool {
        self.available
    }

    fn roles(&self) -> &'static [ModuleRole] {
        self.roles
    }
}

/// 本次装配实际装上的插件 id，按装配顺序保存。
///
/// 这是注册表与存档之间唯一的桥：存档写入时把它冻结进 `world.meta`，读档时
/// 逐项比对——顺序也是数据，重算会把「注册表变了」降级成静默漂移。
///
/// 直接搭 `App` 的单测没有这个资源：存档侧按空清单落盘，读档侧按空清单放行。
#[derive(Resource, Clone, Debug, PartialEq, Eq, Default)]
pub struct ActivePlugins(Vec<&'static str>);

impl ActivePlugins {
    /// 按装配顺序记录插件 id。
    #[must_use]
    pub fn new(ids: Vec<&'static str>) -> Self {
        Self(ids)
    }

    /// 装配顺序（不是字典序）。
    #[must_use]
    pub fn ids(&self) -> &[&'static str] {
        &self.0
    }
}

const NO_REQUIRES: &[&str] = &[];
const REQUIRES_SPATIAL: &[&str] = &["spatial"];
const REQUIRES_GAMEPLAY: &[&str] = &["gameplay"];
const REQUIRES_BLOCK_EDIT: &[&str] = &["world", "game_voxel", "camera", "gameplay"];
const REQUIRES_GAME_VOXEL_STABLE_ID: &[&str] = &["game_voxel", "stable_id"];
const REQUIRES_STREAMING: &[&str] = &["game_voxel", "terrain", "stable_id", "world"];
const REQUIRES_GAME_VOXEL: &[&str] = &["game_voxel"];
const REQUIRES_PRESENTATION_INPUT: &[&str] = &["presentation", "input"];
const REQUIRES_PRESENTATION: &[&str] = &["presentation"];

/// 全部可装配插件，顺序即同层拓扑排序的 tie-break。
///
/// 顺序刻意保留旧 `add_default_plugins` 的装配次序；解析器只会在依赖允许
/// 的范围内重排，因此同一 profile 每次得到完全相同的插件序列。
pub static PLUGIN_REGISTRY: &[PluginEntry] = &[
    PluginEntry::host("input", NO_REQUIRES, true, ALL_ROLES, build_input),
    PluginEntry::host(
        "presentation",
        NO_REQUIRES,
        true,
        ALL_ROLES,
        build_presentation,
    ),
    PluginEntry::host("stable_id", NO_REQUIRES, true, ALL_ROLES, build_stable_id),
    PluginEntry::host("spatial", NO_REQUIRES, true, ALL_ROLES, build_spatial),
    PluginEntry::host("aoi", REQUIRES_SPATIAL, true, ALL_ROLES, build_aoi),
    PluginEntry::host("gameplay", NO_REQUIRES, true, PLAY_ROLES, build_gameplay),
    PluginEntry::host(
        "movement",
        REQUIRES_GAMEPLAY,
        true,
        PLAY_ROLES,
        build_movement,
    ),
    PluginEntry::host("death", REQUIRES_GAMEPLAY, true, PLAY_ROLES, build_death),
    PluginEntry::host("camera", REQUIRES_GAMEPLAY, true, PLAY_ROLES, build_camera),
    PluginEntry::host(
        "block_edit",
        REQUIRES_BLOCK_EDIT,
        true,
        PLAY_ROLES,
        build_block_edit,
    ),
    PluginEntry::host("world", NO_REQUIRES, true, ALL_ROLES, build_world),
    PluginEntry::host("game_voxel", NO_REQUIRES, true, ALL_ROLES, build_game_voxel),
    PluginEntry::host(
        "terrain",
        REQUIRES_GAME_VOXEL_STABLE_ID,
        true,
        ALL_ROLES,
        build_terrain,
    ),
    PluginEntry::host(
        "streaming",
        REQUIRES_STREAMING,
        true,
        ALL_ROLES,
        build_streaming,
    ),
    PluginEntry::host(
        "voxel_mesh_refresh",
        REQUIRES_GAME_VOXEL,
        true,
        ALL_ROLES,
        build_voxel_mesh_refresh,
    ),
    PluginEntry::host(
        "prediction",
        REQUIRES_PRESENTATION_INPUT,
        true,
        PLAY_ROLES,
        build_prediction,
    ),
    #[cfg(feature = "scripting")]
    PluginEntry::host("scripting", NO_REQUIRES, false, ALL_ROLES, build_scripting),
    PluginEntry::host(
        "sync_register",
        REQUIRES_PRESENTATION,
        true,
        ALL_ROLES,
        build_sync_register,
    ),
];

// ── 构造器：函数体就是旧 add_default_plugins 里的对应行 ─────────────────────

fn build_input(app: &mut App) {
    app.add_plugins(GameInputPlugin);
}

fn build_presentation(app: &mut App) {
    app.add_plugins(PresentationPlugin);
}

#[cfg(feature = "scripting")]
fn build_scripting(app: &mut App) {
    app.add_plugins(crate::scripting::ScriptingPlugin);
}

fn build_stable_id(app: &mut App) {
    app.add_plugins(StableIdPlugin);
}

fn build_spatial(app: &mut App) {
    // 空间/AOI 一律用世界位置（GlobalTransform），逻辑位置写在 Transform 上。
    let role = super::modules::module_role_from_app(app);
    install_spatial_plan(app, &[SPATIAL_MODULE], Some(role))
        .expect("内置 Spatial 二级模块计划必须可解析");
}

fn build_aoi(app: &mut App) {
    let role = super::modules::module_role_from_app(app);
    install_spatial_plan(app, &[AOI_MODULE], Some(role)).expect("内置 AOI 二级模块计划必须可解析");
}

fn build_gameplay(app: &mut App) {
    app.add_plugins(GameplayPlugin);
}

fn build_movement(app: &mut App) {
    app.add_plugins(MovementPlugin);
}

fn build_death(app: &mut App) {
    app.add_plugins(DeathPlugin);
}

fn build_camera(app: &mut App) {
    app.add_plugins(CameraPlugin);
}

fn build_block_edit(app: &mut App) {
    app.add_plugins(BlockEditPlugin);
}

fn build_world(app: &mut App) {
    app.add_plugins(WorldPlugin);
}

fn build_game_voxel(app: &mut App) {
    app.add_plugins(GameVoxelPlugin);
}

fn build_terrain(app: &mut App) {
    app.add_plugins(TerrainPlugin);
}

fn build_streaming(app: &mut App) {
    // 只有装配方显式选了 TerrainMode::Streaming 才接整条管线；Eager 下
    // 这个 profile 条目仍在序列里，但函数体不装任何插件（旧行为零变化）。
    if app.world().get_resource::<TerrainMode>().copied() == Some(TerrainMode::Streaming) {
        app.add_plugins(crate::world::StreamingWorldPlugin);
    }
}

fn build_voxel_mesh_refresh(app: &mut App) {
    app.add_plugins(VoxelMeshRefreshPlugin);
}

fn build_prediction(app: &mut App) {
    app.add_plugins(PredictionPlugin);
}

fn build_sync_register(app: &mut App) {
    register_synced_components(app);
}

/// profile / 插件依赖解析错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileError {
    /// profile 选了注册表里没有的 id。
    UnknownPlugin { id: String },
    /// 某个插件的 `requires` 指向注册表里不存在的 id。
    MissingDependency { plugin: String, dependency: String },
    /// 依赖图有环；`chain` 形如 `a -> b -> a`。
    Cycle { chain: String },
    /// 选中集合内存在两个互相冲突的插件。
    Conflict { plugin: String, conflict: String },
    /// 选中或其依赖的插件在本次构建中不可用。
    Unavailable { plugin: String },
    /// 插件不允许在当前运行角色下装配。
    RoleRejected { plugin: String, role: ModuleRole },
}

impl ProfileError {
    /// 稳定错误码，供 Godot 侧按 code 分支处理（文案可改，code 不可改）。
    pub fn code(&self) -> &'static str {
        match self {
            ProfileError::UnknownPlugin { .. } => "profile.unknown_plugin",
            ProfileError::MissingDependency { .. } => "profile.missing_dependency",
            ProfileError::Cycle { .. } => "profile.cycle",
            ProfileError::Conflict { .. } => "profile.conflict",
            ProfileError::Unavailable { .. } => "profile.unavailable",
            ProfileError::RoleRejected { .. } => "profile.role_rejected",
        }
    }
}

impl From<ModulePlanError> for ProfileError {
    fn from(error: ModulePlanError) -> Self {
        match error {
            ModulePlanError::Unknown { id } => Self::UnknownPlugin { id },
            ModulePlanError::MissingDependency { module, dependency } => Self::MissingDependency {
                plugin: module,
                dependency,
            },
            ModulePlanError::Cycle { chain } => Self::Cycle { chain },
            ModulePlanError::Conflict {
                module,
                conflicts_with,
            } => Self::Conflict {
                plugin: module,
                conflict: conflicts_with,
            },
            ModulePlanError::Unavailable { module } => Self::Unavailable { plugin: module },
            ModulePlanError::RoleDenied { module, role } => Self::RoleRejected {
                plugin: module,
                role,
            },
        }
    }
}

impl std::fmt::Display for ProfileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProfileError::UnknownPlugin { id } => {
                write!(f, "插件 id {id} 不在插件注册表里")
            }
            ProfileError::MissingDependency { plugin, dependency } => {
                write!(f, "插件 {plugin} 依赖 {dependency}，但注册表里没有这个 id")
            }
            ProfileError::Cycle { chain } => {
                write!(f, "插件依赖存在环：{chain}")
            }
            ProfileError::Conflict { plugin, conflict } => {
                write!(f, "插件 {plugin} 与 {conflict} 冲突")
            }
            ProfileError::Unavailable { plugin } => {
                write!(f, "插件 {plugin} 在当前构建中不可用")
            }
            ProfileError::RoleRejected { plugin, role } => {
                write!(f, "插件 {plugin} 不允许在 {} 角色下装配", role.as_str())
            }
        }
    }
}

impl std::error::Error for ProfileError {}

/// 解析默认 profile：所有 `default_on` 且可用的 id，按注册表顺序。
pub fn default_plugin_selection() -> Vec<&'static str> {
    PLUGIN_REGISTRY
        .iter()
        .filter(|entry| entry.default_on && entry.available)
        .map(|entry| entry.id)
        .collect()
}

/// 只读查看 profile：默认 profile 去掉会推进玩法状态、产生副作用的插件。
///
/// 只读会话冻结输入与模拟时钟（[crate::input::ReadOnlySession]），但
/// `FixedUpdate` 仍会跑；剔除 gameplay / movement / death / camera / block_edit /
/// prediction 后，世界里不会再有 AI、移动、死亡结算或方块编辑，剩下地形、
/// 流式、表现链负责把存档画出来。
///
/// 依赖不在这里补：调用方把结果交给 [resolve_plugins]，requires 自动补齐。
pub fn readonly_plugin_selection() -> Vec<&'static str> {
    PLUGIN_REGISTRY
        .iter()
        .filter(|entry| {
            entry.default_on && entry.available && entry.roles.contains(&ModuleRole::ReadOnly)
        })
        .map(|entry| entry.id)
        .collect()
}

/// 只读 profile 相对默认 profile 主动剔除的插件。
///
/// 差异面板据此忽略「只读本来就不装」的插件：存档里有 `gameplay`、只读会话里没有，
/// 不是身份漂移，而是只读的刻意裁剪。
pub fn readonly_excluded_plugins() -> &'static [&'static str] {
    const EXCLUDED: [&str; 6] = [
        "gameplay",
        "movement",
        "death",
        "camera",
        "block_edit",
        "prediction",
    ];
    &EXCLUDED
}

/// 把外部（存档/配置/UI）传来的插件 id 解析成注册表内的静态 id。
///
/// 未知 id 返回 [ProfileError::UnknownPlugin]；只做 id 归一，依赖补齐与排序
/// 交给 [`resolve_plugins`]。重复 id 原样保留（解析器本来就幂等去重）。
pub fn intern_plugin_selection(ids: &[String]) -> Result<Vec<&'static str>, ProfileError> {
    // 注册表只有 17 项，线性查够用：不为它引入 HashMap / 懒加载。
    let mut selection = Vec::with_capacity(ids.len());
    for id in ids {
        let entry = PLUGIN_REGISTRY
            .iter()
            .find(|entry| entry.id == id.as_str())
            .ok_or_else(|| ProfileError::UnknownPlugin { id: id.clone() })?;
        selection.push(entry.id);
    }
    Ok(selection)
}

/// 按 profile 的 id 列表解析出要装配的插件，依赖自动补齐并拓扑排序。
///
/// 约束：
/// - 未知 id 报 [ProfileError::UnknownPlugin]；
/// - `requires` 指向注册表外报 [ProfileError::MissingDependency]；
/// - 有环报 [ProfileError::Cycle]（`chain` 给出闭环）；
/// - 冲突、不可用或角色不允许分别报 [ProfileError::Conflict] /
///   [ProfileError::Unavailable] / [ProfileError::RoleRejected]；
/// - 同一层（当前入度为 0）按 [PLUGIN_REGISTRY] 顺序取，结果确定；
/// - profile 里重复写同一个 id 只装一次；未选中的模块不进入计划。
pub fn resolve_plugins(selection: &[&str]) -> Result<Vec<&'static PluginEntry>, ProfileError> {
    resolve_with(PLUGIN_REGISTRY, selection)
}

/// 按指定运行角色解析 profile。
///
/// 角色限制由 [`plan_modules`] 沿显式选择与自动补齐的依赖闭包统一校验：
/// 显式选中或间接依赖不允许的插件都返回 [ProfileError::RoleRejected]。
pub fn resolve_plugins_for_role(
    selection: &[&str],
    role: ModuleRole,
) -> Result<Vec<&'static PluginEntry>, ProfileError> {
    resolve_with_role(PLUGIN_REGISTRY, selection, Some(role))
}

/// 可注入注册表的解析核心（测试用小型表覆盖环 / 缺依赖 / 冲突 / 角色等）。
fn resolve_with<'a>(
    reg: &'a [PluginEntry],
    selection: &[&str],
) -> Result<Vec<&'a PluginEntry>, ProfileError> {
    resolve_with_role(reg, selection, None)
}

fn resolve_with_role<'a>(
    reg: &'a [PluginEntry],
    selection: &[&str],
    role: Option<ModuleRole>,
) -> Result<Vec<&'a PluginEntry>, ProfileError> {
    plan_modules(reg, selection, role).map_err(ProfileError::from)
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use super::*;

    fn noop(_: &mut App) {}

    const fn entry(
        id: &'static str,
        requires: &'static [&'static str],
        default_on: bool,
    ) -> PluginEntry {
        PluginEntry::host(id, requires, default_on, ALL_ROLES, noop)
    }

    const TEST_NONE: &[&str] = &[];
    const TEST_A: &[&str] = &["a"];
    const TEST_B: &[&str] = &["b"];
    const TEST_GHOST: &[&str] = &["ghost"];

    const fn test_conflict_entry(
        id: &'static str,
        requires: &'static [&'static str],
        conflicts: &'static [&'static str],
        default_on: bool,
    ) -> PluginEntry {
        let mut entry = entry(id, requires, default_on);
        entry.conflicts = conflicts;
        entry
    }

    const fn test_unavailable_entry(id: &'static str) -> PluginEntry {
        let mut entry = entry(id, TEST_NONE, true);
        entry.available = false;
        entry
    }

    const fn test_role_entry(id: &'static str, roles: &'static [ModuleRole]) -> PluginEntry {
        let mut entry = entry(id, TEST_NONE, true);
        entry.roles = roles;
        entry
    }

    static TEST_CYCLE: &[PluginEntry] = &[entry("a", TEST_B, true), entry("b", TEST_A, true)];

    static TEST_MISSING: &[PluginEntry] = &[entry("a", TEST_GHOST, false)];

    static TEST_ORDER: &[PluginEntry] = &[
        entry("a", TEST_NONE, true),
        entry("b", TEST_A, true),
        entry("c", TEST_A, true),
        entry("d", TEST_B, false),
    ];

    #[test]
    fn registry_ids_are_unique() {
        let mut ids = HashSet::new();
        for entry in PLUGIN_REGISTRY {
            assert!(ids.insert(entry.id), "插件 id 重复：{}", entry.id);
        }
    }

    #[test]
    fn registry_requires_point_to_known_ids() {
        let ids: HashSet<&str> = PLUGIN_REGISTRY.iter().map(|entry| entry.id).collect();
        for entry in PLUGIN_REGISTRY {
            for dependency in entry.requires {
                assert!(
                    ids.contains(dependency),
                    "插件 {} 的 requires 指向不存在的 id：{dependency}",
                    entry.id
                );
            }
        }
    }

    #[test]
    fn plugin_does_not_require_itself() {
        for entry in PLUGIN_REGISTRY {
            assert!(
                !entry.requires.contains(&entry.id),
                "插件 {} 不能依赖自己",
                entry.id
            );
        }
    }

    #[test]
    fn default_selection_is_all_default_on_entries_in_registry_order() {
        let expected: Vec<&str> = PLUGIN_REGISTRY
            .iter()
            .filter(|entry| entry.default_on && entry.available)
            .map(|entry| entry.id)
            .collect();
        assert_eq!(default_plugin_selection(), expected);
    }

    #[test]
    fn readonly_selection_drops_play_simulation_plugins() {
        let readonly = readonly_plugin_selection();
        for excluded in [
            "gameplay",
            "movement",
            "death",
            "camera",
            "block_edit",
            "prediction",
        ] {
            assert!(
                !readonly.contains(&excluded),
                "只读 profile 不应装 {excluded}"
            );
        }
        for kept in ["input", "presentation", "terrain", "streaming", "world"] {
            assert!(readonly.contains(&kept), "只读 profile 必须保留 {kept}");
        }
        // 依赖由解析器补齐；只读 profile 本身也必须可解析。
        resolve_plugins(&readonly).expect("只读 profile 必须可解析");
    }

    #[cfg(feature = "scripting")]
    #[test]
    fn scripting_entry_is_opt_in() {
        assert!(
            !default_plugin_selection().contains(&"scripting"),
            "脚本层不能默认装配"
        );
        let resolved = resolve_plugins(&["scripting"]).expect("显式选择应可解析");
        let ids: Vec<_> = resolved.iter().map(|entry| entry.id).collect();
        assert_eq!(ids, vec!["scripting"]);
    }

    #[test]
    fn default_selection_resolves_and_satisfies_dependencies() {
        let resolved =
            resolve_plugins(&default_plugin_selection()).expect("默认 profile 必须可解析");
        assert_eq!(resolved.len(), default_plugin_selection().len());

        let position: HashMap<&str, usize> = resolved
            .iter()
            .enumerate()
            .map(|(i, entry)| (entry.id, i))
            .collect();
        for (i, entry) in resolved.iter().enumerate() {
            for dependency in entry.requires {
                let dependency_position = position
                    .get(dependency)
                    .unwrap_or_else(|| panic!("依赖 {dependency} 未进入解析结果"));
                assert!(
                    *dependency_position < i,
                    "插件 {} 排在其依赖 {dependency} 之前",
                    entry.id
                );
            }
        }
    }

    #[test]
    fn unknown_plugin_is_rejected() {
        assert_eq!(
            resolve_with(TEST_ORDER, &["does_not_exist"]).unwrap_err(),
            ProfileError::UnknownPlugin {
                id: "does_not_exist".to_string()
            }
        );
    }

    #[test]
    fn missing_dependency_is_rejected() {
        assert_eq!(
            resolve_with(TEST_MISSING, &["a"]).unwrap_err(),
            ProfileError::MissingDependency {
                plugin: "a".to_string(),
                dependency: "ghost".to_string()
            }
        );
    }

    #[test]
    fn cycle_is_rejected_with_closed_chain() {
        assert_eq!(
            resolve_with(TEST_CYCLE, &["a"]).unwrap_err(),
            ProfileError::Cycle {
                chain: "a -> b -> a".to_string()
            }
        );
    }

    #[test]
    fn duplicate_selection_is_deduplicated() {
        let resolved = resolve_with(TEST_ORDER, &["a", "a", "b"]).expect("重复选择必须可解析");
        let ids: Vec<&str> = resolved.iter().map(|entry| entry.id).collect();
        assert_eq!(ids, vec!["a", "b"]);
    }

    #[test]
    fn requires_are_added_automatically() {
        let resolved = resolve_with(TEST_ORDER, &["c"]).expect("依赖必须自动补齐");
        let ids: Vec<&str> = resolved.iter().map(|entry| entry.id).collect();
        assert_eq!(ids, vec!["a", "c"]);
    }

    #[test]
    fn ready_plugins_use_registry_position_not_lexical_id() {
        let reg = [
            entry("z", TEST_NONE, true),
            entry("a", &["b", "b"], true),
            entry("b", TEST_NONE, true),
        ];
        let order = resolve_with(&reg, &["a", "z"]).unwrap();
        assert_eq!(
            order.iter().map(|p| p.id).collect::<Vec<_>>(),
            ["z", "b", "a"]
        );
    }

    #[test]
    fn same_layer_keeps_registry_order() {
        // 选择顺序反过来也不影响结果：a 先就绪，b/c 同层按注册表顺序。
        let resolved = resolve_with(TEST_ORDER, &["c", "b", "a"]).expect("依赖必须自动补齐");
        let ids: Vec<&str> = resolved.iter().map(|entry| entry.id).collect();
        assert_eq!(ids, vec!["a", "b", "c"]);
    }

    #[test]
    fn default_profile_order_is_frozen() {
        let resolved =
            resolve_plugins(&default_plugin_selection()).expect("默认 profile 必须可解析");
        let ids: Vec<&str> = resolved.iter().map(|entry| entry.id).collect();
        assert_eq!(
            ids,
            vec![
                "input",
                "presentation",
                "stable_id",
                "spatial",
                "aoi",
                "gameplay",
                "movement",
                "death",
                "camera",
                "world",
                "game_voxel",
                "block_edit",
                "terrain",
                "streaming",
                "voxel_mesh_refresh",
                "prediction",
                "sync_register",
            ]
        );
    }

    #[test]
    fn readonly_role_matches_registry_and_real_readonly_profile_resolves() {
        let excluded: HashSet<&str> = readonly_excluded_plugins().iter().copied().collect();
        for entry in PLUGIN_REGISTRY.iter().filter(|entry| entry.default_on) {
            assert_eq!(
                !entry.roles.contains(&ModuleRole::ReadOnly),
                excluded.contains(entry.id),
                "只读角色与 excluded 清单不一致：{}",
                entry.id
            );
        }
        let selection = readonly_plugin_selection();
        let resolved = resolve_plugins_for_role(&selection, ModuleRole::ReadOnly)
            .expect("真实只读 profile 必须能按只读角色解析");
        let ids: Vec<&str> = resolved.iter().map(|entry| entry.id).collect();
        assert_eq!(ids, selection);
    }

    #[test]
    fn role_rejection_is_rejected_with_stable_code() {
        assert_eq!(
            resolve_plugins_for_role(&["gameplay"], ModuleRole::ReadOnly).unwrap_err(),
            ProfileError::RoleRejected {
                plugin: "gameplay".to_string(),
                role: ModuleRole::ReadOnly,
            }
        );
        assert_eq!(
            resolve_plugins_for_role(&["gameplay"], ModuleRole::ReadOnly)
                .unwrap_err()
                .code(),
            "profile.role_rejected"
        );
    }

    #[test]
    fn role_rejection_covers_indirect_dependencies() {
        let reg = [
            entry("outer", &["restricted"], true),
            test_role_entry("restricted", &[ModuleRole::Authority]),
        ];
        let error = resolve_with_role(&reg, &["outer"], Some(ModuleRole::ReadOnly)).unwrap_err();
        assert_eq!(
            error,
            ProfileError::RoleRejected {
                plugin: "restricted".to_string(),
                role: ModuleRole::ReadOnly,
            }
        );
        assert_eq!(error.code(), "profile.role_rejected");
    }

    #[test]
    fn conflict_is_rejected_with_stable_code() {
        let reg = [
            test_conflict_entry("a", TEST_NONE, TEST_B, true),
            entry("b", TEST_NONE, true),
            entry("c", TEST_NONE, true),
        ];
        let resolved = resolve_with(&reg, &["a"]).expect("未选中冲突方时不应报冲突");
        assert_eq!(
            resolved.iter().map(|entry| entry.id).collect::<Vec<_>>(),
            ["a"]
        );
        let error = resolve_with(&reg, &["a", "b"]).unwrap_err();
        assert_eq!(
            error,
            ProfileError::Conflict {
                plugin: "a".to_string(),
                conflict: "b".to_string(),
            }
        );
        assert_eq!(error.code(), "profile.conflict");
    }

    #[test]
    fn unavailable_module_is_rejected_and_unselected_is_not_installed() {
        let reg = [
            test_unavailable_entry("off"),
            entry("ok", TEST_NONE, true),
            test_role_entry("restricted", &[ModuleRole::Authority]),
        ];
        let error = resolve_with(&reg, &["off"]).unwrap_err();
        assert_eq!(
            error,
            ProfileError::Unavailable {
                plugin: "off".to_string(),
            }
        );
        assert_eq!(error.code(), "profile.unavailable");
        let resolved = resolve_with(&reg, &["ok"]).expect("未选中的不可用模块不应影响计划");
        assert_eq!(
            resolved.iter().map(|entry| entry.id).collect::<Vec<_>>(),
            ["ok"]
        );
        assert_eq!(
            resolve_with(&reg, &["restricted"]).unwrap().len(),
            1,
            "未指定角色时保留不按角色过滤的旧行为"
        );
        assert_eq!(
            resolve_with_role(&reg, &["restricted"], Some(ModuleRole::ReadOnly)).unwrap_err(),
            ProfileError::RoleRejected {
                plugin: "restricted".to_string(),
                role: ModuleRole::ReadOnly,
            }
        );
        let only_world = resolve_plugins(&["world"]).expect("真实最小 profile 必须可解析");
        assert_eq!(
            only_world.iter().map(|entry| entry.id).collect::<Vec<_>>(),
            ["world"]
        );
    }

    #[cfg(not(feature = "scripting"))]
    #[test]
    fn disabled_scripting_feature_stays_unknown() {
        assert!(PLUGIN_REGISTRY.iter().all(|entry| entry.id != "scripting"));
        let error = resolve_plugins(&["scripting"]).unwrap_err();
        assert_eq!(
            error,
            ProfileError::UnknownPlugin {
                id: "scripting".to_string(),
            }
        );
        assert_eq!(error.code(), "profile.unknown_plugin");
    }

    fn install_profile(selection: &[&str], role: Option<ModuleRole>) -> App {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        let mut builder = crate::app::CoreGameBuilder::default().profile(selection);
        if let Some(role) = role {
            builder = builder.role(role);
        }
        builder
            .prepare()
            .expect("测试 profile 必须可准备")
            .install(&mut app);
        app
    }

    #[test]
    fn aoi_profile_installs_spatial_dependency_through_host_plan() {
        type Spatial =
            game_engine::spatial::SpatialPlugin<GlobalTransform, game_engine::spatial::Size>;
        for role in [
            ModuleRole::Authority,
            ModuleRole::Replica,
            ModuleRole::ReadOnly,
        ] {
            let app = install_profile(&["aoi"], Some(role));
            assert!(
                app.is_plugin_added::<Spatial>(),
                "aoi 必须自动补齐空间索引模块：{role:?}"
            );
            assert!(
                app.is_plugin_added::<game_engine::aoi::AoIPlugin<GlobalTransform>>(),
                "aoi 模块必须安装既有 AOI 插件：{role:?}"
            );
            assert!(app
                .world()
                .contains_resource::<game_engine::spatial::SpatialIndex>());
            assert!(app
                .world()
                .contains_resource::<game_engine::spatial::SpatialChanges>());
            assert!(app
                .world()
                .contains_resource::<game_engine::aoi::AoIManager>());
        }
    }

    #[test]
    fn profile_without_spatial_installs_no_spatial_or_aoi_state() {
        type Spatial =
            game_engine::spatial::SpatialPlugin<GlobalTransform, game_engine::spatial::Size>;
        let app = install_profile(&["world"], None);
        assert!(!app.is_plugin_added::<Spatial>());
        assert!(!app.is_plugin_added::<game_engine::aoi::AoIPlugin<GlobalTransform>>());
        assert!(app
            .world()
            .get_resource::<game_engine::spatial::SpatialIndex>()
            .is_none());
        assert!(app
            .world()
            .get_resource::<game_engine::spatial::SpatialChanges>()
            .is_none());
        assert!(app
            .world()
            .get_resource::<game_engine::aoi::AoIManager>()
            .is_none());
    }

    #[cfg(feature = "net")]
    #[test]
    fn core_aoi_profile_keeps_network_bridge_isolated() {
        let app = install_profile(&["aoi"], None);
        assert!(app.is_plugin_added::<game_engine::aoi::AoIPlugin<GlobalTransform>>());
        assert!(!app.is_plugin_added::<game_engine::net::AoiReplicationBridgePlugin>());
    }
}
