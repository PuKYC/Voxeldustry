//! §5.4 组件声明的复制与表现视图预检。
//!
//! 视图是组件声明的可选补充文件：本模块按 API4 清单 `views` 严格匹配文件，
//! 用 [`parse_jsonc`] 解析并冻结为类型化字段视图。它不创建复制系统或采样历史，
//! 未装网络时也执行全部引用、权限、类型与显示值校验。

use std::collections::{BTreeMap, BTreeSet};

use super::compiler::{match_manifest_files, valid_field_name, ManifestFileKind};
use super::model::{Audience, ComponentDefinition, FieldValue, ValueType};
use super::parse::FileCtx;
use super::{parse_jsonc, DeclarationFile, Diagnostic, FrozenDefinition};
use crate::modding::Api4Preflight;

const ROOT_KEYS: &[&str] = &["views"];
const VIEW_KEYS: &[&str] = &["component", "replication", "presentation"];
const REPLICATION_KEYS: &[&str] = &["mode", "encoding", "fields"];
const PRESENTATION_KEYS: &[&str] = &["fields"];
const PRESENTATION_FIELD_KEYS: &[&str] = &["source", "as", "convert", "sample"];
const CONVERT_KEYS: &[&str] = &["op", "factor"];
const SAMPLE_KEYS: &[&str] = &["method"];

/// 复制策略模式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplicationMode {
    OnChange,
}

/// 复制编码方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplicationEncoding {
    Delta,
}

/// 表现字段采样方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleMethod {
    Linear,
    Step,
}

/// 视图输出的类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewValueType {
    F32,
}

/// 表现字段类型转换。首版只开放 `core:scale_f32`。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ConvertOp {
    ScaleF32 { factor: f64 },
}

/// 冻结后的复制字段视图。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplicationFieldView {
    pub name: String,
    pub value_type: ValueType,
    pub audience: Audience,
}

/// 一个组件的复制视图。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplicationView {
    pub mode: ReplicationMode,
    pub encoding: ReplicationEncoding,
    pub fields: Vec<ReplicationFieldView>,
}

/// 冻结后的表现字段视图。
#[derive(Clone, Debug, PartialEq)]
pub struct PresentationFieldView {
    pub source: String,
    pub alias: String,
    pub source_type: ValueType,
    pub display_type: ViewValueType,
    /// 继承源字段的 Audience；视图不修改声明本身。
    pub audience: Audience,
    pub convert: ConvertOp,
    pub sample: SampleMethod,
}

impl PresentationFieldView {
    /// 把权威源值换算为受检的显示值；类型不匹配或结果非有限时返回 None。
    #[must_use]
    pub fn display_value(&self, value: FieldValue) -> Option<f32> {
        match (self.source_type, self.convert, value) {
            (ValueType::I32, ConvertOp::ScaleF32 { factor }, FieldValue::I32(raw)) => {
                let scaled = f64::from(raw) * factor;
                (scaled.is_finite() && scaled.abs() <= f64::from(f32::MAX)).then_some(scaled as f32)
            }
            _ => None,
        }
    }
}

/// 一个组件的表现视图。
#[derive(Clone, Debug, PartialEq)]
pub struct PresentationView {
    pub fields: Vec<PresentationFieldView>,
}

/// 一个组件的冻结视图。
#[derive(Clone, Debug, PartialEq)]
pub struct ComponentView {
    pub component: String,
    pub replication: Option<ReplicationView>,
    pub presentation: Option<PresentationView>,
}

/// 全部组件的冻结视图集合。
#[derive(Clone, Debug, PartialEq, Default)]
pub struct FrozenViews {
    components: BTreeMap<String, ComponentView>,
}

impl FrozenViews {
    /// 按组件 ID 取视图。
    pub fn view(&self, component: &str) -> Option<&ComponentView> {
        self.components.get(component)
    }

    /// 按组件 ID 升序遍历全部视图。
    pub fn views(&self) -> impl Iterator<Item = &ComponentView> {
        self.components.values()
    }

    /// 是否没有声明任何视图。
    pub fn is_empty(&self) -> bool {
        self.components.is_empty()
    }
}

/// 未订阅时拒绝读取实体视图。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewAccessError {
    NotSubscribed,
}

impl std::fmt::Display for ViewAccessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSubscribed => write!(f, "观察者未订阅，不能读取实体视图"),
        }
    }
}

impl std::error::Error for ViewAccessError {}

