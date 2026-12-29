//! `game_core` 纯数据类型 ↔ Godot `Variant` 的**机械转换**。
//!
//! 本文件里不允许出现任何业务判断：
//!
//! - 「动作名 → 通道位」的查表在 `game_core::input::raw::RawInputFrame::from_names`
//!   （装配了 mod 时走 `from_names_with_table` + 会话动作表）；
//! - 「组件 → 载荷」的翻译在 `game_core::presentation::payload::ToPresentation`；
//! - 「该不该显示」的过滤在 `game_core::presentation::sync`。
//!
//! 这里只做 `VarDictionary` / `Array<VarDictionary>` / `Packed*Array` 的组装与拆解。
//!
//! 注意（godot-rust 0.5 的强类型集合）：
//! - `Dictionary` 是 `Dictionary<K, V>`，跨 FFI 一律用别名 `VarDictionary`；
//! - `Array<Dictionary>` **非法**（`Dictionary` 缺两个泛型参数），数组里放字典
//!   只有 `Array<VarDictionary>` 这一种合法形式；
//! - `Variant` / `Array` / `Dictionary` 是 ByRef 类型，传引用（`&x`）；
//! - `u64` 没有 `ToGodot`，跨 FFI 一律用 `i64`。

use godot::builtin::{
    Array, PackedByteArray, PackedFloat32Array, PackedInt32Array, PackedInt64Array,
    PackedStringArray, VarDictionary,
};
use godot::prelude::*;

use game_core::diagnostics::{MemoryPressure, ResidencyStats, StreamingDiagnostics};
use game_core::input::control::InputSourceId;
use game_core::input::raw::RawInputFrame;
use game_core::package::ActiveModUi;
use game_core::presentation::event::{PresentationEvent, TimedPresentationEvent};
use game_core::presentation::packed;
use game_core::presentation::payload::{ExtField, ExtValue, ModFieldVis, SyncPayload};
use game_core::presentation::semantics;
use game_core::presentation::{
    Audience, FieldBatch, FieldCatalog, FieldCatalogEntry, PresentationCommand, PresentationFrame,
    SampleMethod, SampleResolution, ValueType, ViewValueType,
};
use game_core::rules::{
    Action, Attribute, RuleTraceSnapshot, TraceEntry, TraceEvent, TracePhase, TraceSubject, Trigger,
};
use game_core::spec::SessionTables;
use game_core::static_data::item;
use game_core::static_data::ObjectTables;
use game_core::voxel::StreamStats;
use game_core::world::streaming::WorldLoadReport;
use game_core::world::{ActionDiff, ModDiff, ParamDiff, RuleDiff, WorldLoadDiff};

/// 动作表 → `Array[Dictionary]`，每项 `{ name, bit, channel? }`。
///
/// 按键（默认绑定 / 改键）由 Godot 侧配置，game-core 不持有物理键。
/// `channel` 是可选键（只有归属某个输入通道的动作才有）：老脚本会忽略它。
pub fn action_table_to_variant(tables: &SessionTables) -> Array<VarDictionary> {
    let mut out: Array<VarDictionary> = Array::new();
    for (name, bit) in tables.actions().snapshot() {
        let mut row = VarDictionary::new();
        row.set("name", name);
        row.set("bit", i64::from(bit));
        if let Some(channel) = game_core::input::channel_of_action(name) {
            row.set("channel", channel.key);
        }
        out.push(&row);
    }
    out
}

/// mod 表现子种类表 → `Array[Dictionary]`，每项
/// `{ sub_kind, mod_id, name, fields: [{ key, name, vis, required_bits }] }`。
///
/// - `vis`：0 = 所有观察者可见、1 = Required（需命中 `required_bits`）、2 = 仅服务器；
/// - 数据源与当前输入共用同一会话快照；
/// - 这张表不进存档：读档时按冻结的 mod 清单重建，结果确定。
pub fn mod_payload_table_to_variant(tables: &SessionTables) -> Array<VarDictionary> {
    let mut out: Array<VarDictionary> = Array::new();
    for kind in tables.payloads().kinds() {
        let mut row = VarDictionary::new();
        row.set("sub_kind", i64::from(kind.sub_kind));
        row.set("mod_id", kind.mod_id);
        row.set("name", kind.name);
        let mut fields: Array<VarDictionary> = Array::new();
        for field in &kind.fields {
            let mut spec = VarDictionary::new();
            spec.set("key", i64::from(field.key));
            spec.set("name", field.name);
            spec.set("vis", vis_code(field.visibility));
            spec.set("required_bits", i64::from(field.required_bits));
            fields.push(&spec);
        }
        row.set("fields", &fields);
        out.push(&row);
    }
    out
}

/// Active disclosures consist only of package ids, descriptor text, and action names.
pub fn active_mod_ui_to_variant(rows: &[ActiveModUi]) -> Array<VarDictionary> {
    let mut out = Array::new();
    for ui in rows {
        let mut row = VarDictionary::new();
        row.set("id", ui.id.as_str());
        // Preserve the Unicode text verbatim (the UTF-8 decoder may strip a BOM).
        let text: Vec<char> = ui.descriptor.chars().collect();
        row.set("descriptor", &GString::from(text.as_slice()));
        let actions: Vec<_> = ui.actions.iter().map(GString::from).collect();
        row.set("actions", &PackedStringArray::from(actions.as_slice()));
        out.push(&row);
    }
    out
}

/// 可见性枚举 → Godot 侧整数编号（0/1/2，与 [mod_payload_table_to_variant] 的文档一致）。
fn vis_code(vis: ModFieldVis) -> i64 {
    match vis {
        ModFieldVis::All => 0,
        ModFieldVis::Required => 1,
        ModFieldVis::ServerOnly => 2,
    }
}

/// 输入通道表 → `Array[Dictionary]`，每项 `{ key, mask, mode, actions }`。
///
/// - `mask`：该通道全部动作位的并集（与 INPUTCAPS 的 present/available 同位域）；
/// - `mode`：建议控件形态（axis2d / button / hold / toggle），仅表现层参考；
/// - `actions`：组成该通道的动作名，供 UI 提示 / 绑定检查。
///
/// 查表与位掩码全部在 game-core（`input::input_channels`），这里只做机械搬运。
pub fn input_channels_to_variant() -> Array<VarDictionary> {
    let mut out: Array<VarDictionary> = Array::new();
    for channel in game_core::input::input_channels() {
        let mut row = VarDictionary::new();
        row.set("key", channel.key);
        row.set(
            "mask",
            game_core::input::mask_of_names(channel.actions.iter().copied()) as i64,
        );
        row.set("mode", channel.mode);
        let actions: Vec<GString> = channel
            .actions
            .iter()
            .map(|name| GString::from(*name))
            .collect();
        row.set("actions", &PackedStringArray::from(&actions[..]));
        out.push(&row);
    }
    out
}

/// 原型表 → `Array[Dictionary]`，每项 `{ prototype_id, name, version }`。
///
/// `tables` 为运行期表（含热重载 / mod 改动）；None 时回退到内嵌基础层
/// （`entity_objects.jsonc`），供 Bevy 启动完成前的查询使用。
pub fn prototype_table_to_variant(tables: Option<&ObjectTables>) -> Array<VarDictionary> {
    let embedded: ObjectTables;
    let rows: Vec<(u32, &str, u32)> = match tables {
        Some(tables) => tables.prototype_table_rows(),
        None => match game_core::static_data::load_object_tables(
            &Default::default(),
            &Default::default(),
            0,
        ) {
            Ok(loaded) => {
                embedded = loaded;
                embedded.prototype_table_rows()
            }
            // 内嵌表是编译期打包的，正常不会失败；失败时给空表，不在桥接层 panic。
            Err(_) => Vec::new(),
        },
    };
    let mut out: Array<VarDictionary> = Array::new();
    for (id, name, version) in rows {
        let mut row = VarDictionary::new();
        row.set("prototype_id", i64::from(id));
        row.set("name", name);
        row.set("version", i64::from(version));
        out.push(&row);
    }
    out
}

/// 物品定义表 → Array[Dictionary]，每项
/// { item_id, name, category, category_name, sub_category, tags, max_stack,
///   mass_grams, stack_capacity_grams, prototype_id, version }。
/// max_stack 是由质量/容量算出的兼容字段。
///
/// tags 由逻辑层统一升序输出；Godot 只做集合判断，不判断业务规则。
pub fn item_table_to_variant(tables: Option<&ObjectTables>) -> Array<VarDictionary> {
    let embedded: ObjectTables;
    let rows: Vec<item::ItemTableRow> = match tables {
        Some(tables) => tables.item_table_rows(),
        None => match game_core::static_data::load_object_tables(
            &Default::default(),
            &Default::default(),
            0,
        ) {
            Ok(loaded) => {
                embedded = loaded;
                embedded.item_table_rows()
            }
            // 内嵌表是编译期打包的，正常不会失败；失败时给空表，不在桥接层 panic。
            Err(_) => Vec::new(),
        },
    };
    let mut out: Array<VarDictionary> = Array::new();
    for row in rows {
        let mut dict = VarDictionary::new();
        dict.set("item_id", i64::from(row.item_id));
        dict.set("name", row.name.as_ref());
        dict.set("category", i64::from(row.category));
        dict.set("category_name", row.category_name);
        dict.set("sub_category", i64::from(row.sub_category));
        let tags: Vec<i32> = row.tags.iter().map(|tag| *tag as i32).collect();
        dict.set("tags", &PackedInt32Array::from(&tags[..]));
        dict.set("max_stack", i64::from(row.max_stack));
        dict.set("mass_grams", i64::from(row.mass_grams));
        dict.set("stack_capacity_grams", i64::from(row.stack_capacity_grams));
        dict.set("prototype_id", i64::from(row.prototype_id));
        dict.set("version", i64::from(row.version));
        out.push(&dict);
    }
    out
}

/// 品类表 → Array[Dictionary]，每项 { id, name }。封闭枚举，mod 不得新增。
pub fn item_category_table_to_variant() -> Array<VarDictionary> {
    let mut out: Array<VarDictionary> = Array::new();
    for (id, name) in item::item_category_table_snapshot() {
        let mut dict = VarDictionary::new();
        dict.set("id", i64::from(id));
        dict.set("name", name);
        out.push(&dict);
    }
    out
}

