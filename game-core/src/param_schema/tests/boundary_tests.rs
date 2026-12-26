use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use bevy::prelude::{App, World};
use game_engine::identity::{StableEntityIndex, StableIdAllocator};
use game_engine::modding::{ModError, ParamError, ParamRecord, ParamTable};
use game_engine::save::{
    write_world_meta, OpaqueComponents, PersistRegistry, SaveErrorKind, SavePaths, WorldMeta,
};
use game_engine::voxel::VoxelInterner;

use crate::app::{CoreGame, WorldBuildError};
use crate::mods::CoreMods;
use crate::package::{PackageParamScope, PackageParamType};
use crate::param_schema::{
    collect_param_schema, param_error_code, validate_param_overrides, ParamSchemaEntry,
};
use crate::spec::CoreSpec;
use crate::world::{capture_world, load_world, IslandRegistry, WorldSeed};

use super::{package, param, AlphaMod, BetaMod};
use Expect::*;

const SPEED: &str = "test:alpha.speed";
const DETAIL: &str = "test:beta.detail";
const ZOOM: &str = "test:gamma.zoom";
const STYLE: &str = "test:gamma.style";
const MODE: &str = "test:alpha.mode";

#[derive(Clone, Copy)]
enum Expect {
    Accept,
    OutOfRange,
    InvalidBool,
    InvalidEnum,
    UnknownKey,
    DebugOnly,
    WrongType,
    WrongScale,
}