/// 单机与远端共用的字段可见性判定。
#[must_use]
pub fn field_visible(audience: Audience, subscribed: bool, is_owner: bool) -> bool {
    if !subscribed {
        return false;
    }
    match audience {
        Audience::ServerOnly => false,
        Audience::Subscribers => true,
        Audience::Owner => is_owner,
    }
}

/// 按订阅/所有权过滤后的可见视图字段。
#[derive(Clone, Debug, PartialEq)]
pub struct VisibleView<'a> {
    pub component: &'a str,
    pub replication: Vec<&'a ReplicationFieldView>,
    pub presentation: Vec<&'a PresentationFieldView>,
}

/// 纯函数：按是否订阅/是否所有者过滤一个组件的可见字段。
///
/// 未订阅一律返回 [`ViewAccessError::NotSubscribed`]；`server_only` 字段永不返回。
pub fn visible_view(
    view: &ComponentView,
    subscribed: bool,
    is_owner: bool,
) -> Result<VisibleView<'_>, ViewAccessError> {
    if !subscribed {
        return Err(ViewAccessError::NotSubscribed);
    }
    let replication = view
        .replication
        .as_ref()
        .map(|replication| {
            replication
                .fields
                .iter()
                .filter(|field| field_visible(field.audience, subscribed, is_owner))
                .collect()
        })
        .unwrap_or_default();
    let presentation = view
        .presentation
        .as_ref()
        .map(|presentation| {
            presentation
                .fields
                .iter()
                .filter(|field| field_visible(field.audience, subscribed, is_owner))
                .collect()
        })
        .unwrap_or_default();
    Ok(VisibleView {
        component: &view.component,
        replication,
        presentation,
    })
}

/// 按 API4 清单严格匹配视图文件、解析并编译冻结的类型化字段视图。
pub fn compile(
    definition: &FrozenDefinition,
    preflight: &Api4Preflight,
    files: &[DeclarationFile],
) -> Result<FrozenViews, Diagnostic> {
    let ordered = match_manifest_files(preflight, files, ManifestFileKind::Views)?;
    let mut views = BTreeMap::new();
    for file in ordered {
        let ctx = FileCtx::new(file);
        let value = parse_jsonc(file)?;
        let root = ctx.object(&value, "$")?;
        ctx.check_keys(root, "", ROOT_KEYS)?;
        let (raw_views, views_path) = ctx.value(root, "", "views")?;
        let items = ctx.array(raw_views, &views_path)?;
        for (index, item) in items.iter().enumerate() {
            let base = format!("{views_path}[{index}]");
            let view = parse_component_view(&ctx, definition, item, &base)?;
            if views.contains_key(&view.component) {
                return Err(ctx.err(
                    format!("{base}.component"),
                    format!("重复组件视图 {}", view.component),
                ));
            }
            views.insert(view.component.clone(), view);
        }
    }
    Ok(FrozenViews { components: views })
}

impl Api4Preflight {
    /// 编译与预检清单严格对应的内存视图文件。
    pub fn compile_views(
        &self,
        definition: &FrozenDefinition,
        files: &[DeclarationFile],
    ) -> Result<FrozenViews, Diagnostic> {
        compile(definition, self, files)
    }
}

fn parse_component_view(
    ctx: &FileCtx<'_>,
    definition: &FrozenDefinition,
    value: &serde_json::Value,
    base: &str,
) -> Result<ComponentView, Diagnostic> {
    let object = ctx.object(value, base)?;
    ctx.check_keys(object, base, VIEW_KEYS)?;
    let component = ctx.string(object, base, "component")?;
    let component_path = format!("{base}.component");
    let Some((package, name)) = component.split_once(':') else {
        return Err(ctx.err(
            component_path,
            format!("组件 ID {component} 必须为 包名:名字"),
        ));
    };
    if package != ctx.file.package {
        return Err(ctx.err(
            component_path,
            format!(
                "首版仅允许本包声明自己的组件视图（包 {}），不能声明 {component}",
                ctx.file.package
            ),
        ));
    }
    if !valid_field_name(name) {
        return Err(ctx.err(component_path, format!("非法组件名 {name}")));
    }
    let Some(component_def) = definition.component(component) else {
        return Err(ctx.err(component_path, format!("视图引用了未声明组件 {component}")));
    };
    let replication = object
        .get("replication")
        .map(|value| parse_replication(ctx, component_def, value, &format!("{base}.replication")))
        .transpose()?;
    let presentation = object
        .get("presentation")
        .map(|value| parse_presentation(ctx, component_def, value, &format!("{base}.presentation")))
        .transpose()?;
    if replication.is_none() && presentation.is_none() {
        return Err(ctx.err(base, "视图至少需要 replication 或 presentation"));
    }
    Ok(ComponentView {
        component: component.to_string(),
        replication,
        presentation,
    })
}