/// 标签表 → Array[Dictionary]，每项 { id, name, partition, source }。
pub fn item_tag_table_to_variant() -> Array<VarDictionary> {
    let mut out: Array<VarDictionary> = Array::new();
    for (id, name, partition, source) in item::item_tag_table_snapshot() {
        let mut dict = VarDictionary::new();
        dict.set("id", i64::from(id));
        dict.set("name", name);
        dict.set("partition", partition);
        dict.set("source", source);
        out.push(&dict);
    }
    out
}

/// 子品类表 → Array[Dictionary]，每项 { id, name, parent, parent_name, partition, source }。
///
/// 本期核心表为空，只固定数据形状（mod 注册入口随 ItemRegistry 后置）。
pub fn item_subcategory_table_to_variant() -> Array<VarDictionary> {
    let mut out: Array<VarDictionary> = Array::new();
    for (id, name, parent, parent_name, partition, source) in
        item::item_subcategory_table_snapshot()
    {
        let mut dict = VarDictionary::new();
        dict.set("id", i64::from(id));
        dict.set("name", name);
        dict.set("parent", i64::from(parent));
        dict.set("parent_name", parent_name);
        dict.set("partition", partition);
        dict.set("source", source);
        out.push(&dict);
    }
    out
}

/// 语义表 → `{ domain: Array[{ id, name, partition, source }] }`（mod 基石）。
///
/// 合并 `game-core` 核心表与 [`semantics::SemanticRegistry`] 的运行时注册：
/// 运行时同 id 覆盖核心名，运行时新增追加在该域末尾，mod 自定义域追加在最后。
/// `source` 为 `"core"` 或 `"mod"`；名字只用于表现层，逻辑 / 协议只认 ID。
pub fn semantic_tables_to_variant(registry: &semantics::SemanticRegistry) -> VarDictionary {
    let mut groups: Vec<(String, Array<VarDictionary>)> = Vec::new();
    for (domain, id, name, source) in registry.merged_entries() {
        let index = match groups.iter().position(|(existing, _)| *existing == domain) {
            Some(index) => index,
            None => {
                groups.push((domain, Array::new()));
                groups.len() - 1
            }
        };
        let mut row = VarDictionary::new();
        row.set("id", i64::from(id));
        row.set("name", name.as_str());
        row.set(
            "partition",
            semantics::partition_name(semantics::partition_of(id)),
        );
        row.set("source", source);
        groups[index].1.push(&row);
    }

    let mut out = VarDictionary::new();
    for (domain, rows) in groups.iter() {
        out.set(domain.as_str(), rows);
    }
    out
}

/// `get_voxel_table` 导出契约的键名（实现与单测共用，防止两边漂移）。
const VOXEL_TABLE_KEYS: [&str; 2] = ["voxel_size", "block_names"];

/// 体素渲染数据表（路径 B GPU 渲染启动时拉一次）。
///
/// **返回且仅返回**两项：
/// - `voxel_size`：单个体素边长（米，f32）；
/// - `block_names`：`PackedStringArray`，长度 256，下标 == block id，
///   值 = 方块名（未使用的 id 为空串）。Godot 侧按名字绑定方块外观资源；
///   材质 / 面材质绑定完全由 Godot 的 VoxelMaterialLibrary 负责，Rust 不感知。
///
/// 边界铁律：方块 id / 名字表在 game-core（static_data::voxel），本文件只做
/// 机械搬运；**外观与材质都不在 Rust**。
pub fn voxel_table_to_variant(tables: Option<&ObjectTables>) -> VarDictionary {
    let data = voxel_table_data(tables);
    let [key_voxel_size, key_block_names] = VOXEL_TABLE_KEYS;

    let names: Vec<GString> = data
        .block_names
        .iter()
        .map(|name| GString::from(name.as_str()))
        .collect();

    let mut out = VarDictionary::new();
    out.set(key_voxel_size, data.voxel_size);
    out.set(key_block_names, &PackedStringArray::from(&names[..]));
    out
}

/// `voxel_table_to_variant` 与 Godot 类型无关的纯数据装配。
///
/// 单独拆出来只为**脱离引擎**做单元测试（godot-rust 的 `Dictionary` /
/// `PackedByteArray` 在单元测试里不能构造：没有 Godot 引擎会 panic）。
/// 装配逻辑仍然只是搬运 game-core 的表与字节，不含业务判断。
struct VoxelTableData {
    voxel_size: f32,
    block_names: Vec<String>,
}

fn voxel_table_data(tables: Option<&ObjectTables>) -> VoxelTableData {
    use game_core::static_data::voxel::{block_name, VOXEL_SIZE_METERS};

    // block id -> 名字；未使用的 id 导出空串（Godot 侧按空名跳过）。
    // 运行期表只填 <=255 的槽位；mod 新增的命名空间方块 id >= 10000，不进调色板。
    let block_names: Vec<String> = match tables {
        Some(tables) => {
            let mut names = vec![String::new(); 256];
            for block in tables.blocks() {
                if let Some(id) = block.block_id() {
                    names[id as usize] = block.name.clone();
                }
            }
            names
        }
        None => (0..=u8::MAX)
            .map(|id| block_name(id).map_or_else(String::new, String::from))
            .collect(),
    };

    VoxelTableData {
        voxel_size: VOXEL_SIZE_METERS as f32,
        block_names,
    }
}

/// `PackedStringArray` → `Vec<String>`（Godot → Rust 的第一段搬运）。
///
/// `PackedArray` 没有 `iter_shared()`，只能 `to_vec()` / `as_slice()`。
pub fn packed_strings_to_vec(value: &PackedStringArray) -> Vec<String> {
    value.to_vec().iter().map(String::from).collect()
}

/// 借用视图（写成自由函数而不是闭包，生命周期才能被正确推导）。
fn as_strs(items: &[String]) -> Vec<&str> {
    items.iter().map(String::as_str).collect()
}

/// 组装一帧原始输入。
///
/// 名字查表、未知名字收集、轴值量化全部由
/// [`RawInputFrame::from_names`]（`game_core`）完成。
#[allow(clippy::too_many_arguments)]
pub fn build_raw_input_frame(
    tables: &SessionTables,
    held: &PackedStringArray,
    pressed: &PackedStringArray,
    released: &PackedStringArray,
    move_axis: Vector2,
    look_delta: Vector2,
    render_clock_ms: u64,
    seq: u64,
) -> (RawInputFrame, Vec<String>) {
    let held = packed_strings_to_vec(held);
    let pressed = packed_strings_to_vec(pressed);
    let released = packed_strings_to_vec(released);

    RawInputFrame::from_names_with_table(
        tables.actions().table(),
        as_strs(&held),
        as_strs(&pressed),
        as_strs(&released),
        (move_axis.x, move_axis.y),
        (look_delta.x, look_delta.y),
        seq,
        render_clock_ms,
    )
}

/// 输入源 ID 包装（Godot 侧只传一个整数）。
pub fn source_id_from_i64(value: i64) -> InputSourceId {
    InputSourceId(u64::try_from(value).unwrap_or(1))
}

/// 表现帧 → `Dictionary`。
///
/// ```text
/// { session, seq, tick, render_clock_ms, timestep_ms, commands: [ { kind, ... } ] }
/// ```
///
/// alpha 不在帧里：Godot 每帧用 `BevyAppManager.render_alpha()` 在真正的
/// 渲染时刻采样（见 `game_core::presentation::sample_alpha`）。
pub fn frame_to_dictionary(frame: &PresentationFrame) -> VarDictionary {
    let mut commands: Array<VarDictionary> = Array::new();
    for command in frame.commands.iter() {
        commands.push(&command_to_dictionary(command));
    }

    let mut out = VarDictionary::new();
    out.set("session", frame.session as i64);
    out.set("seq", frame.seq as i64);
    out.set("tick", i64::from(frame.tick));
    out.set("render_clock_ms", frame.render_clock_ms as i64);
    out.set("timestep_ms", frame.timestep_ms);
    out.set("commands", &commands);
    out
}

fn command_to_dictionary(command: &PresentationCommand) -> VarDictionary {
    let mut out = VarDictionary::new();
    out.set("kind", command.kind_str());

    match command {
        PresentationCommand::Attach { id } => {
            out.set("id", id.0 as i64);
        }
        PresentationCommand::Add { id, payload } | PresentationCommand::Update { id, payload } => {
            out.set("id", id.0 as i64);
            out.set("payload", &payload_to_dictionary(payload));
        }
        PresentationCommand::Remove { id, kind } => {
            out.set("id", id.0 as i64);
            out.set("payload_kind", kind.as_str());
        }
        PresentationCommand::Detach { id } | PresentationCommand::Despawn { id } => {
            out.set("id", id.0 as i64);
        }
    }

    out
}

// ─────────────── 通用批量表现字段桥（目录 / 批量采样结果的机械转换） ───────────────
//
// 授权过滤、短 ID 分配、采样/插值、撤权重置全部在 game-engine/game-core；本文件只把
// 纯数据原样搬成 Godot Variant，不做任何玩法分支或二次插值。

fn field_value_type_code(value_type: ValueType) -> i64 {
    match value_type {
        ValueType::I32 => 0,
        ValueType::Bool => 1,
        ValueType::StableEntityId => 2,
    }
}

fn field_display_type_code(display_type: ViewValueType) -> i64 {
    match display_type {
        ViewValueType::F32 => 0,
    }
}

fn field_audience_code(audience: Audience) -> i64 {
    match audience {
        Audience::ServerOnly => 0,
        Audience::Owner => 1,
        Audience::Subscribers => 2,
    }
}

fn field_sample_code(sample: SampleMethod) -> i64 {
    match sample {
        SampleMethod::Linear => 0,
        SampleMethod::Step => 1,
    }
}

fn field_resolution_code(resolution: SampleResolution) -> i64 {
    match resolution {
        SampleResolution::Exact => 0,
        SampleResolution::Interpolated => 1,
        SampleResolution::Stepped => 2,
        SampleResolution::Held => 3,
    }
}

