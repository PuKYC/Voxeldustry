//! 两遍声明编译：先收集所有组件，再跨文件解析全局原型。

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use super::model::{
    Access, Audience, ComponentDefinition, FieldDefinition, FieldId, FieldValue, FrozenDefinition,
    NativeBinding, PrototypeComponent, PrototypeDefinition, Residence, StableTypeId, ValueType,
};
use super::native::{component_definition, NativeFieldSpec};
use super::parse::FileCtx;
use super::{
    parse_jsonc, DeclarationFile, Diagnostic, HostAuthorization, ENGINE_IDENTITY,
    ENGINE_IDENTITY_TYPE_ID, STABLE_ENTITY_ID_BINDING,
};
use crate::ids::{mod_hash_id, IdPartition, HASH_ID_MIN};
use crate::modding::api4::CORE_NAMESPACE;
use crate::modding::{Api4Manifest, Api4Preflight};

const ROOT_KEYS: &[&str] = &["components", "prototypes"];
const NATIVE_KEYS: &[&str] = &["id", "bind", "expose", "access"];
const DYNAMIC_KEYS: &[&str] = &["id", "type_id", "version", "persist", "fields"];
const FIELD_KEYS: &[&str] = &["id", "type", "default", "min", "max", "unit", "audience"];
const PROTOTYPE_KEYS: &[&str] = &["id", "residence", "components"];

struct ParsedRoot<'a> {
    file: &'a DeclarationFile,
    value: Value,
}

/// 编译所有声明文件为冻结逻辑定义。
pub fn compile(
    files: &[DeclarationFile],
    host: &HostAuthorization,
) -> Result<FrozenDefinition, Diagnostic> {
    super::compile_with_dependencies(files, host, &|_, _| false)
}

/// crate 内扩展入口：额外依赖可见性谓词接收 `(原型包, 组件包)`。
pub(crate) fn compile_with_dependencies(
    files: &[DeclarationFile],
    host: &HostAuthorization,
    extra_visible: &dyn Fn(&str, &str) -> bool,
) -> Result<FrozenDefinition, Diagnostic> {
    let refs: Vec<&DeclarationFile> = files.iter().collect();
    compile_refs(&refs, host, extra_visible, false)
}

fn compile_refs(
    files: &[&DeclarationFile],
    host: &HostAuthorization,
    extra_visible: &dyn Fn(&str, &str) -> bool,
    trusted_core: bool,
) -> Result<FrozenDefinition, Diagnostic> {
    let roots = parse_roots(files)?;
    let components = collect_components(&roots, host, trusted_core)?;
    let prototypes = collect_prototypes(&roots, &components, host, extra_visible)?;
    Ok(FrozenDefinition::from_parts(components, prototypes))
}

fn parse_roots<'a>(files: &[&'a DeclarationFile]) -> Result<Vec<ParsedRoot<'a>>, Diagnostic> {
    let mut roots = Vec::with_capacity(files.len());
    for file in files {
        let file = *file;
        validate_package(file)?;
        let ctx = FileCtx::new(file);
        let value = parse_jsonc(file)?;
        let object = ctx.object(&value, "$")?;
        ctx.check_keys(object, "", ROOT_KEYS)?;
        roots.push(ParsedRoot { file, value });
    }
    Ok(roots)
}

#[derive(Clone, Copy)]
pub(crate) enum ManifestFileKind {
    Declarations,
    Rules,
    Views,
}

impl ManifestFileKind {
    fn field(self) -> &'static str {
        match self {
            Self::Declarations => "declarations",
            Self::Rules => "rules",
            Self::Views => "views",
        }
    }

    fn declared(self, manifest: &Api4Manifest) -> &[String] {
        match self {
            Self::Declarations => &manifest.declarations,
            Self::Rules => &manifest.rules,
            Self::Views => &manifest.views,
        }
    }
}