fn parse_replication(
    ctx: &FileCtx<'_>,
    component: &ComponentDefinition,
    value: &serde_json::Value,
    base: &str,
) -> Result<ReplicationView, Diagnostic> {
    let object = ctx.object(value, base)?;
    ctx.check_keys(object, base, REPLICATION_KEYS)?;
    let mode = match ctx.string(object, base, "mode")? {
        "on_change" => ReplicationMode::OnChange,
        other => {
            return Err(ctx.err(format!("{base}.mode"), format!("不支持的复制模式 {other}")));
        }
    };
    let encoding = match ctx.string(object, base, "encoding")? {
        "delta" => ReplicationEncoding::Delta,
        other => {
            return Err(ctx.err(
                format!("{base}.encoding"),
                format!("不支持的复制编码 {other}"),
            ));
        }
    };
    let (value, path) = ctx.value(object, base, "fields")?;
    let items = ctx.array(value, &path)?;
    if items.is_empty() {
        return Err(ctx.err(path, "复制字段列表不能为空"));
    }
    let mut seen = BTreeSet::new();
    let mut fields = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let field_path = format!("{path}[{index}]");
        let name = ctx.str_value(item, &field_path)?;
        if !seen.insert(name) {
            return Err(ctx.err(field_path, format!("重复复制字段 {name}")));
        }
        let Some(field) = component.fields.get(name) else {
            return Err(ctx.err(field_path, format!("未知字段 {name}")));
        };
        if field.audience == Audience::ServerOnly {
            return Err(ctx.err(
                field_path,
                format!("字段 {name} 为 server_only，不能进入复制视图"),
            ));
        }
        fields.push(ReplicationFieldView {
            name: name.to_string(),
            value_type: field.value_type,
            audience: field.audience,
        });
    }
    Ok(ReplicationView {
        mode,
        encoding,
        fields,
    })
}

fn parse_presentation(
    ctx: &FileCtx<'_>,
    component: &ComponentDefinition,
    value: &serde_json::Value,
    base: &str,
) -> Result<PresentationView, Diagnostic> {
    let object = ctx.object(value, base)?;
    ctx.check_keys(object, base, PRESENTATION_KEYS)?;
    let (value, path) = ctx.value(object, base, "fields")?;
    let items = ctx.array(value, &path)?;
    if items.is_empty() {
        return Err(ctx.err(path, "表现字段列表不能为空"));
    }
    let field_names: BTreeSet<&str> = component.fields.keys().map(String::as_str).collect();
    let mut sources = BTreeSet::new();
    let mut aliases = BTreeSet::new();
    let mut fields = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let field_path = format!("{path}[{index}]");
        let field = ctx.object(item, &field_path)?;
        ctx.check_keys(field, &field_path, PRESENTATION_FIELD_KEYS)?;
        let source = ctx.string(field, &field_path, "source")?;
        let source_path = format!("{field_path}.source");
        if !sources.insert(source) {
            return Err(ctx.err(source_path, format!("重复展示字段 source {source}")));
        }
        let Some(source_field) = component.fields.get(source) else {
            return Err(ctx.err(source_path, format!("未知字段 {source}")));
        };
        if source_field.audience == Audience::ServerOnly {
            return Err(ctx.err(
                source_path,
                format!("字段 {source} 为 server_only，不能进入展示视图"),
            ));
        }
        let alias = ctx.string(field, &field_path, "as")?;
        let alias_path = format!("{field_path}.as");
        if !valid_field_name(alias) {
            return Err(ctx.err(alias_path, format!("非法别名字段名 {alias}")));
        }
        if field_names.contains(alias) || !aliases.insert(alias) {
            return Err(ctx.err(alias_path, format!("别名冲突：{alias}")));
        }
        let (convert_value, convert_path) = ctx.value(field, &field_path, "convert")?;
        let convert = parse_convert(ctx, source_field, convert_value, &convert_path)?;
        let (sample_value, sample_path) = ctx.value(field, &field_path, "sample")?;
        let sample = parse_sample(ctx, sample_value, &sample_path)?;
        fields.push(PresentationFieldView {
            source: source.to_string(),
            alias: alias.to_string(),
            source_type: source_field.value_type,
            display_type: ViewValueType::F32,
            audience: source_field.audience,
            convert,
            sample,
        });
    }
    Ok(PresentationView { fields })
}