/// 单一授权短目录条目 → 纯数据契约（便于无 Godot 运行时的单测锁死键与编码）。
#[derive(Debug, PartialEq)]
struct FieldCatalogEntryContract {
    short_id: i64,
    component: String,
    component_type_id: i64,
    source_field_id: i64,
    source_name: String,
    alias: String,
    source_type: i64,
    display_type: i64,
    source_unit: String,
    audience: i64,
    sample: i64,
}

fn field_entry_contract(entry: &FieldCatalogEntry) -> FieldCatalogEntryContract {
    FieldCatalogEntryContract {
        short_id: i64::from(entry.short_id.get()),
        component: entry.component.clone(),
        component_type_id: i64::from(entry.component_type_id.get()),
        source_field_id: i64::from(entry.source_field_id.get()),
        source_name: entry.source_name.clone(),
        alias: entry.alias.clone(),
        source_type: field_value_type_code(entry.source_type),
        display_type: field_display_type_code(entry.display_type),
        source_unit: entry.source_unit.clone().unwrap_or_default(),
        audience: field_audience_code(entry.audience),
        sample: field_sample_code(entry.sample),
    }
}

/// 授权短目录 → 纯数据契约。
#[derive(Debug, PartialEq)]
struct FieldCatalogContract {
    version: i64,
    public_catalog_version: i64,
    fields: Vec<FieldCatalogEntryContract>,
}

fn field_catalog_contract(catalog: &FieldCatalog) -> FieldCatalogContract {
    let public_version = catalog.public_catalog_version();
    FieldCatalogContract {
        version: i64::from(catalog.version().get()),
        public_catalog_version: public_version
            .map_or(-1, |version| rule_trace_u64_to_i64(version.get())),
        // 只有从逐连接授权公共目录构造的短目录才能跨到 Godot；冻结全目录（无公共
        // 版本）即使误传也失败关闭为空字段，绝不泄漏其中的私有别名。
        fields: if public_version.is_some() {
            catalog.entries().iter().map(field_entry_contract).collect()
        } else {
            Vec::new()
        },
    }
}

/// 授权短目录 → `Dictionary`。
///
/// ```text
/// { version, public_catalog_version,
///   fields: [ { short_id, component, component_type_id, source_field_id,
///               source_name, alias, source_type, display_type, source_unit,
///               audience, sample } ] }
/// ```
///
/// `public_catalog_version == -1` 表示目录未绑定逐连接公共目录（或已失败关闭）。
pub fn field_catalog_to_dictionary(catalog: &FieldCatalog) -> VarDictionary {
    let contract = field_catalog_contract(catalog);
    let mut out = VarDictionary::new();
    out.set("version", contract.version);
    out.set("public_catalog_version", contract.public_catalog_version);
    let mut fields: Array<VarDictionary> = Array::new();
    for entry in &contract.fields {
        let mut row = VarDictionary::new();
        row.set("short_id", entry.short_id);
        row.set("component", entry.component.as_str());
        row.set("component_type_id", entry.component_type_id);
        row.set("source_field_id", entry.source_field_id);
        row.set("source_name", entry.source_name.as_str());
        row.set("alias", entry.alias.as_str());
        row.set("source_type", entry.source_type);
        row.set("display_type", entry.display_type);
        row.set("source_unit", entry.source_unit.as_str());
        row.set("audience", entry.audience);
        row.set("sample", entry.sample);
        fields.push(&row);
    }
    out.set("fields", &fields);
    out
}

#[derive(Debug, PartialEq)]
struct FieldSampleContract {
    entity: i64,
    field: i64,
    generation: i64,
    value: f32,
    resolution: i64,
}

#[derive(Debug, PartialEq)]
struct ExpiredFieldContract {
    entity: i64,
    field: i64,
    generation: i64,
}

/// 批量采样结果 → 纯数据契约。
#[derive(Debug, PartialEq)]
struct FieldBatchContract {
    observer: i64,
    session: i64,
    catalog_version: i64,
    public_catalog_version: i64,
    render_tick: f64,
    samples: Vec<FieldSampleContract>,
    expired: Vec<ExpiredFieldContract>,
}

fn field_batch_contract(batch: &FieldBatch) -> FieldBatchContract {
    FieldBatchContract {
        observer: rule_trace_u64_to_i64(batch.observer.get()),
        session: batch
            .session
            .map_or(-1, |session| rule_trace_u64_to_i64(session.get())),
        catalog_version: i64::from(batch.catalog_version.get()),
        public_catalog_version: batch
            .public_catalog_version
            .map_or(-1, |version| rule_trace_u64_to_i64(version.get())),
        render_tick: batch.render_tick,
        samples: batch
            .samples
            .iter()
            .map(|sample| FieldSampleContract {
                entity: rule_trace_u64_to_i64(sample.entity.0),
                field: i64::from(sample.field.get()),
                generation: rule_trace_u64_to_i64(sample.generation.get()),
                value: sample.value,
                resolution: field_resolution_code(sample.resolution),
            })
            .collect(),
        expired: batch
            .expired
            .iter()
            .map(|field| ExpiredFieldContract {
                entity: rule_trace_u64_to_i64(field.entity.0),
                field: i64::from(field.field.get()),
                generation: rule_trace_u64_to_i64(field.generation.get()),
            })
            .collect(),
    }
}

/// 批量字段采样结果 → `Dictionary`。
///
/// ```text
/// { observer, session, catalog_version, public_catalog_version, render_tick,
///   samples: [ { entity, field, generation, value, resolution } ],
///   expired: [ { entity, field, generation } ] }
/// ```
///
/// `session == -1` 表示断线/未握手；值已由 Rust 解析完成，Godot 不得二次插值。
pub fn field_batch_to_dictionary(batch: &FieldBatch) -> VarDictionary {
    let contract = field_batch_contract(batch);
    let mut out = VarDictionary::new();
    out.set("observer", contract.observer);
    out.set("session", contract.session);
    out.set("catalog_version", contract.catalog_version);
    out.set("public_catalog_version", contract.public_catalog_version);
    out.set("render_tick", contract.render_tick);
    let mut samples: Array<VarDictionary> = Array::new();
    for sample in &contract.samples {
        let mut row = VarDictionary::new();
        row.set("entity", sample.entity);
        row.set("field", sample.field);
        row.set("generation", sample.generation);
        row.set("value", sample.value);
        row.set("resolution", sample.resolution);
        samples.push(&row);
    }
    out.set("samples", &samples);
    let mut expired: Array<VarDictionary> = Array::new();
    for field in &contract.expired {
        let mut row = VarDictionary::new();
        row.set("entity", field.entity);
        row.set("field", field.field);
        row.set("generation", field.generation);
        expired.push(&row);
    }
    out.set("expired", &expired);
    out
}

/// 表现载荷 → `VarDictionary`（**兼容通道，不承诺扩展**）。
///
/// 边界（b）：
/// - 主推通道是 GPF1 packed（`FrameStreams` SoA），新载荷**只保证**走那里；
/// - 本 `match` **故意不写 `_ =>` 兜底**：新增载荷时编译器会强制在这里补一个
///   分支。按策略补「显式不支持」（`godot_warn!` / 置空）即可，不必实现真正的
///   `VarDictionary` 组装。
fn payload_to_dictionary(payload: &SyncPayload) -> VarDictionary {
    let mut out = VarDictionary::new();
    out.set("type", payload.type_name());

    match payload {
        SyncPayload::Prototype(value) => {
            out.set("value", i64::from(value.0));
        }

        SyncPayload::Camera(value) => {
            out.set("yaw", value.yaw);
            out.set("pitch", value.pitch);
        }

        SyncPayload::RawVoxels(_) => {
            // 原始体素 halo 只走 GPF1 紧凑通道（Godot 侧调 gdext mesher 现算）；
            // Dictionary 兼容通道不支持。
        }

        SyncPayload::RawVoxelGroups(_) => {
            // 原始体素分组同样只走 GPF1 紧凑通道（Godot 侧合并 MultiMesh）；
            // Dictionary 兼容通道不支持。
        }

        SyncPayload::InputCaps(value) => {
            // u64 没有 ToGodot，按位转 i64（掩码只用低位，语义不变）。
            out.set("present", value.present as i64);
            out.set("available", value.available as i64);
            out.set("source", value.source as i64);
            out.set("local", value.local);
            out.set("look", value.look);
        }

        SyncPayload::Transform(sample) => {
            // `PackedArray` 是 ByRef 类型，必须传引用（`&x`）。
            // 下发插值两端点，Godot 在渲染时刻按帧上的 `alpha` 采样。
            out.set(
                "prev_position",
                &PackedFloat32Array::from(&sample.prev.position[..]),
            );
            out.set("prev_yaw", sample.prev.yaw);
            out.set(
                "curr_position",
                &PackedFloat32Array::from(&sample.curr.position[..]),
            );
            out.set("curr_yaw", sample.curr.yaw);
            out.set(
                "correction",
                &PackedFloat32Array::from(&sample.curr.correction[..]),
            );
        }
        SyncPayload::Presentation(value) => {
            out.set("locomotion_state", i64::from(value.locomotion_state));
            out.set("action_state", i64::from(value.action_state));
            let tags: Vec<i32> = value.overlay_tags.iter().map(|tag| *tag as i32).collect();
            out.set("overlay_tags", &PackedInt32Array::from(&tags[..]));
        }
        SyncPayload::Health(value) => {
            out.set("current", value.current);
            out.set("max", value.max);
        }
        SyncPayload::Visibility(value) => {
            out.set("visible", value.visible);
        }
        SyncPayload::Interaction(value) => {
            out.set("action", i64::from(value.action.0));
            out.set("enabled", value.enabled);
            // 目标类型：0 = 无、1 = 实体、2 = 方块（见 game-core 的
            // INTERACTION_TARGET_* 常量）。
            out.set("target", i64::from(value.target));
        }
        SyncPayload::VoxelTarget(value) => {
            out.set("active", value.active);
            for (key, [x, y, z]) in [
                ("origin", value.origin),
                ("edge_x", value.edge_x),
                ("edge_y", value.edge_y),
                ("edge_z", value.edge_z),
            ] {
                out.set(key, Vector3::new(x, y, z));
            }
        }
        SyncPayload::Extension(value) => {
            // 兼容通道：整袋字段 → Array[{ key, tag, value }]；tag 与 GPF1 线格式一致
            // （0=i32、1=bool、2=tags），value 分别装 int / bool / PackedInt32Array。
            out.set("fields", &ext_fields_to_array(value.fields()));
        }
        SyncPayload::Custom(value) => {
            // 兼容通道：整包 → { groups: [ { sub_kind, fields: [ { key, tag, value } ] } ] }。
            // 组序 / 字段序已由 CustomPayload 规范化为升序，tag 语义与扩展袋一致。
            let mut groups: Array<VarDictionary> = Array::new();
            for group in value.groups() {
                let mut row = VarDictionary::new();
                row.set("sub_kind", i64::from(group.sub_kind));
                row.set("fields", &ext_fields_to_array(&group.fields));
                groups.push(&row);
            }
            out.set("groups", &groups);
        }
    }

    out
}