/// 单个参数的取值表：(线格式类型, 精度, [(值, 期望结果)])。
type CaseValues = &'static [(i64, Expect)];
/// 一条参数契约用例：(key, 类型, 精度, 取值表)。
type ParamCase = (&'static str, u8, u32, CaseValues);

// 使用线格式的标签，而不是从待测 schema 推导，避免元数据变化被用例自行吸收。
const CASES: &[ParamCase] = &[
    // min/max 包含端点；step 只控制 UI 步进，不是覆盖值约束。
    (
        SPEED,
        1,
        0,
        &[
            (-1, OutOfRange),
            (0, Accept),
            (1, Accept),
            (100, Accept),
            (101, OutOfRange),
            (25, WrongType),
        ],
    ),
    // enabled 默认为 0，detail 在 UI 隐藏，但显隐不影响值是否合法。
    (
        DETAIL,
        0,
        0,
        &[
            (-1, InvalidBool),
            (0, Accept),
            (1, Accept),
            (2, InvalidBool),
        ],
    ),
    (
        ZOOM,
        2,
        100,
        &[
            (99, OutOfRange),
            (100, Accept),
            (101, Accept),
            (300, Accept),
            (301, OutOfRange),
            (200, WrongScale),
        ],
    ),
    (
        STYLE,
        3,
        0,
        &[
            (-1, InvalidEnum),
            (0, Accept),
            (1, Accept),
            (2, InvalidEnum),
        ],
    ),
    (MODE, 3, 0, &[(1, DebugOnly)]),
    ("test:alpha.nope", 1, 0, &[(1, UnknownKey)]),
];

impl Expect {
    fn override_error(self, record: &ParamRecord) -> Option<(ParamError, &'static str)> {
        let key = record.key.clone();
        let value = record.value;
        Some(match self {
            OutOfRange => (ParamError::OutOfRange { key, value }, "param.out_of_range"),
            InvalidBool => (ParamError::InvalidBool { key, value }, "param.invalid_bool"),
            InvalidEnum => (ParamError::InvalidEnum { key, value }, "param.invalid_enum"),
            UnknownKey => (ParamError::UnknownKey { key }, "param.unknown_key"),
            Accept | DebugOnly | WrongType | WrongScale => return None,
        })
    }

    fn saved_error(self, record: &ParamRecord) -> Option<ParamError> {
        let key = record.key.clone();
        Some(match self {
            DebugOnly => ParamError::NotWorldScope { key },
            WrongType => ParamError::TypeMismatch {
                key,
                expected: 1,
                found: 3,
            },
            WrongScale => ParamError::ScaleMismatch {
                key,
                expected: 100,
                found: 10,
            },
            _ => return self.override_error(record).map(|(error, _)| error),
        })
    }
}

#[test]
fn parameter_validation_boundaries() {
    let (schema, mods) = boundary_fixture();
    // Godot 建档先筛选 World，再调用覆写预检；通用 schema 保留 Debug。
    let world_schema: Vec<_> = schema
        .iter()
        .filter(|entry| entry.scope_code() == "world")
        .cloned()
        .collect();
    let mut target = App::new();
    // 读档只替换存档中出现的 World 值；未提供的值保留当前值，不重置为默认值。
    let initial = BTreeMap::from([(SPEED.to_string(), 55), (MODE.to_string(), 1)]);
    CoreGame
        .build_with_profile(&mut target, mods.clone(), &initial, &[])
        .expect("读档目标装配");
    install_save_resources(target.world_mut());
    // 正式会话预读后冻结。下方直接调用旧档装载器，使用准备期尚未冻结的表。
    let baseline = ParamTable::resolve(&mods.manifests(), &initial).unwrap();
    let mut sealed = target.world().resource::<ParamTable>().clone();
    let mut changed = sealed.world_values();
    changed.iter_mut().find(|r| r.key == SPEED).unwrap().value = 0;
    assert!(matches!(
        sealed.apply_saved(&changed),
        Err(ParamError::Frozen { .. })
    ));
    assert_eq!(sealed.world_values(), baseline.world_values());
    let mut meta = capture_world(target.world_mut(), 0, 1)
        .expect("采集读档夹具")
        .meta;
    assert!(
        meta.params.iter().all(|record| record.key != MODE),
        "Debug 不落盘"
    );
    let paths = TempSave::new();

    for &(key, ty, scale, values) in CASES {
        for &(value, expected) in values {
            // 合法但与声明不符的标签 / 精度可以通过容器编解码，由读档语义层拒绝。
            let record = ParamRecord {
                key: key.to_string(),
                ty: if matches!(expected, WrongType) { 3 } else { ty },
                scale: if matches!(expected, WrongScale) {
                    10
                } else {
                    scale
                },
                value,
            };
            check_preflight_and_assembly(&schema, &world_schema, &mods, &record, expected);
            target.world_mut().insert_resource(baseline.clone());
            meta.params = vec![record];
            check_saved(target.world_mut(), &paths.0, &meta, expected);
        }
    }
}

fn boundary_fixture() -> (Vec<ParamSchemaEntry>, CoreMods) {
    let compiled = CoreMods::new().push(AlphaMod).push(BetaMod);
    let packages = [package(
        "test:gamma",
        vec![
            param(
                "zoom",
                PackageParamType::Fixed {
                    min: 100,
                    max: 300,
                    step: 10,
                    scale: 100,
                },
                150,
                PackageParamScope::World,
                "",
                None,
            ),
            param(
                "style",
                PackageParamType::Enum {
                    values: vec!["one".to_string(), "two".to_string()],
                },
                0,
                PackageParamScope::World,
                "",
                None,
            ),
        ],
    )];
    let schema = collect_param_schema(&compiled, &packages).expect("收集参数 schema");
    (schema, compiled.push(packages[0].to_mod::<CoreSpec>()))
}

fn check_preflight_and_assembly(
    schema: &[ParamSchemaEntry],
    world_schema: &[ParamSchemaEntry],
    mods: &CoreMods,
    record: &ParamRecord,
    expected: Expect,
) {
    let overrides = BTreeMap::from([(record.key.clone(), record.value)]);
    let error = expected.override_error(record);
    let world_error = if matches!(expected, DebugOnly) {
        UnknownKey.override_error(record)
    } else {
        error.clone()
    };
    for (schema, expected) in [(schema, &error), (world_schema, &world_error)] {
        let actual = validate_param_overrides(schema, &overrides)
            .err()
            .map(|error| (error.clone(), param_error_code(&error)));
        assert_eq!(&actual, expected, "UI 预检：{record:?}");
    }

    let mut app = App::new();
    let result = CoreGame.build_with_profile(&mut app, mods.clone(), &overrides, &[]);
    if let Some((error, _)) = error {
        let actual = result.expect_err("非法覆盖值不得通过装配");
        assert_eq!(actual.code(), "mod.param", "{record:?}");
        assert_eq!(
            actual,
            WorldBuildError::Mod(ModError::Param(error)),
            "{record:?}"
        );
    } else {
        assert!(result.is_ok(), "装配 {record:?} 失败：{result:?}");
        let value = app
            .world()
            .resource::<ParamTable>()
            .get(&record.key)
            .map(|entry| entry.value);
        assert_eq!(value, Some(record.value), "装配值：{record:?}");
    }
}

fn check_saved(world: &mut World, paths: &SavePaths, meta: &WorldMeta, expected: Expect) {
    let record = &meta.params[0];
    let error = expected.saved_error(record);
    let table = world.resource::<ParamTable>();
    assert_eq!(
        table.validate_saved(&meta.params).err(),
        error,
        "存档语义校验：{record:?}"
    );
    let mut expected_values = table.world_values();
    let write = write_world_meta(paths, meta);
    if matches!(expected, InvalidBool) {
        // 非 0/1 的 Bool 无法经正常写盘进入读档语义层，先由线格式拒绝。
        let actual = write.expect_err("线格式必须拒绝非法 Bool");
        assert_eq!(actual.path(), "world.meta.param[0].value");
        assert_eq!(
            actual.kind(),
            &SaveErrorKind::InvalidValue {
                what: "bool param value",
                value: record.value
            }
        );
        return;
    }
    assert!(write.is_ok(), "写盘 {record:?} 失败：{write:?}");
    let loaded = load_world(world, paths, 1);
    if let Some(error) = error {
        let actual = loaded.expect_err("非法参数不得通过正常读档");
        assert_eq!(actual.path(), "load.meta.params", "{record:?}");
        assert_eq!(
            actual.kind(),
            &SaveErrorKind::Param {
                detail: error.to_string()
            },
            "{record:?}"
        );
    } else {
        assert!(
            matches!(loaded, Ok(Some(_))),
            "读档 {record:?} 失败：{loaded:?}"
        );
        expected_values
            .iter_mut()
            .find(|value| value.key == record.key)
            .expect("World 参数已存在")
            .value = record.value;
    }
    let table = world.resource::<ParamTable>();
    assert_eq!(
        table.world_values(),
        expected_values,
        "读档后的参数：{record:?}"
    );
    assert_eq!(
        table.get(MODE).map(|entry| entry.value),
        Some(1),
        "读档不应用 Debug 参数"
    );
}

fn install_save_resources(world: &mut World) {
    world.insert_resource(WorldSeed(1));
    world.insert_resource(IslandRegistry::new());
    world.init_resource::<StableIdAllocator>();
    world.init_resource::<StableEntityIndex>();
    world.insert_resource(VoxelInterner::new(4 * 1024 * 1024));
    world.insert_resource(PersistRegistry::new());
    world.init_resource::<OpaqueComponents>();
}

struct TempSave(SavePaths);

impl TempSave {
    fn new() -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时钟")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "ecs_game_param_boundaries_{}_{now}",
            std::process::id()
        ));
        std::fs::create_dir(&root).expect("创建独立的参数测试存档目录");
        Self(SavePaths::new(root))
    }
}

impl Drop for TempSave {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.0.root());
    }
}
