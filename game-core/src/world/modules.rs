//! 宿主内二级模块计划。
//!
//! 与 [`super::profile`] 的公开插件注册表分离：这里的条目只描述旧插件内部
//! 拆分出来的能力单元，用同一套 [`ModuleSpec`] / [`plan_modules`] 校验
//! 可用性、依赖、冲突与角色，再由 [`install_host_modules`] 真正执行安装。
//! 二级模块 id 不进入 [`super::ActivePlugins`] 或存档身份，外部 profile 名称、
//! 默认装配顺序与直接构造旧插件的行为保持不变。

use bevy::prelude::{App, GlobalTransform, World};
use game_engine::aoi::AoIPlugin;
use game_engine::modules::{
    plan_modules, ModulePlanError, ModuleRole, ModuleSpec, SemanticVersion,
};
use game_engine::spatial::{Size, SpatialPlugin};

use crate::input::ReadOnlySession;
use crate::rules::SimulationRole;

pub(crate) const HOST_MODULE_CONTRACT_VERSION: u32 = 1;
pub(crate) const HOST_MODULE_VERSION: SemanticVersion = SemanticVersion::new(1, 0, 0);
pub(crate) const NO_DEPENDENCIES: &[&str] = &[];
pub(crate) const NO_CONFLICTS: &[&str] = &[];
pub(crate) const ALL_HOST_ROLES: &[ModuleRole] = &[
    ModuleRole::Authority,
    ModuleRole::Replica,
    ModuleRole::ReadOnly,
];

/// 一个可规划、可安装的宿主二级模块条目。
#[derive(Debug, Clone, Copy)]
pub struct HostModule {
    pub id: &'static str,
    pub requires: &'static [&'static str],
    pub conflicts: &'static [&'static str],
    pub contract_version: u32,
    pub version: SemanticVersion,
    pub available: bool,
    pub roles: &'static [ModuleRole],
    pub install: fn(&mut App),
}

impl HostModule {
    pub const fn new(
        id: &'static str,
        requires: &'static [&'static str],
        available: bool,
        roles: &'static [ModuleRole],
        install: fn(&mut App),
    ) -> Self {
        Self {
            id,
            requires,
            conflicts: NO_CONFLICTS,
            contract_version: HOST_MODULE_CONTRACT_VERSION,
            version: HOST_MODULE_VERSION,
            available,
            roles,
            install,
        }
    }
}

impl ModuleSpec for HostModule {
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

pub(crate) fn plan_host_modules<'a>(
    registry: &'a [HostModule],
    selection: &[&str],
    role: Option<ModuleRole>,
) -> Result<Vec<&'a HostModule>, ModulePlanError> {
    plan_modules(registry, selection, role)
}

/// 先完整规划再逐个执行安装；规划失败时不会留下半装配状态。
pub(crate) fn install_host_modules(
    app: &mut App,
    registry: &[HostModule],
    selection: &[&str],
    role: Option<ModuleRole>,
) -> Result<Vec<&'static str>, ModulePlanError> {
    let plan = plan_host_modules(registry, selection, role)?;
    let ids: Vec<&'static str> = plan.iter().map(|module| module.id).collect();
    for module in plan {
        (module.install)(app);
    }
    Ok(ids)
}

/// 由运行时只读标记与规则模拟角色推导二级模块计划角色。
///
/// `ReadOnlySession` 优先于 `SimulationRole`；`ClientReplica` 映射为
/// `ModuleRole::Replica`；缺失或权威角色统一映射为 `Authority`。
pub(crate) fn module_role(read_only: bool, simulation: Option<SimulationRole>) -> ModuleRole {
    if read_only || simulation == Some(SimulationRole::ReadOnly) {
        ModuleRole::ReadOnly
    } else if simulation == Some(SimulationRole::ClientReplica) {
        ModuleRole::Replica
    } else {
        ModuleRole::Authority
    }
}

pub(crate) fn module_role_from_world(world: &World) -> ModuleRole {
    module_role(
        world.contains_resource::<ReadOnlySession>(),
        world.get_resource::<SimulationRole>().copied(),
    )
}

pub(crate) fn module_role_from_app(app: &App) -> ModuleRole {
    module_role_from_world(app.world())
}

/// 从注册表按 `candidates` 给定顺序挑选当前 cfg 可用的模块 id。
#[cfg(test)]
pub(crate) fn available_selection(
    registry: &[HostModule],
    candidates: &[&'static str],
) -> Vec<&'static str> {
    candidates
        .iter()
        .copied()
        .filter(|id| {
            registry
                .iter()
                .any(|module| module.id == *id && module.available)
        })
        .collect()
}

/// 按角色裁剪候选模块：仅保留当前 cfg 可用且声明允许该角色的条目。
///
/// 真正的依赖、缺失依赖与角色校验仍由 [`plan_host_modules`] 统一执行；
/// 这里避免把当前角色明确禁止的模块作为显式选择交给规划器。
pub(crate) fn role_available_selection(
    registry: &[HostModule],
    candidates: &[&'static str],
    role: ModuleRole,
) -> Vec<&'static str> {
    registry
        .iter()
        .filter(|module| {
            module.available && module.roles.contains(&role) && candidates.contains(&module.id)
        })
        .map(|module| module.id)
        .collect()
}