/// 扩展字段 → `Array[Dictionary]`，每项 `{ key, tag, value }`。
///
/// tag 与 GPF1 线格式一致（0=i32、1=bool、2=tags）：扩展袋与 mod 表现载荷共用，
/// 避免两处各维护一份 tag 语义。
fn ext_fields_to_array(fields: &[ExtField]) -> Array<VarDictionary> {
    let mut out: Array<VarDictionary> = Array::new();
    for field in fields {
        let mut row = VarDictionary::new();
        row.set("key", i64::from(field.key));
        match &field.value {
            ExtValue::I32(v) => {
                row.set("tag", 0i64);
                row.set("value", i64::from(*v));
            }
            ExtValue::Bool(value) => {
                row.set("tag", 1i64);
                row.set("value", *value);
            }
            ExtValue::Tags(tags) => {
                row.set("tag", 2i64);
                let packed: Vec<i32> = tags.iter().map(|tag| *tag as i32).collect();
                row.set("value", &PackedInt32Array::from(&packed[..]));
            }
        }
        out.push(&row);
    }
    out
}

/// 表现事件 → `Array[Dictionary]`（保序）。
pub fn events_to_array(events: &[TimedPresentationEvent]) -> Array<VarDictionary> {
    let mut out: Array<VarDictionary> = Array::new();
    for timed in events {
        let event = &timed.event;
        let mut row = VarDictionary::new();
        row.set("type", event.kind_str());
        row.set("id", event.entity().0 as i64);
        row.set("tick", i64::from(timed.tick));

        match event {
            PresentationEvent::PlaySound {
                sound, position, ..
            } => {
                row.set("sound", i64::from(sound.0));
                row.set("position", &PackedFloat32Array::from(&position[..]));
            }
            PresentationEvent::TriggerAnim { anim, speed, .. } => {
                row.set("anim", i64::from(anim.0));
                row.set("speed", *speed);
            }
            PresentationEvent::SpawnVfx { vfx, position, .. } => {
                row.set("vfx", i64::from(vfx.0));
                row.set("position", &PackedFloat32Array::from(&position[..]));
            }
            PresentationEvent::DamagePopup { amount, .. } => {
                row.set("amount", i64::from(*amount));
            }
        }

        out.push(&row);
    }
    out
}

// ─────────────── GPF1 二进制打包帧解析（SoA 快通道） ───────────────
//
// 布局知识全部在 game-core::presentation::packed；本文件只做
// 「纯数据 → Godot Packed 数组 / Dictionary」的机械搬运。

/// 把 u64 序列转成 Godot 的 PackedInt64Array（gdext 无 u64 数组）。
fn u64_to_packed(values: &[u64]) -> PackedInt64Array {
    let converted: Vec<i64> = values.iter().map(|value| *value as i64).collect();
    PackedInt64Array::from(&converted[..])
}

/// 把 u32 序列转成 Godot 的 PackedInt64Array。
fn u32_to_packed(values: &[u32]) -> PackedInt64Array {
    let converted: Vec<i64> = values.iter().map(|value| i64::from(*value)).collect();
    PackedInt64Array::from(&converted[..])
}

/// 只解析打包帧头部 → 小 Dictionary（O(1)、不构造命令）。
///
/// 键：session / seq / tick / render_clock_ms / timestep_ms / command_count。
pub fn packed_header_to_dictionary(data: &PackedByteArray) -> VarDictionary {
    let mut out = VarDictionary::new();
    match packed::decode_header(data.as_slice()) {
        Ok(header) => {
            out.set("session", header.session as i64);
            out.set("seq", header.seq as i64);
            out.set("tick", i64::from(header.tick));
            out.set("render_clock_ms", header.render_clock_ms as i64);
            out.set("timestep_ms", header.timestep_ms);
            out.set("command_count", i64::from(header.command_count));
        }
        Err(error) => {
            godot_warn!("[presentation_bridge] 打包帧头部解析失败：{error}");
        }
    }
    out
}

/// 解析打包帧 → **SoA 平行数组**（主推快通道）。
///
/// 返回的 Dictionary：
/// - 元数据：session / seq / tick / render_clock_ms / timestep_ms / command_count
/// - 每命令一条：kinds / entity_ids / prototype_ids / payload_kinds
/// - 载荷池：f32_pool / i32_pool，配合 f32_offsets/f32_counts、i32_offsets/i32_counts
///
/// GDScript 一次取出 Packed 数组后按下标索引，**不产生每实体的 Dictionary**。
pub fn packed_frame_to_streams(data: &PackedByteArray) -> VarDictionary {
    let mut out = VarDictionary::new();
    match packed::decode_streams::<SyncPayload>(data.as_slice()) {
        Ok((header, streams)) => {
            out.set("session", header.session as i64);
            out.set("seq", header.seq as i64);
            out.set("tick", i64::from(header.tick));
            out.set("render_clock_ms", header.render_clock_ms as i64);
            out.set("timestep_ms", header.timestep_ms);
            out.set("command_count", i64::from(header.command_count));

            let kinds: Vec<i32> = streams.kinds.iter().map(|k| i32::from(*k)).collect();
            out.set("kinds", &PackedInt32Array::from(&kinds[..]));
            out.set("entity_ids", &u64_to_packed(&streams.entity_ids));
            let payload_kinds: Vec<i32> = streams
                .payload_kinds
                .iter()
                .map(|k| i32::from(*k))
                .collect();
            out.set("payload_kinds", &PackedInt32Array::from(&payload_kinds[..]));

            out.set("f32_offsets", &u32_to_packed(&streams.f32_offsets));
            out.set("f32_counts", &u32_to_packed(&streams.f32_counts));
            out.set("i32_offsets", &u32_to_packed(&streams.i32_offsets));
            out.set("i32_counts", &u32_to_packed(&streams.i32_counts));
            out.set("f32_pool", &PackedFloat32Array::from(&streams.f32_pool[..]));
            out.set("i32_pool", &PackedInt64Array::from(&streams.i32_pool[..]));
        }
        Err(error) => {
            godot_warn!("[presentation_bridge] 打包帧解析失败：{error}");
        }
    }
    out
}

/// 解析打包帧 → 完整 Dictionary（兼容旧通道，逐命令构造）。
///
/// 用于 A/B 对比与旧脚本回退；解析失败返回空 Dictionary 并 warning。
pub fn packed_frame_to_dictionary(data: &PackedByteArray) -> VarDictionary {
    match packed::decode_frame::<SyncPayload>(data.as_slice()) {
        Ok((header, commands)) => {
            let frame = packed::assemble_frame::<SyncPayload>(header, commands);
            frame_to_dictionary(&frame)
        }
        Err(error) => {
            godot_warn!("[presentation_bridge] 打包帧解析失败：{error}");
            VarDictionary::new()
        }
    }
}

// ─────────────── 流式 / 驻留诊断快照（跨线程只读） ───────────────

/// 流式 / 驻留诊断快照 → `Dictionary`。
///
/// ```text
/// {
///   stream:    { queued, pending, loaded_from_store, generated, proposed, unloaded,
///                pending_unloads, render_groups, staged },
///   residency: { none_chunks, data_chunks, render_chunks, deferred_upgrades, awaiting_entities },
///   memory:    { used_nodes, capacity_nodes, fill_percent },
/// }
/// ```
///
/// 未装配的层给**空字典**而不是全 0 的字典：0 是合法统计值（例如刚启动时
/// `render_groups == 0`），只有空字典才表示「这层没跑」。
///
/// 数值语义见 `game_core::voxel::StreamStats` / `game_engine::residency::ResidencyStats`；
/// 本函数只做机械搬运（u64 / usize 一律转 i64）。
pub fn streaming_diagnostics_to_dictionary(snapshot: &StreamingDiagnostics) -> VarDictionary {
    let mut out = VarDictionary::new();
    out.set(
        "stream",
        &stream_stats_to_dictionary(snapshot.stream.as_ref()),
    );
    out.set(
        "residency",
        &residency_stats_to_dictionary(snapshot.residency.as_ref()),
    );
    out.set(
        "memory",
        &memory_pressure_to_dictionary(snapshot.memory.as_ref()),
    );
    out.set(
        "world",
        &world_load_report_to_dictionary(snapshot.world.as_ref()),
    );
    // 缺失时给 -1：0 是「没有任何编辑」的合法值，不能拿它表示「没装配」。
    out.set(
        "edited_chunks",
        snapshot.edited_chunks.map_or(-1, |count| count as i64),
    );
    // u64 按位塞进 i64：Godot 只有 64 位有符号整数，比较时也按位比。
    out.set(
        "checksum",
        snapshot.checksum.map_or(-1, |checksum| checksum as i64),
    );
    out
}

