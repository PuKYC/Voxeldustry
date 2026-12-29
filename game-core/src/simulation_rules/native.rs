//! 生存组件的宿主原生注册与可信 core 声明（RFC §7.4 / §5.1）。

use std::collections::BTreeMap;

use game_engine::definition::{
    Audience, DeclarationFile, FieldId, FieldValue, HostAuthorization, NativeComponentSpec,
    NativeFieldSpec, NativeRegistrationError, StableTypeId,
};
use game_engine::modding::ManifestInput;

use crate::{gameplay::survival::Hunger, privacy::ExactHealth};

use super::binding::{
    HEALTH_COMPONENT, HEALTH_CURRENT_ID, HEALTH_MAX_ID, HUNGER_COMPONENT, HUNGER_CURRENT_ID,
    HUNGER_MAX_ID,
};

/// 生命组件的核心保留类型号（避开 1=Persist、2=engine:identity）。
pub const HEALTH_TYPE_ID: StableTypeId = StableTypeId::new(3);
/// 饥饿组件的核心保留类型号（避开 1=Persist、2=engine:identity）。
pub const HUNGER_TYPE_ID: StableTypeId = StableTypeId::new(4);
/// 生存原生组件当前 schema 版本。
pub const SURVIVAL_SCHEMA_VERSION: u32 = 1;

/// 宿主可信 core 包声明中的相对路径。
pub const CORE_DECLARATION_PATH: &str = "data/survival.jsonc";
/// 宿主可信 core 视图在包内的相对路径。
pub const CORE_VIEW_PATH: &str = "views/survival.jsonc";
/// 宿主可信 core 包清单。
pub const CORE_MODULE_MANIFEST: &str = r#"{"id":"core","version":1,"engine_api":4,"declarations":["data/survival.jsonc"],"views":["views/survival.jsonc"]}"#;
/// 宿主可信 core 声明：只引用已注册绑定并选择导出字段，不含字段布局/数值。
pub const CORE_SURVIVAL_DECLARATION: &str = include_str!("data/survival.jsonc");
/// 宿主可信 core 生存视图：只声明饥饿的 owner 复制与 step 展示。
pub const CORE_SURVIVAL_VIEW: &str = include_str!("views/survival.jsonc");

/// 读取 `ExactHealth` 的稳定字段；未知字段返回 `None`。
pub(super) fn read_health(health: &ExactHealth, field: FieldId) -> Option<FieldValue> {
    if field == HEALTH_CURRENT_ID {
        Some(FieldValue::I32(health.current))
    } else if field == HEALTH_MAX_ID {
        Some(FieldValue::I32(health.max))
    } else {
        None
    }
}

/// 读取 `Hunger` 的稳定字段；未知字段返回 `None`。
pub(super) fn read_hunger(hunger: &Hunger, field: FieldId) -> Option<FieldValue> {
    if field == HUNGER_CURRENT_ID {
        Some(FieldValue::I32(hunger.current()))
    } else if field == HUNGER_MAX_ID {
        Some(FieldValue::I32(hunger.max()))
    } else {
        None
    }
}

fn restore_i32(
    fields: &BTreeMap<FieldId, FieldValue>,
    field: FieldId,
    label: &str,
) -> Result<i32, String> {
    match fields.get(&field) {
        Some(FieldValue::I32(value)) => Ok(*value),
        Some(FieldValue::Bool(_)) => Err(format!("{label} 类型必须为 i32")),
        None => Err(format!("缺少字段 {label}")),
    }
}

/// 从完整字段集恢复 `ExactHealth`；伤害产生的负 `current` 保持原样允许。
pub(super) fn restore_health(
    fields: &BTreeMap<FieldId, FieldValue>,
) -> Result<ExactHealth, String> {
    let current = restore_i32(fields, HEALTH_CURRENT_ID, "core:health.current")?;
    let max = restore_i32(fields, HEALTH_MAX_ID, "core:health.max")?;
    if max <= 0 {
        return Err("core:health.max 必须为正".to_string());
    }
    Ok(ExactHealth { current, max })
}

/// 从完整字段集恢复 `Hunger`，沿用构造范围校验。
pub(super) fn restore_hunger(fields: &BTreeMap<FieldId, FieldValue>) -> Result<Hunger, String> {
    let current = restore_i32(fields, HUNGER_CURRENT_ID, "core:hunger.current")?;
    let max = restore_i32(fields, HUNGER_MAX_ID, "core:hunger.max")?;
    Hunger::new(current, max).map_err(str::to_string)
}