/// 注册表中所有当前可用的模块 id，按注册表顺序。
pub(crate) fn available_module_ids(registry: &[HostModule]) -> Vec<&'static str> {
    registry
        .iter()
        .filter(|module| module.available)
        .map(|module| module.id)
        .collect()
}

pub(crate) const SPATIAL_MODULE: &str = "spatial";
pub(crate) const AOI_MODULE: &str = "aoi";
const AOI_REQUIRES: &[&str] = &[SPATIAL_MODULE];

/// 空间索引与 AOI 的宿主二级模块计划。
///
/// 默认 `spatial` / `aoi` profile 条目经此安装，保持旧插件与装配顺序；
/// AOI 显式依赖空间索引，安装函数自带判重。网络 AOI 桥仍只在
/// `feature = "net"` 的网络插件里安装，不进入核心模块计划。
pub(crate) static SPATIAL_MODULES: &[HostModule] = &[
    HostModule::new(
        SPATIAL_MODULE,
        NO_DEPENDENCIES,
        true,
        ALL_HOST_ROLES,
        install_spatial_index,
    ),
    HostModule::new(AOI_MODULE, AOI_REQUIRES, true, ALL_HOST_ROLES, install_aoi),
];

fn install_spatial_index(app: &mut App) {
    if !app.is_plugin_added::<SpatialPlugin<GlobalTransform, Size>>() {
        app.add_plugins(SpatialPlugin::<GlobalTransform, Size>::new(32.0));
    }
}

fn install_aoi(app: &mut App) {
    if !app.is_plugin_added::<AoIPlugin<GlobalTransform>>() {
        app.add_plugins(AoIPlugin::<GlobalTransform>::default());
    }
}

pub(crate) fn install_spatial_plan(
    app: &mut App,
    selection: &[&str],
    role: Option<ModuleRole>,
) -> Result<Vec<&'static str>, ModulePlanError> {
    install_host_modules(app, SPATIAL_MODULES, selection, role)
}

#[cfg(test)]
pub(crate) fn plan_spatial_modules<'a>(
    selection: &[&str],
    role: Option<ModuleRole>,
) -> Result<Vec<&'a HostModule>, ModulePlanError> {
    plan_host_modules(SPATIAL_MODULES, selection, role)
}

#[cfg(test)]
mod tests {
    use bevy::prelude::*;

    use super::*;

    fn install_probe(app: &mut App) {
        app.init_resource::<Probe>();
    }

    fn install_other(app: &mut App) {
        app.init_resource::<OtherProbe>();
    }

    fn install_counter(app: &mut App) {
        app.world_mut().resource_mut::<Counter>().0 += 1;
    }

    #[derive(Resource, Default)]
    struct Probe;

    #[derive(Resource, Default)]
    struct OtherProbe;

    #[derive(Resource, Default)]
    struct Counter(usize);

    static NO_DEPS: &[&str] = &[];
    static MISSING_REQUIRES: &[&str] = &["ghost"];
    static AUTHORITY_ONLY: &[ModuleRole] = &[ModuleRole::Authority];

    static MISSING_REG: &[HostModule] = &[
        HostModule::new(
            "root",
            MISSING_REQUIRES,
            true,
            ALL_HOST_ROLES,
            install_probe,
        ),
        HostModule::new("ok", NO_DEPS, true, ALL_HOST_ROLES, install_other),
    ];

    static ORDER_REG: &[HostModule] = &[
        HostModule::new("core", NO_DEPS, true, ALL_HOST_ROLES, install_counter),
        HostModule::new(
            "dependent",
            &["core"],
            true,
            ALL_HOST_ROLES,
            install_counter,
        ),
    ];

    static ROLE_REG: &[HostModule] = &[HostModule::new(
        "authority_only",
        NO_DEPS,
        true,
        AUTHORITY_ONLY,
        install_probe,
    )];

    static UNAVAILABLE_REG: &[HostModule] = &[HostModule::new(
        "off",
        NO_DEPS,
        false,
        ALL_HOST_ROLES,
        install_probe,
    )];

    #[test]
    fn missing_dependency_is_rejected_before_any_install() {
        let mut app = App::new();
        let error = install_host_modules(&mut app, MISSING_REG, &["root"], None).unwrap_err();
        assert_eq!(
            error,
            ModulePlanError::MissingDependency {
                module: "root".into(),
                dependency: "ghost".into(),
            }
        );
        assert!(
            !app.world().contains_resource::<Probe>(),
            "规划失败必须先于任何安装副作用"
        );
        assert!(install_host_modules(&mut app, MISSING_REG, &["ok"], None).is_ok());
        assert!(app.world().contains_resource::<OtherProbe>());
    }

    #[test]
    fn duplicate_selection_installs_once_and_dependencies_order_first() {
        let mut app = App::new();
        app.init_resource::<Counter>();
        let installed = install_host_modules(
            &mut app,
            ORDER_REG,
            &["dependent", "dependent", "core"],
            None,
        )
        .unwrap();
        assert_eq!(installed, ["core", "dependent"]);
        assert_eq!(
            app.world().resource::<Counter>().0,
            2,
            "重复选择/自动补齐必须去重，每个模块只安装一次"
        );
    }