/// 只读打开的装配差异 → Dictionary；没有差异或不是只读会话时返回空字典。
///
/// 结构：
///   mods:    [{ kind: "missing"|"extra"|"version", id, saved_version, current_version }]
///   plugins: { missing: [], extra: [], order_changed: bool, saved: [], current: [] }
///   actions: [{ kind: "missing"|"extra"|"changed", name, saved_action, current_action,
///               saved_channel_bit, current_channel_bit }]
///   params:  [{ kind: "missing"|"extra"|"changed", key, saved_value, current_value,
///               saved_ty, current_ty, saved_scale, current_scale }]
///   rules:   { saved_identity, current_identity, saved_rules, current_rules,
///              saved_step_nanos, current_step_nanos, saved_survival, current_survival,
///              identity_changed, rules_changed, step_changed, survival_changed,
///              modules, modules_available, modules_fallback,
///              rule_changes, rule_changes_available, rule_changes_fallback }
///            modules: [{ id, saved_schema, current_schema,
///                        saved_fingerprint, current_fingerprint, changed }]
///            rule_changes: [{ rule, field, kind, saved, current,
///                             saved_present, current_present }]
///
/// 不适用的字段用 -1（Godot 只有 i64；动作 ID / 参数值都非负）。
/// params 只包含世界参数：Debug 参数不落盘，没有可比对的存档值。
/// rules 始终输出：缺失字符串为 ""、缺失步长 / 生存开关为 -1。
pub fn world_load_diff_to_dictionary(diff: Option<&WorldLoadDiff>) -> VarDictionary {
    let mut out = VarDictionary::new();
    let Some(diff) = diff else {
        return out;
    };

    let mut mods: Array<VarDictionary> = Array::new();
    for entry in &diff.mods {
        let mut row = VarDictionary::new();
        match entry {
            ModDiff::Missing { id, saved_version } => {
                row.set("kind", "missing");
                row.set("id", id.as_str());
                row.set("saved_version", i64::from(*saved_version));
                row.set("current_version", -1);
            }
            ModDiff::Extra {
                id,
                current_version,
            } => {
                row.set("kind", "extra");
                row.set("id", id.as_str());
                row.set("saved_version", -1);
                row.set("current_version", i64::from(*current_version));
            }
            ModDiff::VersionMismatch { id, saved, current } => {
                row.set("kind", "version");
                row.set("id", id.as_str());
                row.set("saved_version", i64::from(*saved));
                row.set("current_version", i64::from(*current));
            }
        }
        mods.push(&row);
    }
    out.set("mods", &mods);

    let mut plugins = VarDictionary::new();
    plugins.set("missing", &string_array(&diff.plugins.missing));
    plugins.set("extra", &string_array(&diff.plugins.extra));
    plugins.set("order_changed", diff.plugins.order_changed);
    plugins.set("saved", &string_array(&diff.plugins.saved));
    plugins.set("current", &string_array(&diff.plugins.current));
    out.set("plugins", &plugins);

    let mut actions: Array<VarDictionary> = Array::new();
    for entry in &diff.actions {
        let mut row = VarDictionary::new();
        match entry {
            ActionDiff::Missing {
                name,
                action,
                channel_bit,
            } => {
                row.set("kind", "missing");
                row.set("name", name.as_str());
                row.set("saved_action", i64::from(*action));
                row.set("saved_channel_bit", i64::from(*channel_bit));
                row.set("current_action", -1);
                row.set("current_channel_bit", -1);
            }
            ActionDiff::Extra {
                name,
                action,
                channel_bit,
            } => {
                row.set("kind", "extra");
                row.set("name", name.as_str());
                row.set("saved_action", -1);
                row.set("saved_channel_bit", -1);
                row.set("current_action", i64::from(*action));
                row.set("current_channel_bit", i64::from(*channel_bit));
            }
            ActionDiff::Changed {
                name,
                saved_action,
                saved_channel_bit,
                current_action,
                current_channel_bit,
            } => {
                row.set("kind", "changed");
                row.set("name", name.as_str());
                row.set("saved_action", i64::from(*saved_action));
                row.set("saved_channel_bit", i64::from(*saved_channel_bit));
                row.set("current_action", i64::from(*current_action));
                row.set("current_channel_bit", i64::from(*current_channel_bit));
            }
        }
        actions.push(&row);
    }
    out.set("actions", &actions);

    let mut params: Array<VarDictionary> = Array::new();
    for entry in &diff.params {
        let mut row = VarDictionary::new();
        match entry {
            ParamDiff::Missing { record } => {
                row.set("kind", "missing");
                row.set("key", record.key.as_str());
                row.set("saved_value", record.value);
                row.set("current_value", 0);
                row.set("saved_ty", i64::from(record.ty));
                row.set("current_ty", -1);
                row.set("saved_scale", i64::from(record.scale));
                row.set("current_scale", -1);
            }
            ParamDiff::Extra { record } => {
                row.set("kind", "extra");
                row.set("key", record.key.as_str());
                row.set("saved_value", 0);
                row.set("current_value", record.value);
                row.set("saved_ty", -1);
                row.set("current_ty", i64::from(record.ty));
                row.set("saved_scale", -1);
                row.set("current_scale", i64::from(record.scale));
            }
            ParamDiff::Changed { saved, current } => {
                row.set("kind", "changed");
                row.set("key", saved.key.as_str());
                row.set("saved_value", saved.value);
                row.set("current_value", current.value);
                row.set("saved_ty", i64::from(saved.ty));
                row.set("current_ty", i64::from(current.ty));
                row.set("saved_scale", i64::from(saved.scale));
                row.set("current_scale", i64::from(current.scale));
            }
        }
        params.push(&row);
    }
    out.set("params", &params);

    out.set("rules", &rule_diff_to_dictionary(&diff.rules));

    out
}

/// `RuleDiff` 的纯数据契约（与 Godot 类型无关，供脱离引擎的单测锁死）。
#[derive(Debug, PartialEq, Eq)]
struct RuleDiffContract {
    saved_identity: String,
    current_identity: String,
    saved_rules: String,
    current_rules: String,
    saved_step_nanos: i64,
    current_step_nanos: i64,
    saved_survival: i64,
    current_survival: i64,
    identity_changed: bool,
    rules_changed: bool,
    step_changed: bool,
    survival_changed: bool,
    modules: Vec<ModuleDiffContract>,
    modules_available: bool,
    modules_fallback: String,
    rule_changes: Vec<RuleFieldDiffContract>,
    rule_changes_available: bool,
    rule_changes_fallback: String,
}