/// 按 API4 清单严格匹配一类文件并按稳定装配顺序返回。
pub(crate) fn match_manifest_files<'a>(
    preflight: &Api4Preflight,
    files: &'a [DeclarationFile],
    kind: ManifestFileKind,
) -> Result<Vec<&'a DeclarationFile>, Diagnostic> {
    let field = kind.field();
    let mut supplied = BTreeMap::new();
    for file in files {
        if file.package == "engine" && !preflight.trusted_engine_present() {
            return Err(Diagnostic::at(
                file,
                "package",
                format!("engine {field} 文件未经宿主可信清单授权"),
            ));
        }
        if file.package == CORE_NAMESPACE && !preflight.trusted_core_present() {
            return Err(Diagnostic::at(
                file,
                "package",
                format!("core {field} 文件未经宿主可信清单授权"),
            ));
        }
        let Some(manifest) = preflight.manifest(&file.package) else {
            return Err(Diagnostic::at(
                file,
                "package",
                format!("包 {} 未在 API4 清单中声明", file.package),
            ));
        };
        if !kind.declared(manifest).contains(&file.file) {
            return Err(Diagnostic::at(
                file,
                "file",
                format!("{field} 文件 {} 未在清单 {field} 中声明", file.file),
            ));
        }
        let key = (file.package.clone(), file.file.clone());
        if supplied.insert(key, file).is_some() {
            return Err(Diagnostic::at(
                file,
                "file",
                format!("{field} 文件重复：{}/{}", file.package, file.file),
            ));
        }
    }

    let mut ordered = Vec::with_capacity(supplied.len());
    for package in preflight.order() {
        let manifest = preflight
            .manifest(package)
            .expect("manifest order is complete");
        for path in kind.declared(manifest) {
            let key = (package.clone(), path.clone());
            let Some(file) = supplied.remove(&key) else {
                return Err(Diagnostic {
                    package: package.clone(),
                    file: path.clone(),
                    field: field.to_string(),
                    message: format!("缺少清单声明的 {field} 文件"),
                });
            };
            ordered.push(file);
        }
    }
    debug_assert!(supplied.is_empty());
    Ok(ordered)
}

/// 按 API4 清单严格匹配声明文件，并按清单顺序编译。
///
/// 调用者传入顺序不参与编译顺序；文件必须与各包 `declarations` 一一对应，
/// 跨包组件引用只允许本包、宿主授权的 `engine` 与硬依赖传递闭包。
impl Api4Preflight {
    /// 编译与预检清单严格对应的内存声明文件。
    pub fn compile_declarations(
        &self,
        files: &[DeclarationFile],
        host: &HostAuthorization,
    ) -> Result<FrozenDefinition, Diagnostic> {
        let ordered = match_manifest_files(self, files, ManifestFileKind::Declarations)?;
        let trusted_core = self.trusted_core_present();
        compile_refs(
            &ordered,
            host,
            &|from, to| {
                to != "engine"
                    && self
                        .hard_closure(from)
                        .is_some_and(|closure| closure.contains(to))
            },
            trusted_core,
        )
    }
}

fn validate_package(file: &DeclarationFile) -> Result<(), Diagnostic> {
    if valid_package_name(&file.package) {
        Ok(())
    } else {
        Err(Diagnostic::at(
            file,
            "package",
            format!("非法包命名空间：{}", file.package),
        ))
    }
}