fn parse_convert(
    ctx: &FileCtx<'_>,
    source: &super::FieldDefinition,
    value: &serde_json::Value,
    base: &str,
) -> Result<ConvertOp, Diagnostic> {
    let object = ctx.object(value, base)?;
    ctx.check_keys(object, base, CONVERT_KEYS)?;
    let op = ctx.string(object, base, "op")?;
    if op != "core:scale_f32" {
        return Err(ctx.err(format!("{base}.op"), format!("不支持的转换操作 {op}")));
    }
    let factor = match object.get("factor") {
        Some(value) => value
            .as_f64()
            .filter(|factor| factor.is_finite())
            .ok_or_else(|| ctx.err(format!("{base}.factor"), "factor 必须为有限数值"))?,
        None => {
            return Err(ctx.err(format!("{base}.factor"), "缺少必填字段 factor"));
        }
    };
    if source.value_type != ValueType::I32 {
        return Err(ctx.err(
            format!("{base}.op"),
            format!(
                "core:scale_f32 需要 i32 源字段，收到 {:?}",
                source.value_type
            ),
        ));
    }
    let mut sample_values = vec![
        source.min.unwrap_or(i32::MIN),
        source.max.unwrap_or(i32::MAX),
    ];
    if let Some(FieldValue::I32(default)) = source.default {
        sample_values.push(default);
    }
    for sample in sample_values {
        let scaled = f64::from(sample) * factor;
        if !scaled.is_finite() || scaled.abs() > f64::from(f32::MAX) {
            return Err(ctx.err(
                format!("{base}.factor"),
                format!("缩放结果非有限或超出 f32 显示范围（值 {sample} × {factor} = {scaled}）"),
            ));
        }
    }
    Ok(ConvertOp::ScaleF32 { factor })
}