#[derive(Debug, PartialEq, Eq)]
struct ModuleDiffContract {
    id: String,
    saved_schema: i64,
    current_schema: i64,
    saved_fingerprint: String,
    current_fingerprint: String,
    changed: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct RuleFieldDiffContract {
    rule: String,
    field: String,
    kind: String,
    saved: String,
    current: String,
    saved_present: bool,
    current_present: bool,
}

fn rule_step_nanos_to_i64(value: Option<u64>) -> i64 {
    value.map_or(-1, |nanos| i64::try_from(nanos).unwrap_or(i64::MAX))
}

fn rule_survival_to_i64(value: Option<bool>) -> i64 {
    match value {
        None => -1,
        Some(false) => 0,
        Some(true) => 1,
    }
}

fn rule_schema_to_i64(value: Option<u16>) -> i64 {
    value.map_or(-1, i64::from)
}

fn rule_diff_contract(rules: &RuleDiff) -> RuleDiffContract {
    RuleDiffContract {
        saved_identity: rules.saved_identity.clone().unwrap_or_default(),
        current_identity: rules.current_identity.clone().unwrap_or_default(),
        saved_rules: rules.saved_rules.clone().unwrap_or_default(),
        current_rules: rules.current_rules.clone().unwrap_or_default(),
        saved_step_nanos: rule_step_nanos_to_i64(rules.saved_step_nanos),
        current_step_nanos: rule_step_nanos_to_i64(rules.current_step_nanos),
        saved_survival: rule_survival_to_i64(rules.saved_survival),
        current_survival: rule_survival_to_i64(rules.current_survival),
        identity_changed: rules.identity_changed,
        rules_changed: rules.rules_changed,
        step_changed: rules.step_changed,
        survival_changed: rules.survival_changed,
        modules: rules
            .modules
            .iter()
            .map(|module| ModuleDiffContract {
                id: module.id.clone(),
                saved_schema: rule_schema_to_i64(module.saved_schema),
                current_schema: rule_schema_to_i64(module.current_schema),
                saved_fingerprint: module.saved_fingerprint.clone().unwrap_or_default(),
                current_fingerprint: module.current_fingerprint.clone().unwrap_or_default(),
                changed: module.changed,
            })
            .collect(),
        modules_available: rules.modules_available,
        modules_fallback: rules.modules_fallback.clone().unwrap_or_default(),
        rule_changes: rules
            .rule_changes
            .iter()
            .map(|change| RuleFieldDiffContract {
                rule: change.rule.clone(),
                field: change.field.clone(),
                kind: change.kind.as_str().to_string(),
                saved: change.saved.clone().unwrap_or_default(),
                current: change.current.clone().unwrap_or_default(),
                saved_present: change.saved.is_some(),
                current_present: change.current.is_some(),
            })
            .collect(),
        rule_changes_available: rules.rule_changes_available,
        rule_changes_fallback: rules.rule_changes_fallback.clone().unwrap_or_default(),
    }
}

fn rule_diff_to_dictionary(rules: &RuleDiff) -> VarDictionary {
    let contract = rule_diff_contract(rules);
    let mut out = VarDictionary::new();
    out.set("saved_identity", contract.saved_identity.as_str());
    out.set("current_identity", contract.current_identity.as_str());
    out.set("saved_rules", contract.saved_rules.as_str());
    out.set("current_rules", contract.current_rules.as_str());
    out.set("saved_step_nanos", contract.saved_step_nanos);
    out.set("current_step_nanos", contract.current_step_nanos);
    out.set("saved_survival", contract.saved_survival);
    out.set("current_survival", contract.current_survival);
    out.set("identity_changed", contract.identity_changed);
    out.set("rules_changed", contract.rules_changed);
    out.set("step_changed", contract.step_changed);
    out.set("survival_changed", contract.survival_changed);
    let mut modules: Array<VarDictionary> = Array::new();
    for module in &contract.modules {
        let mut row = VarDictionary::new();
        row.set("id", module.id.as_str());
        row.set("saved_schema", module.saved_schema);
        row.set("current_schema", module.current_schema);
        row.set("saved_fingerprint", module.saved_fingerprint.as_str());
        row.set("current_fingerprint", module.current_fingerprint.as_str());
        row.set("changed", module.changed);
        modules.push(&row);
    }
    out.set("modules", &modules);
    out.set("modules_available", contract.modules_available);
    out.set("modules_fallback", contract.modules_fallback.as_str());
    let mut rule_changes: Array<VarDictionary> = Array::new();
    for change in &contract.rule_changes {
        let mut row = VarDictionary::new();
        row.set("rule", change.rule.as_str());
        row.set("field", change.field.as_str());
        row.set("kind", change.kind.as_str());
        row.set("saved", change.saved.as_str());
        row.set("current", change.current.as_str());
        row.set("saved_present", change.saved_present);
        row.set("current_present", change.current_present);
        rule_changes.push(&row);
    }
    out.set("rule_changes", &rule_changes);
    out.set("rule_changes_available", contract.rule_changes_available);
    out.set(
        "rule_changes_fallback",
        contract.rule_changes_fallback.as_str(),
    );
    out
}

fn string_array(values: &[String]) -> Array<GString> {
    let mut out: Array<GString> = Array::new();
    for value in values {
        out.push(&GString::from(value.as_str()));
    }
    out
}

fn stream_stats_to_dictionary(stats: Option<&StreamStats>) -> VarDictionary {
    let mut out = VarDictionary::new();
    let Some(stats) = stats else {
        return out;
    };
    out.set("queued", stats.queued as i64);
    out.set("pending", stats.pending as i64);
    out.set("loaded_from_store", stats.loaded_from_store as i64);
    out.set("generated", stats.generated as i64);
    out.set("proposed", stats.proposed as i64);
    out.set("unloaded", stats.unloaded as i64);
    out.set("pending_unloads", stats.pending_unloads as i64);
    out.set("render_groups", stats.render_groups as i64);
    out.set("staged", stats.staged as i64);
    out
}

fn residency_stats_to_dictionary(stats: Option<&ResidencyStats>) -> VarDictionary {
    let mut out = VarDictionary::new();
    let Some(stats) = stats else {
        return out;
    };
    out.set("none_chunks", stats.none_chunks as i64);
    out.set("data_chunks", stats.data_chunks as i64);
    out.set("render_chunks", stats.render_chunks as i64);
    out.set("deferred_upgrades", stats.deferred_upgrades as i64);
    out.set("awaiting_entities", stats.awaiting_entities as i64);
    out
}

fn memory_pressure_to_dictionary(pressure: Option<&MemoryPressure>) -> VarDictionary {
    let mut out = VarDictionary::new();
    let Some(pressure) = pressure else {
        return out;
    };
    out.set("used_nodes", pressure.used_nodes as i64);
    out.set("capacity_nodes", pressure.capacity_nodes as i64);
    out.set("fill_percent", i64::from(pressure.fill_percent()));
    out
}

fn world_load_report_to_dictionary(report: Option<&WorldLoadReport>) -> VarDictionary {
    let mut out = VarDictionary::new();
    let Some(report) = report else {
        return out;
    };
    out.set("loaded", report.loaded_from_save);
    out.set("bodies", report.bodies as i64);
    out.set("chunks", report.chunks as i64);
    out.set("entities", report.entities as i64);
    out.set("stale_chunks", report.stale_chunks as i64);
    out
}

/// 规则跟踪快照 → Godot 字典的机械转换。
///
/// 顶层键固定为：
/// `{ enabled: bool, limit: int, subject: int, rule: String, phase: String,
///    entries: Array[Dictionary] }`。
/// - `subject`：过滤器的稳定实体 ID；无过滤（或本地实体过滤）时为 `-1`。
/// - `rule` / `phase`：无过滤时为空串。
///
/// 每条 entry 的公共键：
/// - `tick`：u64 溢出时夹到 `i64::MAX`；
/// - `subject_kind`：`"stable"` / `"local"`；`stable_id` 为稳定 ID（本地实体为 `-1`）；
/// - `subject`：稳定契约字符串 `"stable:<id>"` / `"local:<entity_bits>"`；
/// - `phase`：`"collect"` / `"pre_combat"` / `"combat"` / `"reaction"` / `"cleanup"`；
/// - `rule`：规则 ID 或 `""`；
/// - `event_kind`：`"evaluation"` / `"combat"` / `"death_accepted"` /
///   `"actor_die_sent"` / `"despawned"`。
///
/// 事件附加键（仅对应 `event_kind` 出现）：
/// - evaluation：`condition`（`"<attribute> <= <lte>"`）、`condition_attribute`、
///   `condition_lte`、`value`（无值 `-1`）、`value_present`、`trigger`
///   （`"on_enter"` / `"interval"`）、`trigger_ticks`（无 `-1`）、`matched`、
///   `due`（无 `-1`）、`next_due`（无 `-1`）、`operation_index`（无 `-1`）、
///   `operation_action`（无 `""`）、`operation_amount`（无 `0`）、
///   `operation_amount_present`、`operation_message`（无 `-1`）；
/// - combat：`message`、`amount`、`before`、`after`（无 `-1`）、`after_present`；
/// - death_accepted：`delivery_due`（无 `-1`）；
/// - actor_die_sent / despawned：无附加键。
pub fn rule_trace_to_dictionary(snapshot: &RuleTraceSnapshot) -> VarDictionary {
    let contract = rule_trace_contract(snapshot);
    let mut out = VarDictionary::new();
    out.set("enabled", contract.enabled);
    out.set("limit", contract.limit);
    out.set("subject", contract.subject);
    out.set("rule", contract.rule.as_str());
    out.set("phase", contract.phase);
    let mut entries: Array<VarDictionary> = Array::new();
    for entry in &contract.entries {
        entries.push(&rule_trace_entry_to_dictionary(entry));
    }
    out.set("entries", &entries);
    out
}

#[derive(Debug, PartialEq, Eq)]
struct RuleTraceContract {
    enabled: bool,
    limit: i64,
    subject: i64,
    rule: String,
    phase: &'static str,
    entries: Vec<RuleTraceEntryContract>,
}

#[derive(Debug, PartialEq, Eq)]
struct RuleTraceEntryContract {
    tick: i64,
    subject_kind: &'static str,
    stable_id: i64,
    subject: String,
    phase: &'static str,
    rule: String,
    event: RuleTraceEventContract,
}

#[derive(Debug, PartialEq, Eq)]
enum RuleTraceEventContract {
    Evaluation {
        condition: String,
        attribute: &'static str,
        lte: i64,
        value: Option<i64>,
        trigger: &'static str,
        trigger_ticks: Option<i64>,
        matched: bool,
        due: Option<i64>,
        next_due: Option<i64>,
        operation: Option<RuleTraceOperationContract>,
    },
    Combat {
        message: i64,
        amount: i64,
        before: i64,
        after: Option<i64>,
    },
    DeathAccepted {
        delivery_due: Option<i64>,
    },
    ActorDieSent,
    Despawned,
}

impl RuleTraceEventContract {
    fn kind(&self) -> &'static str {
        match self {
            Self::Evaluation { .. } => "evaluation",
            Self::Combat { .. } => "combat",
            Self::DeathAccepted { .. } => "death_accepted",
            Self::ActorDieSent => "actor_die_sent",
            Self::Despawned => "despawned",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct RuleTraceOperationContract {
    index: i64,
    action: String,
    amount: Option<i64>,
    message: i64,
}

fn rule_trace_u64_to_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn rule_trace_usize_to_i64(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn rule_trace_phase_code(phase: TracePhase) -> &'static str {
    match phase {
        TracePhase::Collect => "collect",
        TracePhase::PreCombat => "pre_combat",
        TracePhase::Combat => "combat",
        TracePhase::Reaction => "reaction",
        TracePhase::Cleanup => "cleanup",
    }
}

fn rule_trace_attribute_code(attribute: Attribute) -> &'static str {
    match attribute {
        Attribute::Health => "core:health",
        Attribute::Hunger => "core:hunger",
    }
}

fn rule_trace_action_code(action: Action) -> (&'static str, Option<i64>) {
    match action {
        Action::Damage { amount } => ("core:damage", Some(i64::from(amount))),
        Action::RequestDeath => ("core:request_death", None),
    }
}

fn rule_trace_subject_parts(subject: TraceSubject) -> (&'static str, i64, String) {
    match subject {
        TraceSubject::Stable(id) => ("stable", rule_trace_u64_to_i64(id), format!("stable:{id}")),
        TraceSubject::Local(entity) => ("local", -1, format!("local:{}", entity.to_bits())),
    }
}

fn rule_trace_filter_subject(subject: Option<TraceSubject>) -> i64 {
    match subject {
        Some(TraceSubject::Stable(id)) => rule_trace_u64_to_i64(id),
        Some(TraceSubject::Local(_)) | None => -1,
    }
}

fn rule_trace_entry_contract(entry: &TraceEntry) -> RuleTraceEntryContract {
    let (subject_kind, stable_id, subject) = rule_trace_subject_parts(entry.subject);
    let event = match &entry.event {
        TraceEvent::Evaluation {
            condition,
            value,
            trigger,
            matched,
            due,
            next_due,
            operation,
        } => {
            let attribute = rule_trace_attribute_code(condition.attribute);
            let condition_text = format!("{attribute} <= {}", condition.lte);
            let (trigger_code, trigger_ticks) = match trigger {
                Trigger::OnEnter => ("on_enter", None),
                Trigger::Interval { ticks } => ("interval", Some(i64::from(*ticks))),
            };
            let operation = operation.as_ref().map(|operation| {
                let (index, action, message) = *operation;
                let (action_code, amount) = rule_trace_action_code(action);
                RuleTraceOperationContract {
                    index: rule_trace_usize_to_i64(index),
                    action: action_code.to_string(),
                    amount,
                    message: rule_trace_usize_to_i64(message),
                }
            });
            RuleTraceEventContract::Evaluation {
                condition: condition_text,
                attribute,
                lte: i64::from(condition.lte),
                value: (*value).map(i64::from),
                trigger: trigger_code,
                trigger_ticks,
                matched: *matched,
                due: (*due).map(rule_trace_u64_to_i64),
                next_due: (*next_due).map(rule_trace_u64_to_i64),
                operation,
            }
        }
        TraceEvent::Combat {
            message,
            amount,
            before,
            after,
        } => RuleTraceEventContract::Combat {
            message: rule_trace_usize_to_i64(*message),
            amount: i64::from(*amount),
            before: i64::from(*before),
            after: (*after).map(i64::from),
        },
        TraceEvent::DeathAccepted { delivery_due } => RuleTraceEventContract::DeathAccepted {
            delivery_due: (*delivery_due).map(rule_trace_u64_to_i64),
        },
        TraceEvent::ActorDieSent => RuleTraceEventContract::ActorDieSent,
        TraceEvent::Despawned => RuleTraceEventContract::Despawned,
    };
    RuleTraceEntryContract {
        tick: rule_trace_u64_to_i64(entry.tick),
        subject_kind,
        stable_id,
        subject,
        phase: rule_trace_phase_code(entry.phase),
        rule: entry.rule.clone().unwrap_or_default(),
        event,
    }
}

fn rule_trace_contract(snapshot: &RuleTraceSnapshot) -> RuleTraceContract {
    RuleTraceContract {
        enabled: snapshot.enabled,
        limit: rule_trace_usize_to_i64(snapshot.limit),
        subject: rule_trace_filter_subject(snapshot.filter.subject),
        rule: snapshot.filter.rule.clone().unwrap_or_default(),
        phase: snapshot
            .filter
            .phase
            .map(rule_trace_phase_code)
            .unwrap_or(""),
        entries: snapshot
            .entries
            .iter()
            .map(rule_trace_entry_contract)
            .collect(),
    }
}

fn rule_trace_entry_to_dictionary(entry: &RuleTraceEntryContract) -> VarDictionary {
    let mut row = VarDictionary::new();
    row.set("tick", entry.tick);
    row.set("subject_kind", entry.subject_kind);
    row.set("stable_id", entry.stable_id);
    row.set("subject", entry.subject.as_str());
    row.set("phase", entry.phase);
    row.set("rule", entry.rule.as_str());
    row.set("event_kind", entry.event.kind());
    match &entry.event {
        RuleTraceEventContract::Evaluation {
            condition,
            attribute,
            lte,
            value,
            trigger,
            trigger_ticks,
            matched,
            due,
            next_due,
            operation,
        } => {
            row.set("condition", condition.as_str());
            row.set("condition_attribute", *attribute);
            row.set("condition_lte", *lte);
            row.set("value", (*value).unwrap_or(-1));
            row.set("value_present", value.is_some());
            row.set("trigger", *trigger);
            row.set("trigger_ticks", (*trigger_ticks).unwrap_or(-1));
            row.set("matched", *matched);
            row.set("due", (*due).unwrap_or(-1));
            row.set("next_due", (*next_due).unwrap_or(-1));
            let operation = operation.as_ref();
            row.set("operation_index", operation.map_or(-1, |op| op.index));
            row.set(
                "operation_action",
                operation.map_or("", |op| op.action.as_str()),
            );
            row.set(
                "operation_amount",
                operation.and_then(|op| op.amount).unwrap_or(0),
            );
            row.set(
                "operation_amount_present",
                operation.and_then(|op| op.amount).is_some(),
            );
            row.set("operation_message", operation.map_or(-1, |op| op.message));
        }
        RuleTraceEventContract::Combat {
            message,
            amount,
            before,
            after,
        } => {
            row.set("message", *message);
            row.set("amount", *amount);
            row.set("before", *before);
            row.set("after", (*after).unwrap_or(-1));
            row.set("after_present", after.is_some());
        }
        RuleTraceEventContract::DeathAccepted { delivery_due } => {
            row.set("delivery_due", (*delivery_due).unwrap_or(-1));
        }
        RuleTraceEventContract::ActorDieSent | RuleTraceEventContract::Despawned => {}
    }
    row
}

#[cfg(test)]
mod tests {
    use super::{
        field_audience_code, field_batch_contract, field_catalog_contract, field_display_type_code,
        field_entry_contract, field_resolution_code, field_sample_code, field_value_type_code,
        rule_diff_contract, rule_schema_to_i64, rule_step_nanos_to_i64, rule_survival_to_i64,
        rule_trace_contract, voxel_table_data, FieldCatalogEntryContract, ModuleDiffContract,
        RuleDiffContract, RuleFieldDiffContract, RuleTraceEventContract,
        RuleTraceOperationContract, VOXEL_TABLE_KEYS,
    };
    use game_core::presentation::FieldId;
    use game_core::presentation::{
        Audience, FieldBatch, FieldCatalog, FieldCatalogEntry, FieldShortId, ObserverId,
        SampleMethod, SampleResolution, StableTypeId, ValueType, ViewValueType,
    };
    use game_core::rules::{
        Action, Attribute, Condition, RuleChangeKind, RuleTraceSnapshot, TraceEntry, TraceEvent,
        TraceFilter, TracePhase, TraceSubject, Trigger,
    };
    use game_core::world::{ModuleDiff, RuleDiff, RuleFieldDiff};