    #[test]
    fn unavailable_and_readonly_role_rejections_are_explicit() {
        assert_eq!(
            plan_host_modules(UNAVAILABLE_REG, &["off"], None).unwrap_err(),
            ModulePlanError::Unavailable {
                module: "off".into()
            }
        );
        assert_eq!(
            plan_host_modules(ROLE_REG, &["authority_only"], Some(ModuleRole::ReadOnly))
                .unwrap_err(),
            ModulePlanError::RoleDenied {
                module: "authority_only".into(),
                role: ModuleRole::ReadOnly,
            }
        );
        assert!(
            plan_host_modules(ROLE_REG, &["authority_only"], Some(ModuleRole::Authority)).is_ok()
        );
    }

    #[test]
    fn available_selection_filters_cfg_unavailable_entries() {
        assert_eq!(
            available_selection(UNAVAILABLE_REG, &["off"]),
            Vec::<&str>::new()
        );
        assert_eq!(
            available_selection(ORDER_REG, &["dependent", "core"]),
            ["dependent", "core"]
        );
        assert_eq!(available_module_ids(UNAVAILABLE_REG), Vec::<&str>::new());
    }

    #[test]
    fn module_role_derives_from_read_only_marker_and_simulation_role() {
        assert_eq!(module_role(false, None), ModuleRole::Authority);
        assert_eq!(
            module_role(false, Some(SimulationRole::OfflineAuthority)),
            ModuleRole::Authority
        );
        assert_eq!(
            module_role(false, Some(SimulationRole::ServerAuthority)),
            ModuleRole::Authority
        );
        assert_eq!(
            module_role(false, Some(SimulationRole::ClientReplica)),
            ModuleRole::Replica
        );
        assert_eq!(
            module_role(false, Some(SimulationRole::ReadOnly)),
            ModuleRole::ReadOnly
        );
        assert_eq!(
            module_role(true, Some(SimulationRole::ClientReplica)),
            ModuleRole::ReadOnly,
            "ReadOnlySession 必须优先于 SimulationRole"
        );
    }

    #[test]
    fn role_available_selection_filters_disallowed_modules() {
        assert_eq!(
            role_available_selection(ROLE_REG, &["authority_only"], ModuleRole::Authority),
            ["authority_only"]
        );
        assert_eq!(
            role_available_selection(ROLE_REG, &["authority_only"], ModuleRole::Replica),
            Vec::<&str>::new()
        );
        assert_eq!(
            role_available_selection(ROLE_REG, &["authority_only"], ModuleRole::ReadOnly),
            Vec::<&str>::new()
        );
    }

    #[test]
    fn spatial_plan_adds_index_dependency_and_accepts_runtime_roles() {
        for role in ALL_HOST_ROLES {
            let plan = plan_spatial_modules(&[AOI_MODULE], Some(*role))
                .expect("AOI 模块必须在全部运行角色下可规划");
            assert_eq!(
                plan.iter().map(|module| module.id).collect::<Vec<_>>(),
                [SPATIAL_MODULE, AOI_MODULE]
            );
        }
        let only_spatial = plan_spatial_modules(&[SPATIAL_MODULE], None).unwrap();
        assert_eq!(
            only_spatial
                .iter()
                .map(|module| module.id)
                .collect::<Vec<_>>(),
            [SPATIAL_MODULE]
        );
    }

    #[test]
    fn spatial_plan_installs_plugins_idempotently_and_skips_preinstalled() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        let installed = install_spatial_plan(
            &mut app,
            &[AOI_MODULE, SPATIAL_MODULE, AOI_MODULE],
            Some(ModuleRole::ReadOnly),
        )
        .unwrap();
        assert_eq!(installed, [SPATIAL_MODULE, AOI_MODULE]);
        assert!(app.is_plugin_added::<SpatialPlugin<GlobalTransform, Size>>());
        assert!(app.is_plugin_added::<AoIPlugin<GlobalTransform>>());
        assert!(app
            .world()
            .contains_resource::<game_engine::spatial::SpatialIndex>());
        assert!(app
            .world()
            .contains_resource::<game_engine::spatial::SpatialChanges>());
        assert!(app
            .world()
            .contains_resource::<game_engine::aoi::AoIManager>());

        install_spatial_plan(&mut app, &[AOI_MODULE], Some(ModuleRole::Authority)).unwrap();

        let mut preinstalled = App::new();
        preinstalled.add_plugins(MinimalPlugins);
        preinstalled.add_plugins(SpatialPlugin::<GlobalTransform, Size>::new(8.0));
        install_spatial_plan(&mut preinstalled, &[AOI_MODULE], Some(ModuleRole::Replica)).unwrap();
        assert!(preinstalled.is_plugin_added::<SpatialPlugin<GlobalTransform, Size>>());
        assert!(preinstalled.is_plugin_added::<AoIPlugin<GlobalTransform>>());
    }
}