fn parse_sample(
    ctx: &FileCtx<'_>,
    value: &serde_json::Value,
    base: &str,
) -> Result<SampleMethod, Diagnostic> {
    let object = ctx.object(value, base)?;
    ctx.check_keys(object, base, SAMPLE_KEYS)?;
    match ctx.string(object, base, "method")? {
        "linear" => Ok(SampleMethod::Linear),
        "step" => Ok(SampleMethod::Step),
        other => Err(ctx.err(
            format!("{base}.method"),
            format!("不支持的采样方式 {other}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::HostAuthorization;
    use crate::modding::{preflight_api4, ManifestInput};

    const ENGINE_MANIFEST: &str = include_str!("../../tests/fixtures/incubator/engine/mod.json");
    const ENGINE_IDENTITY: &str =
        include_str!("../../tests/fixtures/incubator/engine/data/identity.jsonc");
    const LAB_MANIFEST: &str = include_str!("../../tests/fixtures/incubator/lab/mod.json");
    const LAB_COMPONENTS: &str =
        include_str!("../../tests/fixtures/incubator/lab/data/components.jsonc");
    const LAB_PROTOTYPES: &str =
        include_str!("../../tests/fixtures/incubator/lab/data/prototypes.jsonc");
    const LAB_VIEWS: &str = include_str!("../../tests/fixtures/incubator/lab/views/thermal.jsonc");

    fn fixture() -> (FrozenDefinition, Api4Preflight, DeclarationFile) {
        fixture_with_components(LAB_COMPONENTS)
    }

    fn fixture_with_components(
        components: &str,
    ) -> (FrozenDefinition, Api4Preflight, DeclarationFile) {
        let preflight = preflight_api4(&[
            ManifestInput::trusted_engine("engine/mod.json", ENGINE_MANIFEST),
            ManifestInput::new("lab/mod.json", LAB_MANIFEST),
        ])
        .unwrap();
        let definition = preflight
            .compile_declarations(
                &[
                    DeclarationFile::new("engine", "data/identity.jsonc", ENGINE_IDENTITY),
                    DeclarationFile::new("lab", "data/components.jsonc", components),
                    DeclarationFile::new("lab", "data/prototypes.jsonc", LAB_PROTOTYPES),
                ],
                &HostAuthorization::with_stable_entity_id(),
            )
            .unwrap();
        let view_file = DeclarationFile::new("lab", "views/thermal.jsonc", LAB_VIEWS);
        (definition, preflight, view_file)
    }

    fn compile_views(views_json: &str) -> Result<FrozenViews, Diagnostic> {
        let (definition, preflight, _) = fixture();
        let file = DeclarationFile::new("lab", "views/thermal.jsonc", views_json);
        preflight.compile_views(&definition, &[file])
    }

    #[test]
    fn section_5_4_views_compile_to_typed_frozen_view_and_filter_by_access() {
        let (definition, preflight, view_file) = fixture();
        let before = definition.clone();
        let views = preflight.compile_views(&definition, &[view_file]).unwrap();
        assert_eq!(definition, before, "视图编译不得改变权威声明或 Audience");

        let view = views.view("lab:thermal").unwrap();
        let replication = view.replication.as_ref().unwrap();
        assert_eq!(replication.mode, ReplicationMode::OnChange);
        assert_eq!(replication.encoding, ReplicationEncoding::Delta);
        assert_eq!(replication.fields.len(), 2);
        assert_eq!(replication.fields[0].name, "current_mc");
        assert_eq!(replication.fields[0].value_type, ValueType::I32);
        assert_eq!(replication.fields[0].audience, Audience::Subscribers);
        assert_eq!(replication.fields[1].name, "target_mc");
        assert_eq!(replication.fields[1].audience, Audience::Owner);

        let presentation = view.presentation.as_ref().unwrap();
        assert_eq!(presentation.fields.len(), 2);
        let temperature = &presentation.fields[0];
        assert_eq!(temperature.source, "current_mc");
        assert_eq!(temperature.alias, "temperature_c");
        assert_eq!(temperature.source_type, ValueType::I32);
        assert_eq!(temperature.display_type, ViewValueType::F32);
        assert_eq!(temperature.audience, Audience::Subscribers);
        assert_eq!(temperature.convert, ConvertOp::ScaleF32 { factor: 0.001 });
        assert_eq!(temperature.sample, SampleMethod::Linear);
        assert_eq!(
            temperature.display_value(FieldValue::I32(20250)),
            Some(20.25)
        );
        assert_eq!(
            temperature.display_value(FieldValue::I32(20000)),
            Some(20.0)
        );
        assert_eq!(temperature.display_value(FieldValue::Bool(true)), None);
        let setpoint = &presentation.fields[1];
        assert_eq!(setpoint.alias, "setpoint_c");
        assert_eq!(setpoint.audience, Audience::Owner);
        assert_eq!(setpoint.sample, SampleMethod::Step);

        // 所有者同时具有订阅权：两个展示字段与两个复制字段都可见。
        let owner = visible_view(view, true, true).unwrap();
        assert_eq!(owner.replication.len(), 2);
        assert_eq!(owner.presentation.len(), 2);

        // 普通订阅者只能看到 subscribers 字段。
        let subscriber = visible_view(view, true, false).unwrap();
        assert_eq!(subscriber.replication.len(), 1);
        assert_eq!(subscriber.replication[0].name, "current_mc");
        assert_eq!(subscriber.presentation.len(), 1);
        assert_eq!(subscriber.presentation[0].alias, "temperature_c");

        // 所有权撤销：仍订阅但不再是所有者，owner 字段立即隐藏。
        let revoked = visible_view(view, true, false).unwrap();
        assert_eq!(revoked.presentation.len(), 1);
        assert_eq!(revoked.presentation[0].alias, "temperature_c");
        assert!(revoked
            .presentation
            .iter()
            .all(|field| field.alias != "setpoint_c"));

        // 未订阅者一律拒绝，即使带 owner 标志。
        assert_eq!(
            visible_view(view, false, true).unwrap_err(),
            ViewAccessError::NotSubscribed
        );
        assert!(!field_visible(Audience::Subscribers, false, true));
        assert!(!field_visible(Audience::ServerOnly, true, true));
        assert!(field_visible(Audience::Owner, true, true));
        assert!(!field_visible(Audience::Owner, true, false));
    }

    #[test]
    fn views_manifest_files_match_one_to_one() {
        let (definition, preflight, declared) = fixture();
        let no_engine =
            preflight_api4(&[ManifestInput::new("lab/mod.json", LAB_MANIFEST)]).unwrap();

        let error = preflight.compile_views(&definition, &[]).unwrap_err();
        assert_eq!(error.package, "lab");
        assert_eq!(error.file, "views/thermal.jsonc");
        assert_eq!(error.field, "views");
        assert!(error.message.contains("缺少"), "{error}");

        let error = preflight
            .compile_views(&definition, &[declared.clone(), declared.clone()])
            .unwrap_err();
        assert_eq!(error.field, "file");
        assert!(error.message.contains("重复"), "{error}");

        let extra = DeclarationFile::new("lab", "views/extra.jsonc", LAB_VIEWS);
        let error = preflight
            .compile_views(&definition, &[declared.clone(), extra])
            .unwrap_err();
        assert_eq!(error.file, "views/extra.jsonc");
        assert_eq!(error.field, "file");
        assert!(error.message.contains("未在清单"), "{error}");

        let engine = DeclarationFile::new("engine", "views/identity.jsonc", "{}");
        let error = no_engine
            .compile_views(&definition, &[declared, engine])
            .unwrap_err();
        assert_eq!(error.package, "engine");
        assert_eq!(error.field, "package");
        assert!(error.message.contains("宿主可信"), "{error}");
    }

    #[test]
    fn views_reject_bad_schema_references_and_conflicts() {
        let cases = [
            (
                r#"{"views":[{"component":"lab:thermal","unknown":1}]}"#,
                "views[0].unknown",
                "未知字段",
            ),
            (
                r#"{"views":[{"component":"lab:thermal"}]}"#,
                "views[0]",
                "至少需要",
            ),
            (
                r#"{"views":[{"component":"lab:missing","presentation":{"fields":[{"source":"x","as":"y","convert":{"op":"core:scale_f32","factor":1},"sample":{"method":"linear"}}]}}]}"#,
                "views[0].component",
                "未声明组件",
            ),
            (
                r#"{"views":[{"component":"other:thermal","presentation":{"fields":[{"source":"current_mc","as":"temperature_c","convert":{"op":"core:scale_f32","factor":0.001},"sample":{"method":"linear"}}]}}]}"#,
                "views[0].component",
                "本包",
            ),
            (
                r#"{"views":[{"component":"lab:thermal","replication":{"mode":"on_change","encoding":"delta","fields":["current_mc","current_mc"]}}]}"#,
                "views[0].replication.fields[1]",
                "重复",
            ),
            (
                r#"{"views":[{"component":"lab:thermal","replication":{"mode":"on_change","encoding":"delta","fields":["missing"]}}]}"#,
                "views[0].replication.fields[0]",
                "未知字段",
            ),
            (
                r#"{"views":[{"component":"lab:heater","replication":{"mode":"on_change","encoding":"delta","fields":["step_mc"]}}]}"#,
                "views[0].replication.fields[0]",
                "server_only",
            ),
            (
                r#"{"views":[{"component":"lab:heater","presentation":{"fields":[{"source":"step_mc","as":"step","convert":{"op":"core:scale_f32","factor":0.001},"sample":{"method":"linear"}}]}}]}"#,
                "views[0].presentation.fields[0].source",
                "server_only",
            ),
            (
                r#"{"views":[{"component":"lab:thermal","presentation":{"fields":[{"source":"current_mc","as":"target_mc","convert":{"op":"core:scale_f32","factor":0.001},"sample":{"method":"linear"}}]}}]}"#,
                "views[0].presentation.fields[0].as",
                "别名冲突",
            ),
            (
                r#"{"views":[{"component":"lab:thermal","presentation":{"fields":[{"source":"current_mc","as":"temperature_c","convert":{"op":"core:scale_f32","factor":0.001},"sample":{"method":"linear"}},{"source":"current_mc","as":"other","convert":{"op":"core:scale_f32","factor":0.001},"sample":{"method":"linear"}}]}}]}"#,
                "views[0].presentation.fields[1].source",
                "重复",
            ),
            (
                r#"{"views":[{"component":"lab:thermal","presentation":{"fields":[{"source":"current_mc","as":"temperature_c","convert":{"op":"core:scale_f32","factor":0.001},"sample":{"method":"linear"}},{"source":"target_mc","as":"temperature_c","convert":{"op":"core:scale_f32","factor":0.001},"sample":{"method":"linear"}}]}}]}"#,
                "views[0].presentation.fields[1].as",
                "别名冲突",
            ),
            (
                r#"{"views":[{"component":"lab:thermal","presentation":{"fields":[{"source":"current_mc","as":"temperature_c","convert":{"op":"core:unknown","factor":0.001},"sample":{"method":"linear"}}]}}]}"#,
                "views[0].presentation.fields[0].convert.op",
                "不支持",
            ),
            (
                r#"{"views":[{"component":"lab:thermal","presentation":{"fields":[{"source":"current_mc","as":"temperature_c","convert":{"op":"core:scale_f32"},"sample":{"method":"linear"}}]}}]}"#,
                "views[0].presentation.fields[0].convert.factor",
                "缺少",
            ),
            (
                r#"{"views":[{"component":"lab:heater","presentation":{"fields":[{"source":"enabled","as":"is_enabled","convert":{"op":"core:scale_f32","factor":0.001},"sample":{"method":"linear"}}]}}]}"#,
                "views[0].presentation.fields[0].source",
                "server_only",
            ),
            (
                r#"{"views":[{"component":"lab:thermal","presentation":{"fields":[{"source":"current_mc","as":"temperature_c","convert":{"op":"core:scale_f32","factor":1e308},"sample":{"method":"linear"}}]}}]}"#,
                "views[0].presentation.fields[0].convert.factor",
                "非有限",
            ),
            (
                r#"{"views":[{"component":"lab:thermal","presentation":{"fields":[{"source":"current_mc","as":"temperature_c","convert":{"op":"core:scale_f32","factor":0.001},"sample":{"method":"cubic"}}]}}]}"#,
                "views[0].presentation.fields[0].sample.method",
                "不支持",
            ),
            (
                r#"{"views":[{"component":"lab:thermal","presentation":{"fields":[{"source":"current_mc","as":"temperature_c","convert":{"op":"core:scale_f32","factor":0.001},"sample":{"method":"linear","extra":1}}]}}]}"#,
                "views[0].presentation.fields[0].sample.extra",
                "未知字段",
            ),
        ];
        for (source, field, needle) in cases {
            let error = compile_views(source).unwrap_err();
            assert_eq!(error.file, "views/thermal.jsonc", "{source}: {error}");
            assert_eq!(error.field, field, "{source}: {error}");
            assert!(
                error.message.contains(needle),
                "{source}: `{}` 应包含 `{needle}`",
                error.message
            );
        }
    }

    #[test]
    fn visible_bool_cannot_be_scaled_as_i32() {
        let components = LAB_COMPONENTS.replace(
            r#""type": "bool""#,
            r#""type": "bool", "audience": "subscribers""#,
        );
        let (definition, preflight, _) = fixture_with_components(&components);
        let file = DeclarationFile::new(
            "lab",
            "views/thermal.jsonc",
            r#"{"views":[{"component":"lab:heater","presentation":{"fields":[{"source":"enabled","as":"is_enabled","convert":{"op":"core:scale_f32","factor":0.001},"sample":{"method":"linear"}}]}}]}"#,
        );
        let error = preflight.compile_views(&definition, &[file]).unwrap_err();
        assert_eq!(error.field, "views[0].presentation.fields[0].convert.op");
        assert!(error.message.contains("i32"));
    }

    #[test]
    fn views_reject_duplicate_component_views_and_non_object_root() {
        let duplicate = r#"{
          "views": [
            {"component":"lab:thermal","replication":{"mode":"on_change","encoding":"delta","fields":["current_mc"]}},
            {"component":"lab:thermal","replication":{"mode":"on_change","encoding":"delta","fields":["target_mc"]}}
          ]
        }"#;
        let error = compile_views(duplicate).unwrap_err();
        assert_eq!(error.field, "views[1].component");
        assert!(error.message.contains("重复组件视图"), "{error}");

        let error = compile_views(r#"[{"component":"lab:thermal"}]"#).unwrap_err();
        assert_eq!(error.field, "$");
        assert!(error.message.contains("应为 JSON 对象"), "{error}");

        let trailing_commas = r#"{
          "views": [{
            "component": "lab:thermal",
            "replication": {"mode": "on_change", "encoding": "delta", "fields": ["current_mc"],},
          },],
        }"#;
        assert!(compile_views(trailing_commas).is_ok());

        let bad_duplicate_key = r#"{"views":[],"views":[]}"#;
        let error = compile_views(bad_duplicate_key).unwrap_err();
        assert!(error.message.contains("重复对象键"), "{error}");
    }
}