    /// 导出契约的纯数据面：键集合恰为两项、block_names 长度 256、名字契约。
    ///
    /// 这里不构造任何 Godot 类型：godot-rust 的 Dictionary / PackedByteArray
    /// 在没有引擎的单元测试里会 panic，Variant 搬运由 cargo check 保证；
    /// 但键名与数据布局都在本测试里锁死。
    #[test]
    fn voxel_table_data_matches_contract() {
        assert_eq!(
            VOXEL_TABLE_KEYS,
            ["voxel_size", "block_names"],
            "导出键集合固定为两项"
        );

        let data = voxel_table_data(None);
        assert!((data.voxel_size - 0.45).abs() < 1e-6, "voxel_size = 0.45 m");
        assert_eq!(
            data.block_names.len(),
            256,
            "block_names 必须覆盖 256 个 id"
        );

        // 0..7 的方块名是跨 Rust/Godot 的硬契约（顺序 == block id）。
        let expected = [
            "air", "stone", "dirt", "grass", "sand", "snow", "wood", "leaf",
        ];
        for (id, want) in expected.iter().enumerate() {
            assert_eq!(
                data.block_names[id], *want,
                "block_names[{id}] 名字契约错误"
            );
        }

        // 未使用的 block id 导出空串（Godot 侧按空名跳过/回退）。
        for id in [8usize, 42, 200, 255] {
            assert_eq!(data.block_names[id], "", "未知 block id {id} 应为空串");
        }
    }

    /// 运行期 ObjectTables（JSONC 加载结果）必须导出与 const 表相同的契约。
    #[test]
    fn voxel_table_data_from_runtime_tables_matches_contract() {
        let tables =
            game_core::static_data::load_object_tables(&Default::default(), &Default::default(), 1)
                .expect("embedded tables load");
        let data = voxel_table_data(Some(&tables));
        assert_eq!(data.block_names.len(), 256);
        let expected = [
            "air", "stone", "dirt", "grass", "sand", "snow", "wood", "leaf",
        ];
        for (id, want) in expected.iter().enumerate() {
            assert_eq!(data.block_names[id], *want);
        }
    }

    /// rules 契约：缺省全部退化为 "" / -1 / false，字段一一搬运。
    #[test]
    fn rule_diff_contract_defaults_to_empty_contract() {
        let contract = rule_diff_contract(&RuleDiff::default());
        assert_eq!(
            contract,
            RuleDiffContract {
                saved_identity: String::new(),
                current_identity: String::new(),
                saved_rules: String::new(),
                current_rules: String::new(),
                saved_step_nanos: -1,
                current_step_nanos: -1,
                saved_survival: -1,
                current_survival: -1,
                identity_changed: false,
                rules_changed: false,
                step_changed: false,
                survival_changed: false,
                modules: Vec::new(),
                modules_available: false,
                modules_fallback: String::new(),
                rule_changes: Vec::new(),
                rule_changes_available: false,
                rule_changes_fallback: String::new(),
            }
        );
    }

    /// rules 契约：字符串 / 步长 / 三态生存开关 / 差异标志逐项机械转换。
    #[test]
    fn rule_diff_contract_maps_values_and_flags() {
        let rules = RuleDiff {
            saved_identity: Some("saved-id".to_string()),
            current_identity: Some("current-id".to_string()),
            saved_rules: Some("rule-a".to_string()),
            current_rules: None,
            saved_step_nanos: Some(16_666_667),
            current_step_nanos: Some(u64::MAX),
            saved_survival: Some(false),
            current_survival: Some(true),
            identity_changed: true,
            rules_changed: true,
            step_changed: false,
            survival_changed: true,
            ..RuleDiff::default()
        };
        let contract = rule_diff_contract(&rules);
        assert_eq!(contract.saved_identity, "saved-id");
        assert_eq!(contract.current_identity, "current-id");
        assert_eq!(contract.saved_rules, "rule-a");
        assert_eq!(contract.current_rules, "");
        assert_eq!(contract.saved_step_nanos, 16_666_667);
        assert_eq!(contract.current_step_nanos, i64::MAX);
        assert_eq!(contract.saved_survival, 0);
        assert_eq!(contract.current_survival, 1);
        assert!(contract.identity_changed);
        assert!(contract.rules_changed);
        assert!(!contract.step_changed);
        assert!(contract.survival_changed);
    }