fn collect_components(
    roots: &[ParsedRoot<'_>],
    host: &HostAuthorization,
    trusted_core: bool,
) -> Result<BTreeMap<String, ComponentDefinition>, Diagnostic> {
    let mut components = BTreeMap::new();
    let mut type_owners = BTreeMap::<StableTypeId, String>::new();
    for root in roots {
        let Some(value) = root.value.get("components") else {
            continue;
        };
        let ctx = FileCtx::new(root.file);
        let items = ctx.array(value, "components")?;
        for (index, item) in items.iter().enumerate() {
            let base = format!("components[{index}]");
            let component = parse_component(&ctx, item, &base, host, trusted_core)?;
            if components.contains_key(&component.id) {
                return Err(ctx.err(
                    format!("{base}.id"),
                    format!("重复组件 ID {}", component.id),
                ));
            }
            if let Some(owner) = type_owners.get(&component.type_id) {
                return Err(ctx.err(
                    format!("{base}.type_id"),
                    format!(
                        "重复稳定类型 ID {}（已由 {owner} 使用）",
                        component.type_id.get()
                    ),
                ));
            }
            type_owners.insert(component.type_id, component.id.clone());
            components.insert(component.id.clone(), component);
        }
    }
    Ok(components)
}

fn parse_component(
    ctx: &FileCtx<'_>,
    value: &Value,
    base: &str,
    host: &HostAuthorization,
    trusted_core: bool,
) -> Result<ComponentDefinition, Diagnostic> {
    let object = ctx.object(value, base)?;
    if object.contains_key("bind") {
        parse_native_component(ctx, object, base, host)
    } else {
        parse_dynamic_component(ctx, object, base, host, trusted_core)
    }
}

fn parse_native_component(
    ctx: &FileCtx<'_>,
    object: &Map<String, Value>,
    base: &str,
    host: &HostAuthorization,
) -> Result<ComponentDefinition, Diagnostic> {
    ctx.check_keys(object, base, NATIVE_KEYS)?;
    let id = ctx.string(object, base, "id")?;
    validate_namespaced_id(ctx, id, &format!("{base}.id"))?;
    let bind = ctx.string(object, base, "bind")?;
    let access = match ctx.string(object, base, "access")? {
        "read_only" => Access::ReadOnly,
        other => {
            return Err(ctx.err(
                format!("{base}.access"),
                format!("非法写入：原生绑定只允许 read_only，收到 {other}"),
            ));
        }
    };
    if bind == STABLE_ENTITY_ID_BINDING || id == ENGINE_IDENTITY {
        if id != ENGINE_IDENTITY || bind != STABLE_ENTITY_ID_BINDING {
            return Err(ctx.err(
                format!("{base}.bind"),
                "原生 StableEntityId 绑定只允许 engine:identity / engine:stable_entity_id",
            ));
        }
        if !host.authorizes_stable_entity_id() {
            return Err(ctx.err(
                format!("{base}.bind"),
                format!("原生绑定 {STABLE_ENTITY_ID_BINDING} 未获宿主授权"),
            ));
        }
        let fields = parse_exposed_fields(ctx, object, base, |name| {
            (name == "value").then(|| FieldDefinition {
                id: FieldId::new(1),
                name: "value".to_string(),
                value_type: ValueType::StableEntityId,
                default: None,
                min: None,
                max: None,
                unit: None,
                audience: Audience::ServerOnly,
            })
        })?;
        return Ok(ComponentDefinition {
            id: id.to_string(),
            type_id: ENGINE_IDENTITY_TYPE_ID,
            version: 1,
            persist: false,
            access,
            binding: Some(NativeBinding {
                name: bind.to_string(),
            }),
            fields,
        });
    }

    let spec = host
        .native_registry()
        .spec_by_binding(bind)
        .ok_or_else(|| {
            ctx.err(
                format!("{base}.bind"),
                format!("原生绑定 {bind} 未获宿主授权"),
            )
        })?;
    if id != spec.component_id {
        return Err(ctx.err(
            format!("{base}.id"),
            format!(
                "原生组件 ID {id} 与绑定 {bind} 授权 ID {} 不一致",
                spec.component_id
            ),
        ));
    }
    let fields = parse_exposed_fields(ctx, object, base, |name| {
        spec.field_by_name(name).map(NativeFieldSpec::definition)
    })?;
    Ok(component_definition(spec, fields))
}

fn parse_exposed_fields(
    ctx: &FileCtx<'_>,
    object: &Map<String, Value>,
    base: &str,
    resolve: impl Fn(&str) -> Option<FieldDefinition>,
) -> Result<BTreeMap<String, FieldDefinition>, Diagnostic> {
    let (value, path) = ctx.value(object, base, "expose")?;
    let items = ctx.array(value, &path)?;
    let mut fields = BTreeMap::new();
    for (index, item) in items.iter().enumerate() {
        let item_path = format!("{path}[{index}]");
        let name = ctx.str_value(item, &item_path)?;
        let Some(field) = resolve(name) else {
            return Err(ctx.err(item_path, format!("宿主未导出可读字段 {name}")));
        };
        if fields.contains_key(name) {
            return Err(ctx.err(item_path, format!("重复导出字段 {name}")));
        }
        fields.insert(name.to_string(), field);
    }
    if fields.is_empty() {
        return Err(ctx.err(path, "expose 至少包含一个字段"));
    }
    Ok(fields)
}

fn parse_dynamic_component(
    ctx: &FileCtx<'_>,
    object: &Map<String, Value>,
    base: &str,
    host: &HostAuthorization,
    trusted_core: bool,
) -> Result<ComponentDefinition, Diagnostic> {
    ctx.check_keys(object, base, DYNAMIC_KEYS)?;
    let id = ctx.string(object, base, "id")?;
    validate_namespaced_id(ctx, id, &format!("{base}.id"))?;
    if ctx.file.package == "engine" {
        return Err(ctx.err(
            format!("{base}.id"),
            "engine 命名空间只允许宿主原生绑定，不能声明动态组件",
        ));
    }
    let type_id = StableTypeId::new(ctx.u32(object, base, "type_id")?);
    validate_dynamic_type_id(ctx, type_id, id, trusted_core, &format!("{base}.type_id"))?;
    let version = ctx.u32(object, base, "version")?;
    if version == 0 {
        return Err(ctx.err(format!("{base}.version"), "version 必须 >= 1"));
    }
    let persist = ctx.bool(object, base, "persist")?;
    let fields = parse_dynamic_fields(ctx, object, base)?;
    if ctx.file.package == CORE_NAMESPACE {
        authorize_core_dynamic(ctx, host, base, id, type_id, version, persist, &fields)?;
    }
    Ok(ComponentDefinition {
        id: id.to_string(),
        type_id,
        version,
        persist,
        access: Access::ReadWrite,
        binding: None,
        fields,
    })
}

fn validate_dynamic_type_id(
    ctx: &FileCtx<'_>,
    type_id: StableTypeId,
    id: &str,
    trusted_core: bool,
    path: &str,
) -> Result<(), Diagnostic> {
    match type_id.partition() {
        IdPartition::Mod => {
            if ctx.file.package == CORE_NAMESPACE {
                return Err(ctx.err(path, "core 命名空间动态组件只允许核心保留类型号 3..=999"));
            }
            Ok(())
        }
        IdPartition::Hashed => {
            if ctx.file.package == CORE_NAMESPACE {
                return Err(ctx.err(path, "core 命名空间动态组件只允许核心保留类型号 3..=999"));
            }
            if type_id.get() < HASH_ID_MIN {
                return Err(ctx.err(path, "名称派生 type_id 必须 >= 10000"));
            }
            let expected = mod_hash_id(id);
            if type_id.get() != expected {
                return Err(ctx.err(
                    path,
                    format!(
                        "名称派生 type_id 应为 {}（mod_hash_id({id:?})），收到 {}",
                        expected,
                        type_id.get()
                    ),
                ));
            }
            Ok(())
        }
        IdPartition::None => Err(ctx.err(path, "type_id 不能为 0")),
        IdPartition::Core => {
            if ctx.file.package != CORE_NAMESPACE {
                return Err(ctx.err(path, "1..=999 为核心保留类型 ID"));
            }
            if matches!(type_id.get(), 1 | 2) {
                return Err(ctx.err(path, "核心保留类型号 1..=2 禁止用于动态组件"));
            }
            if !trusted_core {
                return Err(ctx.err(
                    path,
                    "核心保留类型号 3..=999 的 core 动态组件只允许经宿主可信 API4 清单声明，并须匹配宿主原生注册表授权",
                ));
            }
            Ok(())
        }
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "逐项核对宿主保留编号、字段和声明位置"
)]
fn authorize_core_dynamic(
    ctx: &FileCtx<'_>,
    host: &HostAuthorization,
    base: &str,
    id: &str,
    type_id: StableTypeId,
    version: u32,
    persist: bool,
    fields: &BTreeMap<String, FieldDefinition>,
) -> Result<(), Diagnostic> {
    if id == ENGINE_IDENTITY
        || type_id == ENGINE_IDENTITY_TYPE_ID
        || type_id.partition() != IdPartition::Core
        || !(3..=999).contains(&type_id.get())
    {
        return Err(ctx.err(
            format!("{base}.type_id"),
            "core 动态组件只允许核心保留类型号 3..=999",
        ));
    }
    let Some(spec) = host.native_registry().spec_by_component_id(id) else {
        return Err(ctx.err(
            format!("{base}.id"),
            format!("core 动态组件 {id} 未在宿主原生注册表中获授权"),
        ));
    };
    if spec.component_id != id {
        return Err(ctx.err(
            format!("{base}.id"),
            format!(
                "core 动态组件 ID {id} 与宿主授权 ID {} 不一致",
                spec.component_id
            ),
        ));
    }
    if spec.type_id != type_id {
        return Err(ctx.err(
            format!("{base}.type_id"),
            format!(
                "core 动态组件 {id} 稳定类型号 {} 与宿主授权 {} 不一致",
                type_id.get(),
                spec.type_id.get()
            ),
        ));
    }
    if spec.schema_version != version {
        return Err(ctx.err(
            format!("{base}.version"),
            format!(
                "core 动态组件 {id} 版本 {version} 与宿主授权版本 {} 不一致",
                spec.schema_version
            ),
        ));
    }
    if !spec.is_persistent() {
        return Err(ctx.err(
            format!("{base}.persist"),
            format!("宿主未将核心组件 {id} 注册为可持久化原生组件"),
        ));
    }
    if !persist {
        return Err(ctx.err(
            format!("{base}.persist"),
            "core 保留动态组件必须声明 persist: true",
        ));
    }
    for (name, field) in fields {
        let Some(spec_field) = spec.field_by_name(name) else {
            return Err(ctx.err(
                format!("{base}.fields.{name}"),
                format!("core 动态组件 {id} 的字段 {name} 未获宿主授权"),
            ));
        };
        if spec_field.id != field.id {
            return Err(ctx.err(
                format!("{base}.fields.{name}.id"),
                format!(
                    "core 动态组件 {id} 字段 {name} ID {} 与宿主授权 {} 不一致",
                    field.id.get(),
                    spec_field.id.get()
                ),
            ));
        }
        if spec_field.field_type.value_type() != field.value_type {
            return Err(ctx.err(
                format!("{base}.fields.{name}.type"),
                format!("core 动态组件 {id} 字段 {name} 类型与宿主授权不一致"),
            ));
        }
        let host_audience = spec_field.definition().audience;
        if audience_rank(field.audience) > audience_rank(host_audience) {
            return Err(ctx.err(
                format!("{base}.fields.{name}.audience"),
                format!("core 动态组件 {id} 字段 {name} 受众不得扩大"),
            ));
        }
    }
    for spec_field in &spec.fields {
        if !fields.contains_key(&spec_field.name) {
            return Err(ctx.err(
                format!("{base}.fields"),
                format!("core 动态组件 {id} 缺少宿主授权字段 {}", spec_field.name),
            ));
        }
    }
    Ok(())
}

fn audience_rank(audience: Audience) -> u8 {
    match audience {
        Audience::ServerOnly => 0,
        Audience::Owner => 1,
        Audience::Subscribers => 2,
    }
}

fn parse_dynamic_fields(
    ctx: &FileCtx<'_>,
    object: &Map<String, Value>,
    base: &str,
) -> Result<BTreeMap<String, FieldDefinition>, Diagnostic> {
    let (value, path) = ctx.value(object, base, "fields")?;
    let fields_object = ctx.object(value, &path)?;
    let mut fields = BTreeMap::new();
    let mut field_owners = BTreeMap::<FieldId, String>::new();
    for (name, raw_field) in fields_object {
        let field_path = format!("{path}.{name}");
        if !valid_field_name(name) {
            return Err(ctx.err(field_path, format!("非法字段名 {name}")));
        }
        let field = parse_field(ctx, raw_field, &field_path, name)?;
        if let Some(previous) = field_owners.insert(field.id, name.clone()) {
            return Err(ctx.err(
                format!("{field_path}.id"),
                format!("重复字段 ID {}（已由 {previous} 使用）", field.id.get()),
            ));
        }
        fields.insert(name.clone(), field);
    }
    Ok(fields)
}

fn parse_field(
    ctx: &FileCtx<'_>,
    value: &Value,
    base: &str,
    name: &str,
) -> Result<FieldDefinition, Diagnostic> {
    let object = ctx.object(value, base)?;
    ctx.check_keys(object, base, FIELD_KEYS)?;
    let id = ctx.u32(object, base, "id")?;
    if id == 0 {
        return Err(ctx.err(format!("{base}.id"), "字段 id 必须 >= 1"));
    }
    let (value_type, default, min, max) = parse_field_type(ctx, object, base)?;
    let unit = parse_unit(ctx, object, base)?;
    let audience = parse_audience(ctx, object, base)?;
    Ok(FieldDefinition {
        id: FieldId::new(id),
        name: name.to_string(),
        value_type,
        default: Some(default),
        min,
        max,
        unit,
        audience,
    })
}

fn parse_field_type(
    ctx: &FileCtx<'_>,
    object: &Map<String, Value>,
    base: &str,
) -> Result<(ValueType, FieldValue, Option<i32>, Option<i32>), Diagnostic> {
    match ctx.string(object, base, "type")? {
        "i32" => parse_i32_field(ctx, object, base),
        "bool" => parse_bool_field(ctx, object, base),
        other => Err(ctx.err(
            format!("{base}.type"),
            format!("不支持的字段类型 {other}，仅允许 i32 / bool"),
        )),
    }
}

fn parse_i32_field(
    ctx: &FileCtx<'_>,
    object: &Map<String, Value>,
    base: &str,
) -> Result<(ValueType, FieldValue, Option<i32>, Option<i32>), Diagnostic> {
    let min = optional_i32(ctx, object, base, "min")?;
    let max = optional_i32(ctx, object, base, "max")?;
    if let (Some(lo), Some(hi)) = (min, max) {
        if lo > hi {
            return Err(ctx.err(format!("{base}.max"), format!("max {hi} 小于 min {lo}")));
        }
    }
    let default = ctx.i32(object, base, "default")?;
    if min.is_some_and(|bound| default < bound) || max.is_some_and(|bound| default > bound) {
        return Err(ctx.err(
            format!("{base}.default"),
            format!("默认值 {default} 超出 min/max 范围"),
        ));
    }
    Ok((ValueType::I32, FieldValue::I32(default), min, max))
}

fn parse_bool_field(
    ctx: &FileCtx<'_>,
    object: &Map<String, Value>,
    base: &str,
) -> Result<(ValueType, FieldValue, Option<i32>, Option<i32>), Diagnostic> {
    for key in ["min", "max"] {
        if object.contains_key(key) {
            return Err(ctx.err(format!("{base}.{key}"), "bool 字段不支持范围"));
        }
    }
    Ok((
        ValueType::Bool,
        FieldValue::Bool(ctx.bool(object, base, "default")?),
        None,
        None,
    ))
}

fn optional_i32(
    ctx: &FileCtx<'_>,
    object: &Map<String, Value>,
    base: &str,
    key: &str,
) -> Result<Option<i32>, Diagnostic> {
    match object.get(key) {
        Some(value) => {
            let path = format!("{base}.{key}");
            ctx.i32_value(value, &path).map(Some)
        }
        None => Ok(None),
    }
}

fn parse_unit(
    ctx: &FileCtx<'_>,
    object: &Map<String, Value>,
    base: &str,
) -> Result<Option<String>, Diagnostic> {
    let Some(value) = object.get("unit") else {
        return Ok(None);
    };
    let path = format!("{base}.unit");
    let unit = ctx.str_value(value, &path)?;
    if unit.is_empty() {
        return Err(ctx.err(path, "unit 不能为空"));
    }
    Ok(Some(unit.to_string()))
}

fn parse_audience(
    ctx: &FileCtx<'_>,
    object: &Map<String, Value>,
    base: &str,
) -> Result<Audience, Diagnostic> {
    let Some(value) = object.get("audience") else {
        return Ok(Audience::ServerOnly);
    };
    let path = format!("{base}.audience");
    match ctx.str_value(value, &path)? {
        "server_only" => Ok(Audience::ServerOnly),
        "owner" => Ok(Audience::Owner),
        "subscribers" => Ok(Audience::Subscribers),
        other => Err(ctx.err(
            path,
            format!("未知 audience {other}，仅允许 server_only / owner / subscribers"),
        )),
    }
}

fn collect_prototypes(
    roots: &[ParsedRoot<'_>],
    components: &BTreeMap<String, ComponentDefinition>,
    host: &HostAuthorization,
    extra_visible: &dyn Fn(&str, &str) -> bool,
) -> Result<BTreeMap<String, PrototypeDefinition>, Diagnostic> {
    let mut prototypes = BTreeMap::new();
    for root in roots {
        let Some(value) = root.value.get("prototypes") else {
            continue;
        };
        let ctx = FileCtx::new(root.file);
        let items = ctx.array(value, "prototypes")?;
        for (index, item) in items.iter().enumerate() {
            let base = format!("prototypes[{index}]");
            let prototype = parse_prototype(&ctx, item, &base, components, host, extra_visible)?;
            if prototypes.contains_key(&prototype.id) {
                return Err(ctx.err(
                    format!("{base}.id"),
                    format!("重复原型 ID {}", prototype.id),
                ));
            }
            prototypes.insert(prototype.id.clone(), prototype);
        }
    }
    Ok(prototypes)
}

fn parse_prototype(
    ctx: &FileCtx<'_>,
    value: &Value,
    base: &str,
    components: &BTreeMap<String, ComponentDefinition>,
    host: &HostAuthorization,
    extra_visible: &dyn Fn(&str, &str) -> bool,
) -> Result<PrototypeDefinition, Diagnostic> {
    let object = ctx.object(value, base)?;
    if ctx.file.package == "engine" || ctx.file.package == CORE_NAMESPACE {
        return Err(ctx.err(
            format!("{base}.id"),
            format!("{} 包禁止声明原型，不能冒充宿主基础包", ctx.file.package),
        ));
    }
    ctx.check_keys(object, base, PROTOTYPE_KEYS)?;
    let id = ctx.string(object, base, "id")?;
    validate_namespaced_id(ctx, id, &format!("{base}.id"))?;
    let residence = match ctx.string(object, base, "residence")? {
        "global" => Residence::Global,
        other => {
            return Err(ctx.err(
                format!("{base}.residence"),
                format!("未知 residence {other}，仅支持 global"),
            ));
        }
    };
    let (value, path) = ctx.value(object, base, "components")?;
    let component_object = ctx.object(value, &path)?;
    let mut built = BTreeMap::new();
    for (component_id, config) in component_object {
        let config_path = format!("{path}.{component_id}");
        let Some(component) = components.get(component_id) else {
            return Err(ctx.err(config_path, format!("引用了未声明组件 {component_id}")));
        };
        let dependency_package = component_id.split_once(':').map(|(package, _)| package);
        let visible = dependency_package.is_some_and(|package| {
            package == ctx.file.package
                || (package == "engine" && host.authorizes_stable_entity_id())
                || extra_visible(&ctx.file.package, package)
        });
        if !visible {
            return Err(ctx.err(
                config_path,
                format!(
                    "当前包 {} 无权引用跨包组件 {component_id}",
                    ctx.file.package
                ),
            ));
        }
        let config_object = ctx.object(config, &config_path)?;
        let values = parse_prototype_values(ctx, component, config_object, &config_path)?;
        built.insert(component_id.clone(), PrototypeComponent { values });
    }
    Ok(PrototypeDefinition {
        id: id.to_string(),
        residence,
        components: built,
    })
}

fn parse_prototype_values(
    ctx: &FileCtx<'_>,
    component: &ComponentDefinition,
    config: &Map<String, Value>,
    base: &str,
) -> Result<BTreeMap<String, FieldValue>, Diagnostic> {
    let mut values = BTreeMap::new();
    for (field_name, raw_value) in config {
        let path = format!("{base}.{field_name}");
        let Some(field) = component.fields.get(field_name) else {
            return Err(ctx.err(path, format!("未知字段 {field_name}")));
        };
        if component.access == Access::ReadOnly {
            return Err(ctx.err(path, format!("非法写入：字段 {field_name} 为只读")));
        }
        if is_core_reserved_component(&component.id, component.type_id) {
            return Err(ctx.err(
                path,
                format!(
                    "非法写入：外部原型不得为 core 保留组件 {} 赋值",
                    component.id
                ),
            ));
        }
        values.insert(
            field_name.clone(),
            parse_prototype_value(ctx, field, raw_value, &path)?,
        );
    }
    Ok(values)
}

fn parse_prototype_value(
    ctx: &FileCtx<'_>,
    field: &FieldDefinition,
    value: &Value,
    path: &str,
) -> Result<FieldValue, Diagnostic> {
    match field.value_type {
        ValueType::I32 => {
            let number = ctx.i32_value(value, path)?;
            let out_of_range = field.min.is_some_and(|bound| number < bound)
                || field.max.is_some_and(|bound| number > bound);
            if out_of_range {
                return Err(ctx.err(path, format!("值 {number} 超出字段 min/max 范围")));
            }
            Ok(FieldValue::I32(number))
        }
        ValueType::Bool => Ok(FieldValue::Bool(ctx.bool_value(value, path)?)),
        ValueType::StableEntityId => Err(ctx.err(path, "非法写入：StableEntityId 为只读字段")),
    }
}

pub(crate) fn is_core_reserved_component(id: &str, type_id: StableTypeId) -> bool {
    id.split_once(':')
        .is_some_and(|(package, _)| package == CORE_NAMESPACE)
        || type_id.partition() == IdPartition::Core
}

pub(crate) fn validate_namespaced_id(
    ctx: &FileCtx<'_>,
    id: &str,
    path: &str,
) -> Result<(), Diagnostic> {
    let Some((package, name)) = id.split_once(':') else {
        return Err(ctx.err(path, format!("ID {id} 必须为 包名:名字")));
    };
    let valid = valid_package_name(package) && valid_decl_name(name) && package == ctx.file.package;
    if !valid {
        return Err(ctx.err(
            path,
            format!(
                "ID {id} 不属于声明包 {}，或名字不合法；禁止跨包声明或冒充 engine",
                ctx.file.package
            ),
        ));
    }
    Ok(())
}

fn valid_package_name(package: &str) -> bool {
    !package.is_empty()
        && package.len() <= 64
        && package
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
}

fn valid_decl_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_')
}

pub(crate) fn valid_field_name(name: &str) -> bool {
    valid_decl_name(name)
}