/// 在现有宿主授权上注册可完整恢复的只读 `ExactHealth` / `Hunger` 原生字段。
pub fn register_survival_native(
    authorization: &mut HostAuthorization,
) -> Result<(), NativeRegistrationError> {
    let health = NativeComponentSpec::new(
        HEALTH_COMPONENT,
        HEALTH_COMPONENT,
        HEALTH_TYPE_ID,
        SURVIVAL_SCHEMA_VERSION,
    )
    .with_fields([
        NativeFieldSpec::i32("current", HEALTH_CURRENT_ID),
        NativeFieldSpec::i32("max", HEALTH_MAX_ID),
    ]);
    authorization.register_persistent_native_component::<ExactHealth>(
        health,
        read_health,
        restore_health,
    )?;

    let hunger = NativeComponentSpec::new(
        HUNGER_COMPONENT,
        HUNGER_COMPONENT,
        HUNGER_TYPE_ID,
        SURVIVAL_SCHEMA_VERSION,
    )
    .with_fields([
        NativeFieldSpec::i32("current", HUNGER_CURRENT_ID).with_audience(Audience::Owner),
        NativeFieldSpec::i32("max", HUNGER_MAX_ID).with_audience(Audience::Owner),
    ]);
    authorization.register_persistent_native_component::<Hunger>(
        hunger,
        read_hunger,
        restore_hunger,
    )?;
    Ok(())
}

/// 构造启用稳定身份与生存原生绑定的宿主授权。
pub fn host_authorization() -> Result<HostAuthorization, NativeRegistrationError> {
    let mut authorization = HostAuthorization::with_stable_entity_id();
    register_survival_native(&mut authorization)?;
    Ok(authorization)
}

/// 宿主可信 core 清单输入；与普通 `ManifestInput::new` 明确区分。
#[must_use]
pub fn trusted_core_manifest() -> ManifestInput {
    ManifestInput::trusted_core("core/mod.json", CORE_MODULE_MANIFEST)
}

/// 宿主可信 core 声明文件。
#[must_use]
pub fn core_declaration_file() -> DeclarationFile {
    DeclarationFile::new("core", CORE_DECLARATION_PATH, CORE_SURVIVAL_DECLARATION)
}

/// 宿主可信 core 视图文件。
#[must_use]
pub fn core_view_file() -> DeclarationFile {
    DeclarationFile::new("core", CORE_VIEW_PATH, CORE_SURVIVAL_VIEW)
}

#[cfg(test)]
mod restore_tests {
    use super::*;

    fn fields<const N: usize>(values: [(FieldId, FieldValue); N]) -> BTreeMap<FieldId, FieldValue> {
        values.into_iter().collect()
    }

    #[test]
    fn restore_health_keeps_negative_damage_and_validates_shape() {
        let wounded = restore_health(&fields([
            (HEALTH_CURRENT_ID, FieldValue::I32(-4)),
            (HEALTH_MAX_ID, FieldValue::I32(10)),
        ]))
        .unwrap();
        assert_eq!(
            wounded,
            ExactHealth {
                current: -4,
                max: 10
            }
        );
        assert!(restore_health(&fields([
            (HEALTH_CURRENT_ID, FieldValue::I32(1)),
            (HEALTH_MAX_ID, FieldValue::I32(0)),
        ]))
        .is_err());
        assert!(restore_health(&fields([
            (HEALTH_CURRENT_ID, FieldValue::Bool(true)),
            (HEALTH_MAX_ID, FieldValue::I32(10)),
        ]))
        .is_err());
        assert!(
            restore_health(&fields([(HEALTH_CURRENT_ID, FieldValue::I32(1))]))
                .unwrap_err()
                .contains("缺少字段 core:health.max")
        );
    }

    #[test]
    fn restore_hunger_uses_existing_range_invariants() {
        let hunger = restore_hunger(&fields([
            (HUNGER_CURRENT_ID, FieldValue::I32(3)),
            (HUNGER_MAX_ID, FieldValue::I32(10)),
        ]))
        .unwrap();
        assert_eq!((hunger.current(), hunger.max()), (3, 10));
        assert!(restore_hunger(&fields([
            (HUNGER_CURRENT_ID, FieldValue::I32(-1)),
            (HUNGER_MAX_ID, FieldValue::I32(10)),
        ]))
        .is_err());
        assert!(restore_hunger(&fields([
            (HUNGER_CURRENT_ID, FieldValue::I32(1)),
            (HUNGER_MAX_ID, FieldValue::I32(0)),
        ]))
        .is_err());
    }
}