    #[test]
    fn rule_diff_contract_maps_modules_and_rule_changes() {
        let rules = RuleDiff {
            modules: vec![ModuleDiff {
                id: "core:program".to_string(),
                saved_schema: Some(1),
                current_schema: Some(2),
                saved_fingerprint: Some("aa".to_string()),
                current_fingerprint: None,
                changed: true,
            }],
            modules_available: true,
            modules_fallback: Some("fallback".to_string()),
            rule_changes: vec![RuleFieldDiff {
                rule: "core:starvation".to_string(),
                field: "interval_ticks".to_string(),
                kind: RuleChangeKind::Modified,
                saved: Some("60".to_string()),
                current: Some("30".to_string()),
            }],
            rule_changes_available: true,
            rule_changes_fallback: None,
            ..RuleDiff::default()
        };
        let contract = rule_diff_contract(&rules);
        assert_eq!(
            contract.modules,
            vec![ModuleDiffContract {
                id: "core:program".to_string(),
                saved_schema: 1,
                current_schema: 2,
                saved_fingerprint: "aa".to_string(),
                current_fingerprint: String::new(),
                changed: true,
            }]
        );
        assert!(contract.modules_available);
        assert_eq!(contract.modules_fallback, "fallback");
        assert_eq!(
            contract.rule_changes,
            vec![RuleFieldDiffContract {
                rule: "core:starvation".to_string(),
                field: "interval_ticks".to_string(),
                kind: "modified".to_string(),
                saved: "60".to_string(),
                current: "30".to_string(),
                saved_present: true,
                current_present: true,
            }]
        );
        assert!(contract.rule_changes_available);
        assert_eq!(contract.rule_changes_fallback, "");
    }

    #[test]
    fn rule_schema_conversion_maps_none_to_minus_one() {
        assert_eq!(rule_schema_to_i64(None), -1);
        assert_eq!(rule_schema_to_i64(Some(0)), 0);
        assert_eq!(rule_schema_to_i64(Some(u16::MAX)), i64::from(u16::MAX));
    }

    #[test]
    fn rule_scalar_conversions_saturate_and_map_none() {
        assert_eq!(rule_step_nanos_to_i64(None), -1);
        assert_eq!(rule_step_nanos_to_i64(Some(0)), 0);
        assert_eq!(rule_step_nanos_to_i64(Some(42)), 42);
        assert_eq!(rule_step_nanos_to_i64(Some(u64::MAX)), i64::MAX);
        assert_eq!(rule_survival_to_i64(None), -1);
        assert_eq!(rule_survival_to_i64(Some(false)), 0);
        assert_eq!(rule_survival_to_i64(Some(true)), 1);
    }

    #[test]
    fn rule_trace_default_contract_is_disabled_and_empty() {
        let contract = rule_trace_contract(&RuleTraceSnapshot::default());
        assert!(!contract.enabled);
        assert_eq!(contract.limit, 4096);
        assert_eq!(contract.subject, -1);
        assert_eq!(contract.rule, "");
        assert_eq!(contract.phase, "");
        assert!(contract.entries.is_empty());
    }

    #[test]
    fn rule_trace_contract_maps_metadata_and_all_event_kinds() {
        let snapshot = RuleTraceSnapshot {
            enabled: true,
            limit: 7,
            filter: TraceFilter {
                subject: Some(TraceSubject::Stable(42)),
                rule: Some("core:starvation".into()),
                phase: Some(TracePhase::PreCombat),
            },
            latest_tick: Some(9),
            entries: vec![
                TraceEntry {
                    tick: 2,
                    subject: TraceSubject::Stable(42),
                    phase: TracePhase::PreCombat,
                    rule: Some("core:starvation".into()),
                    event: TraceEvent::Evaluation {
                        condition: Condition {
                            attribute: Attribute::Hunger,
                            lte: 0,
                        },
                        value: Some(0),
                        trigger: Trigger::Interval { ticks: 1 },
                        matched: true,
                        due: Some(2),
                        next_due: Some(3),
                        operation: Some((0, Action::Damage { amount: 1 }, 5)),
                    },
                },
                TraceEntry {
                    tick: 2,
                    subject: TraceSubject::Stable(42),
                    phase: TracePhase::Combat,
                    rule: Some("core:starvation".into()),
                    event: TraceEvent::Combat {
                        message: 5,
                        amount: 1,
                        before: 2,
                        after: Some(1),
                    },
                },
                TraceEntry {
                    tick: 3,
                    subject: TraceSubject::Stable(42),
                    phase: TracePhase::Reaction,
                    rule: Some("core:death".into()),
                    event: TraceEvent::DeathAccepted {
                        delivery_due: Some(4),
                    },
                },
                TraceEntry {
                    tick: 4,
                    subject: TraceSubject::Stable(42),
                    phase: TracePhase::Collect,
                    rule: Some("core:death".into()),
                    event: TraceEvent::ActorDieSent,
                },
                TraceEntry {
                    tick: 4,
                    subject: TraceSubject::Stable(42),
                    phase: TracePhase::Cleanup,
                    rule: Some("core:death".into()),
                    event: TraceEvent::Despawned,
                },
                TraceEntry {
                    tick: 5,
                    subject: TraceSubject::Stable(42),
                    phase: TracePhase::PreCombat,
                    rule: None,
                    event: TraceEvent::Evaluation {
                        condition: Condition {
                            attribute: Attribute::Health,
                            lte: 1,
                        },
                        value: None,
                        trigger: Trigger::OnEnter,
                        matched: false,
                        due: None,
                        next_due: None,
                        operation: None,
                    },
                },
            ],
        };
        let contract = rule_trace_contract(&snapshot);
        assert!(contract.enabled);
        assert_eq!(contract.limit, 7);
        assert_eq!(contract.subject, 42);
        assert_eq!(contract.rule, "core:starvation");
        assert_eq!(contract.phase, "pre_combat");
        assert_eq!(contract.entries.len(), 6);

        let first = &contract.entries[0];
        assert_eq!(first.tick, 2);
        assert_eq!(first.subject_kind, "stable");
        assert_eq!(first.stable_id, 42);
        assert_eq!(first.subject, "stable:42");
        assert_eq!(first.phase, "pre_combat");
        assert_eq!(first.rule, "core:starvation");
        assert_eq!(
            first.event,
            RuleTraceEventContract::Evaluation {
                condition: "core:hunger <= 0".into(),
                attribute: "core:hunger",
                lte: 0,
                value: Some(0),
                trigger: "interval",
                trigger_ticks: Some(1),
                matched: true,
                due: Some(2),
                next_due: Some(3),
                operation: Some(RuleTraceOperationContract {
                    index: 0,
                    action: "core:damage".into(),
                    amount: Some(1),
                    message: 5,
                }),
            }
        );
        assert_eq!(
            contract.entries[1].event,
            RuleTraceEventContract::Combat {
                message: 5,
                amount: 1,
                before: 2,
                after: Some(1),
            }
        );
        assert_eq!(
            contract.entries[2].event,
            RuleTraceEventContract::DeathAccepted {
                delivery_due: Some(4),
            }
        );
        assert_eq!(contract.entries[3].phase, "collect");
        assert_eq!(
            contract.entries[3].event,
            RuleTraceEventContract::ActorDieSent
        );
        assert_eq!(contract.entries[4].phase, "cleanup");
        assert_eq!(contract.entries[4].event, RuleTraceEventContract::Despawned);

        let last = &contract.entries[5];
        assert_eq!(last.rule, "");
        assert_eq!(
            last.event,
            RuleTraceEventContract::Evaluation {
                condition: "core:health <= 1".into(),
                attribute: "core:health",
                lte: 1,
                value: None,
                trigger: "on_enter",
                trigger_ticks: None,
                matched: false,
                due: None,
                next_due: None,
                operation: None,
            }
        );
    }
    #[test]
    fn field_catalog_entry_contract_maps_metadata_without_business_logic() {
        let entry = FieldCatalogEntry {
            short_id: FieldShortId::new(3).unwrap(),
            component: "lab:thermal".into(),
            component_type_id: StableTypeId::new(7001),
            source_field_id: FieldId::new(1),
            source_name: "current_mc".into(),
            alias: "temperature_c".into(),
            source_type: ValueType::I32,
            display_type: ViewValueType::F32,
            source_unit: Some("milli_celsius".into()),
            audience: Audience::Subscribers,
            sample: SampleMethod::Linear,
        };
        let contract = field_entry_contract(&entry);
        assert_eq!(
            contract,
            FieldCatalogEntryContract {
                short_id: 3,
                component: "lab:thermal".into(),
                component_type_id: 7001,
                source_field_id: 1,
                source_name: "current_mc".into(),
                alias: "temperature_c".into(),
                source_type: 0,
                display_type: 0,
                source_unit: "milli_celsius".into(),
                audience: 2,
                sample: 0,
            }
        );
        assert_eq!(field_value_type_code(ValueType::I32), 0);
        assert_eq!(field_value_type_code(ValueType::Bool), 1);
        assert_eq!(field_value_type_code(ValueType::StableEntityId), 2);
        assert_eq!(field_display_type_code(ViewValueType::F32), 0);
        assert_eq!(field_audience_code(Audience::ServerOnly), 0);
        assert_eq!(field_audience_code(Audience::Owner), 1);
        assert_eq!(field_audience_code(Audience::Subscribers), 2);
        assert_eq!(field_sample_code(SampleMethod::Linear), 0);
        assert_eq!(field_sample_code(SampleMethod::Step), 1);
        assert_eq!(field_resolution_code(SampleResolution::Exact), 0);
        assert_eq!(field_resolution_code(SampleResolution::Interpolated), 1);
        assert_eq!(field_resolution_code(SampleResolution::Stepped), 2);
        assert_eq!(field_resolution_code(SampleResolution::Held), 3);
    }

    #[test]
    fn empty_field_catalog_and_batch_contracts_are_fail_closed_defaults() {
        let catalog = FieldCatalog::empty();
        let catalog_contract = field_catalog_contract(&catalog);
        assert_eq!(
            catalog_contract,
            super::FieldCatalogContract {
                version: i64::from(catalog.version().get()),
                public_catalog_version: -1,
                fields: Vec::new(),
            }
        );

        let batch = FieldBatch {
            observer: ObserverId::new(7),
            session: None,
            catalog_version: catalog.version(),
            public_catalog_version: None,
            render_tick: 0.0,
            samples: Vec::new(),
            expired: Vec::new(),
        };
        let contract = field_batch_contract(&batch);
        assert_eq!(contract.observer, 7);
        assert_eq!(contract.session, -1);
        assert_eq!(contract.public_catalog_version, -1);
        assert!(contract.samples.is_empty());
        assert!(contract.expired.is_empty());
    }
}
