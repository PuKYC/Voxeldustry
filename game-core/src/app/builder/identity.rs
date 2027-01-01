//! 共同模拟定义的版本化规范二进制身份。
//!
//! 编码只包含决定模拟结果的有序数据；不包含注释、空白、绝对路径、调试
//! 字符串、哈希表迭代顺序或运行期句柄。

use std::time::Duration;

use super::FrozenCore;
use crate::{
    actor::{
        abilities::{ABILITIES, BUILTIN_EVENTS, CAPABILITIES, CUSTOM_EVENTS},
        graph::{ACTOR_SEMANTICS_VERSION, ARCHETYPES, MACHINE_ID, OPTIONAL_STATES, STATE_ORDER},
    },
    input::InputBindingPlan,
    spec::CoreSpec,
    static_data::{self, ObjectTables},
};
use game_engine::{
    actor::AbilityTemplate,
    modding::{ModError, ModManifest, PreparedMods},
};

const DEFINITION_MARKER: &[u8] = b"voxeldustry.definition.v1";
const DEFINITION_SECTION: &str = "core:definition";
/// 整体定义编码格式版本。任何字段布局变化都必须提升。
const DEFINITION_ENCODING_VERSION: u32 = 1;
/// 宿主数值/装配语义版本（非规则语义，规则由 `core:rules` 指纹覆盖）。
const HOST_SEMANTICS_VERSION: u32 = 1;
const MODULE_MARKER: &[u8] = b"voxeldustry.module.v1\0";
/// 单个模块负载编码格式版本。
const MODULE_ENCODING_VERSION: u32 = 1;

/// 分模块身份段的外层 schema / 模块版本。
pub const IDENTITY_SECTION_SCHEMA: u16 = 1;

pub const MODULE_OBJECTS: &str = "core:objects";
pub const MODULE_PARAMS: &str = "core:params";
pub const MODULE_INPUT: &str = "core:input";
pub const MODULE_ACTORS: &str = "core:actors";
pub const MODULE_PLUGINS: &str = "core:plugins";

/// 单个模拟模块的稳定身份。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DefinitionModule {
    pub id: String,
    pub schema: u16,
    pub fingerprint: [u8; 32],
}

impl DefinitionModule {
    #[must_use]
    pub fn new(id: impl Into<String>, schema: u16, fingerprint: [u8; 32]) -> Self {
        Self {
            id: id.into(),
            schema,
            fingerprint,
        }
    }
}

/// 计算模块子指纹。调用者提供已经规范化的负载字节。
pub(crate) fn module_digest(id: &str, schema: u16, body: &[u8]) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    hash.update(b"voxeldustry.module.v1\0");
    hash.update(&(id.len() as u32).to_le_bytes());
    hash.update(id.as_bytes());
    hash.update(&schema.to_le_bytes());
    hash.update(&(body.len() as u64).to_le_bytes());
    hash.update(body);
    *hash.finalize().as_bytes()
}

/// 一个模块相对另一份定义的差异。
#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleDiff {
    pub id: String,
    pub saved_schema: Option<u16>,
    pub current_schema: Option<u16>,
    pub saved_fingerprint: Option<String>,
    pub current_fingerprint: Option<String>,
    pub changed: bool,
}

#[cfg(test)]
fn hex32(bytes: &[u8; 32]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(64);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// 只输出发生变化的模块，按 id 升序。
#[cfg(test)]
pub(crate) fn diff_modules(
    saved: &[DefinitionModule],
    current: &[DefinitionModule],
) -> Vec<ModuleDiff> {
    use std::collections::BTreeMap;

    let saved_map: BTreeMap<&str, &DefinitionModule> = saved
        .iter()
        .map(|module| (module.id.as_str(), module))
        .collect();
    let current_map: BTreeMap<&str, &DefinitionModule> = current
        .iter()
        .map(|module| (module.id.as_str(), module))
        .collect();
    let ids: std::collections::BTreeSet<&str> = saved_map
        .keys()
        .chain(current_map.keys())
        .copied()
        .collect();
    let mut out = Vec::new();
    for id in ids {
        let s = saved_map.get(id).copied();
        let c = current_map.get(id).copied();
        let changed = match (s, c) {
            (Some(s), Some(c)) => s.schema != c.schema || s.fingerprint != c.fingerprint,
            (None, None) => false,
            _ => true,
        };
        if !changed {
            continue;
        }
        out.push(ModuleDiff {
            id: id.to_string(),
            saved_schema: s.map(|module| module.schema),
            current_schema: c.map(|module| module.schema),
            saved_fingerprint: s.map(|module| hex32(&module.fingerprint)),
            current_fingerprint: c.map(|module| hex32(&module.fingerprint)),
            changed: true,
        });
    }
    out
}

/// `CanonicalEncoder` 是有版本的定长小端二进制写入器。
///
/// 字符串先写 `u32` UTF-8 字节长度；数组先写 `u32` 项数；长度溢出直接拒绝。
#[derive(Default)]
pub(super) struct CanonicalEncoder {
    bytes: Vec<u8>,
}

impl CanonicalEncoder {
    pub(super) fn new(marker: &[u8]) -> Self {
        Self {
            bytes: marker.to_vec(),
        }
    }

    pub(super) fn bytes(&mut self, data: &[u8]) {
        self.bytes.extend_from_slice(data);
    }

    pub(super) fn u8(&mut self, value: u8) {
        self.bytes.push(value);
    }

    pub(super) fn bool(&mut self, value: bool) {
        self.u8(u8::from(value));
    }

    pub(super) fn u16(&mut self, value: u16) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    pub(super) fn u32(&mut self, value: u32) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    pub(super) fn u64(&mut self, value: u64) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    pub(super) fn i32(&mut self, value: i32) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    pub(super) fn i64(&mut self, value: i64) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    pub(super) fn len(&mut self, value: usize) -> Result<(), String> {
        let value = u32::try_from(value).map_err(|_| "canonical length exceeds u32".to_string())?;
        self.u32(value);
        Ok(())
    }

    pub(super) fn string(&mut self, value: &str) -> Result<(), String> {
        self.len(value.len())?;
        self.bytes(value.as_bytes());
        Ok(())
    }

    pub(super) fn fixed32(&mut self, value: &[u8; 32]) {
        self.bytes(value);
    }

    pub(super) fn option_fixed32(&mut self, value: Option<[u8; 32]>) {
        match value {
            None => self.bool(false),
            Some(bytes) => {
                self.bool(true);
                self.fixed32(&bytes);
            }
        }
    }

    pub(super) fn duration(&mut self, value: Duration) {
        self.u64(value.as_secs());
        self.u32(value.subsec_nanos());
    }

    pub(super) fn finish(self) -> Vec<u8> {
        self.bytes
    }
}

pub(super) struct CoreIdentity {
    pub fingerprint: [u8; 32],
    pub modules: Vec<DefinitionModule>,
}

fn module_writer(id: &str) -> Result<CanonicalEncoder, String> {
    let mut out = CanonicalEncoder::new(MODULE_MARKER);
    out.u32(MODULE_ENCODING_VERSION);
    out.string(id)?;
    out.u16(IDENTITY_SECTION_SCHEMA);
    Ok(out)
}

fn finish_module(id: &str, out: CanonicalEncoder) -> (DefinitionModule, Vec<u8>) {
    let body = out.finish();
    let module = DefinitionModule::new(
        id,
        IDENTITY_SECTION_SCHEMA,
        module_digest(id, IDENTITY_SECTION_SCHEMA, &body),
    );
    (module, body)
}

fn capability_index(name: &str) -> Result<u32, String> {
    let index = CAPABILITIES
        .iter()
        .position(|capability| *capability == name)
        .ok_or_else(|| format!("unknown actor capability: {name}"))?;
    u32::try_from(index).map_err(|_| "actor capability index exceeds u32".to_string())
}

fn ability_template_tag(template: AbilityTemplate) -> u8 {
    match template {
        AbilityTemplate::Instant => 1,
        AbilityTemplate::Cast => 2,
        AbilityTemplate::Charge => 3,
        AbilityTemplate::Channel => 4,
        AbilityTemplate::Toggle => 5,
    }
}

/// 编码 Actor 有序 ID 表、技能映射和显式语义版本。
///
/// 原生 Rust 回调无法从声明文字推导，因此结构与顺序由
/// `ACTOR_SEMANTICS_VERSION` 共同锁定；测试必须核对这里的有序 ID 表与
/// 实际编译出的运行时一致。
pub(super) fn encode_actor_definition(
    out: &mut CanonicalEncoder,
    table: &ActorDefinitionTable<'_>,
) -> Result<(), String> {
    out.u32(table.semantics_version);
    out.string(table.machine_id)?;
    out.len(table.capabilities.len())?;
    for (index, name) in table.capabilities.iter().enumerate() {
        let index =
            u32::try_from(index).map_err(|_| "actor capability ID exceeds u32".to_string())?;
        out.u32(index);
        out.string(name)?;
    }
    let event_count = table
        .builtin_events
        .len()
        .checked_add(table.custom_events.len())
        .ok_or_else(|| "actor event count overflow".to_string())?;
    out.len(event_count)?;
    let mut event_index = 0u32;
    for name in table.builtin_events {
        out.u32(event_index);
        out.u8(1);
        out.string(name)?;
        event_index = event_index
            .checked_add(1)
            .ok_or_else(|| "actor event ID overflow".to_string())?;
    }
    for name in table.custom_events {
        out.u32(event_index);
        out.u8(2);
        out.string(name)?;
        event_index = event_index
            .checked_add(1)
            .ok_or_else(|| "actor event ID overflow".to_string())?;
    }
    out.len(table.abilities.len())?;
    for (index, def) in table.abilities.iter().enumerate() {
        let index = u32::try_from(index).map_err(|_| "actor ability ID exceeds u32".to_string())?;
        out.u32(index);
        out.string(def.name)?;
        out.u8(ability_template_tag(def.spec.template));
        out.duration(def.spec.preparation);
        out.duration(def.spec.execution);
        out.duration(def.spec.recovery);
        out.len(def.requires.len())?;
        for requirement in def.requires {
            let capability = capability_index(requirement)?;
            out.u32(capability);
            out.string(requirement)?;
        }
    }
    out.len(table.states.len())?;
    for (index, name) in table.states.iter().enumerate() {
        let index = u32::try_from(index).map_err(|_| "actor state ID exceeds u32".to_string())?;
        out.u32(index);
        out.string(name)?;
    }
    out.len(table.optional_states.len())?;
    for name in table.optional_states {
        out.string(name)?;
    }
    out.len(table.archetypes.len())?;
    for (index, (name, grants)) in table.archetypes.iter().enumerate() {
        let index =
            u32::try_from(index).map_err(|_| "actor archetype ID exceeds u32".to_string())?;
        out.u32(index);
        out.string(name)?;
        out.len(grants.len())?;
        for capability in grants.iter() {
            let capability_id = capability_index(capability)?;
            out.u32(capability_id);
            out.string(capability)?;
        }
    }
    Ok(())
}

pub(super) struct ActorDefinitionTable<'a> {
    pub semantics_version: u32,
    pub machine_id: &'a str,
    pub capabilities: &'a [&'a str],
    pub builtin_events: &'a [&'a str],
    pub custom_events: &'a [&'a str],
    pub abilities: &'a [crate::actor::abilities::ActorAbilityDefinition],
    pub states: &'a [&'a str],
    pub optional_states: &'a [&'a str],
    pub archetypes: &'a [(&'a str, &'a [&'a str])],
}

impl ActorDefinitionTable<'static> {
    pub(super) fn current() -> Self {
        Self {
            semantics_version: ACTOR_SEMANTICS_VERSION,
            machine_id: MACHINE_ID,
            capabilities: CAPABILITIES,
            builtin_events: BUILTIN_EVENTS,
            custom_events: CUSTOM_EVENTS,
            abilities: ABILITIES,
            states: STATE_ORDER,
            optional_states: OPTIONAL_STATES,
            archetypes: ARCHETYPES,
        }
    }
}

fn encode_actor(out: &mut CanonicalEncoder, present: bool) -> Result<(), String> {
    out.bool(present);
    if present {
        encode_actor_definition(out, &ActorDefinitionTable::current())?;
    }
    Ok(())
}

fn encode_plugins(
    out: &mut CanonicalEncoder,
    profile: &[&str],
    data: &game_engine::modding::DataRegistry,
    mods: &PreparedMods<CoreSpec>,
    manifests: &[&'static ModManifest],
) -> Result<(), String> {
    out.len(profile.len())?;
    for id in profile {
        out.string(id)?;
    }
    out.u64(mods.applied.mod_set_hash);
    let mut applied: Vec<_> = mods.applied.mods.iter().collect();
    applied.sort_by(|a, b| a.id.cmp(&b.id));
    out.len(applied.len())?;
    for module in applied {
        out.string(&module.id)?;
        out.u32(module.version);
        let manifest = manifests
            .iter()
            .find(|manifest| manifest.id == module.id.as_str())
            .ok_or_else(|| format!("missing manifest for applied mod {}", module.id))?;
        out.u32(manifest.engine_api);
    }
    let domains = data.domains();
    out.len(domains.len())?;
    for domain in domains {
        out.string(domain)?;
        let entries = data.sorted(domain);
        out.len(entries.len())?;
        for entry in entries {
            out.u32(entry.id);
            out.string(&entry.name)?;
        }
    }
    Ok(())
}

fn encode_objects(out: &mut CanonicalEncoder, objects: &ObjectTables) -> Result<(), String> {
    let mut blocks: Vec<_> = objects.blocks().iter().collect();
    blocks.sort_by_key(|block| (block.id, block.slot));
    out.len(blocks.len())?;
    for block in blocks {
        out.u8(block.slot);
        out.u32(block.id);
        out.string(&block.name)?;
        out.bool(block.solid);
        out.bool(block.replaceable);
        out.bool(block.support);
        out.bool(block.collision);
    }

    let mut biomes: Vec<_> = objects.biomes().iter().collect();
    biomes.sort_by_key(|biome| biome.id.0);
    out.len(biomes.len())?;
    for biome in biomes {
        out.u8(biome.id.0);
        out.string(&biome.name)?;
        out.i32(biome.base_height);
        out.i32(biome.amplitude);
        out.u8(biome.surface_block);
        out.u8(biome.subsurface_block);
        out.u8(biome.stone_block);
    }

    let mut entities: Vec<_> = objects.entities().iter().collect();
    entities.sort_by_key(|entity| entity.id);
    out.len(entities.len())?;
    for entity in entities {
        out.u32(entity.id);
        out.string(&entity.name)?;
        out.u32(entity.version);
        out.u8(match entity.placement.anchor {
            static_data::prototype::PlacementAnchor::Feet => 0,
            static_data::prototype::PlacementAnchor::Center => 1,
            static_data::prototype::PlacementAnchor::Voxel => 2,
        });
        out.bytes(&entity.placement.footprint);
        for offset in entity.placement.offset {
            out.i32(offset);
        }
        out.bool(entity.placement.requires_support);
    }

    let mut items: Vec<_> = objects.items().iter().collect();
    items.sort_by_key(|item| item.id);
    out.len(items.len())?;
    for item in items {
        out.u32(item.id);
        out.string(&item.name)?;
        out.u8(item.category.as_u8());
        out.u32(item.sub_category.0);
        let mut tags: Vec<u32> = item.tags.iter().map(|tag| tag.0).collect();
        tags.sort_unstable();
        out.len(tags.len())?;
        for tag in tags {
            out.u32(tag);
        }
        out.u32(item.mass_grams);
        out.u32(item.stack_capacity_grams);
        out.u32(item.world_prototype.0);
        out.u32(item.version);
        match item.places {
            None => out.u8(0),
            Some(static_data::item::PlacedObject::Block(id)) => {
                out.u8(1);
                out.u8(id);
            }
            Some(static_data::item::PlacedObject::VoxelObject(id)) => {
                out.u8(2);
                out.u32(id);
            }
            Some(static_data::item::PlacedObject::Entity(id)) => {
                out.u8(3);
                out.u32(id.0);
            }
        }
    }
    Ok(())
}

fn encode_params(
    out: &mut CanonicalEncoder,
    params: &[game_engine::modding::ParamRecord],
) -> Result<(), String> {
    out.len(params.len())?;
    for param in params {
        out.string(&param.key)?;
        out.u8(param.ty);
        out.u32(param.scale);
        out.i64(param.value);
    }
    Ok(())
}

fn encode_input(
    out: &mut CanonicalEncoder,
    mods: &PreparedMods<CoreSpec>,
    bindings: Option<&InputBindingPlan>,
) -> Result<(), String> {
    let actions = mods.actions.table();
    out.len(actions.len())?;
    for action in actions {
        out.string(action.name)?;
        out.u32(action.action.0);
        out.u32(action.channel_bit);
    }
    out.option_fixed32(bindings.map(InputBindingPlan::fingerprint));
    Ok(())
}

impl FrozenCore {
    pub(super) fn build_identity(
        &self,
        mods: &PreparedMods<CoreSpec>,
        manifests: &[&'static ModManifest],
        actor: bool,
    ) -> Result<CoreIdentity, ModError> {
        let (plugins, plugins_body) = {
            let mut out = module_writer(MODULE_PLUGINS).map_err(ModError::Definition)?;
            encode_plugins(&mut out, &self.profile, &self.data, mods, manifests)
                .map_err(ModError::Definition)?;
            finish_module(MODULE_PLUGINS, out)
        };
        let (objects, objects_body) = {
            let mut out = module_writer(MODULE_OBJECTS).map_err(ModError::Definition)?;
            encode_objects(&mut out, &self.objects).map_err(ModError::Definition)?;
            finish_module(MODULE_OBJECTS, out)
        };
        let (params, params_body) = {
            let mut out = module_writer(MODULE_PARAMS).map_err(ModError::Definition)?;
            encode_params(&mut out, &self.params).map_err(ModError::Definition)?;
            finish_module(MODULE_PARAMS, out)
        };
        let (input, input_body) = {
            let mut out = module_writer(MODULE_INPUT).map_err(ModError::Definition)?;
            encode_input(&mut out, mods, self.bindings.as_ref()).map_err(ModError::Definition)?;
            finish_module(MODULE_INPUT, out)
        };
        let (actors, actors_body) = {
            let mut out = module_writer(MODULE_ACTORS).map_err(ModError::Definition)?;
            encode_actor(&mut out, actor).map_err(ModError::Definition)?;
            finish_module(MODULE_ACTORS, out)
        };

        let sections = [
            (&plugins, &plugins_body),
            (&objects, &objects_body),
            (&params, &params_body),
            (&input, &input_body),
            (&actors, &actors_body),
        ];
        let mut overall = CanonicalEncoder::new(DEFINITION_MARKER);
        overall
            .string(DEFINITION_SECTION)
            .map_err(ModError::Definition)?;
        overall.u32(DEFINITION_ENCODING_VERSION);
        overall.u32(HOST_SEMANTICS_VERSION);
        overall.len(sections.len()).map_err(ModError::Definition)?;
        for (module, body) in sections {
            overall.string(&module.id).map_err(ModError::Definition)?;
            overall.u16(module.schema);
            overall.len(body.len()).map_err(ModError::Definition)?;
            overall.bytes(body);
        }
        let fingerprint = *blake3::hash(&overall.finish()).as_bytes();

        let mut modules = vec![plugins, objects, params, input, actors];
        modules.sort_by(|a, b| a.id.cmp(&b.id));

        Ok(CoreIdentity {
            fingerprint,
            modules,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        actor::{abilities::ActorAbilityDefinition, build_runtime},
        app::CoreGameBuilder,
        mods::CoreMods,
        spec::CoreSpec,
    };
    use bevy::prelude::*;
    use game_engine::modding::{Mod, ModManifest, ParamScope, ParamSpec, ParamType};
    use std::collections::BTreeMap;

    #[test]
    fn canonical_encoder_is_explicitly_versioned_little_endian() {
        let mut writer = CanonicalEncoder::new(DEFINITION_MARKER);
        writer.string("core:test").unwrap();
        writer.u16(0x1234);
        writer.u32(0xDEAD_BEEF);
        writer.i64(-2);
        writer.bool(true);
        writer.fixed32(&[0xAB; 32]);
        let bytes = writer.finish();

        let mut expected = b"voxeldustry.definition.v1".to_vec();
        expected.extend_from_slice(&9u32.to_le_bytes());
        expected.extend_from_slice(b"core:test");
        expected.extend_from_slice(&0x1234u16.to_le_bytes());
        expected.extend_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
        expected.extend_from_slice(&(-2i64).to_le_bytes());
        expected.push(1);
        expected.extend_from_slice(&[0xAB; 32]);
        assert_eq!(bytes, expected);
    }

    #[test]
    fn actor_ordered_ids_match_compiled_runtime() {
        let runtime = build_runtime().expect("actor runtime");
        for (index, name) in CAPABILITIES.iter().enumerate() {
            assert_eq!(runtime.capability_id(name).unwrap().index(), index);
        }
        for (index, name) in BUILTIN_EVENTS.iter().chain(CUSTOM_EVENTS).enumerate() {
            assert_eq!(runtime.event_id(name).unwrap().index(), index);
        }
        for (index, def) in ABILITIES.iter().enumerate() {
            let id = runtime.ability_id(def.name).unwrap();
            assert_eq!(id.index(), index);
            assert_eq!(runtime.ability_spec(id), Some(&def.spec));
        }
        assert_eq!(runtime.ability_count(), ABILITIES.len());
        for (index, name) in STATE_ORDER.iter().enumerate() {
            assert_eq!(runtime.state_key(name).unwrap().index(), index);
        }
        assert_eq!(runtime.state_count(), STATE_ORDER.len());
        for name in OPTIONAL_STATES {
            assert!(runtime.state_key(name).is_some());
        }
        for (index, (name, _)) in ARCHETYPES.iter().enumerate() {
            assert_eq!(runtime.archetype_id(name).unwrap().index(), index);
        }
    }

    fn actor_bytes(table: &ActorDefinitionTable<'_>) -> Vec<u8> {
        let mut out = CanonicalEncoder::new(MODULE_MARKER);
        encode_actor_definition(&mut out, table).unwrap();
        out.finish()
    }

    fn actor_table<'a>(
        semantics_version: u32,
        capabilities: &'a [&'a str],
        abilities: &'a [ActorAbilityDefinition],
    ) -> ActorDefinitionTable<'a> {
        ActorDefinitionTable {
            semantics_version,
            machine_id: MACHINE_ID,
            capabilities,
            builtin_events: BUILTIN_EVENTS,
            custom_events: CUSTOM_EVENTS,
            abilities,
            states: STATE_ORDER,
            optional_states: OPTIONAL_STATES,
            archetypes: ARCHETYPES,
        }
    }

    #[test]
    fn actor_identity_tracks_order_and_semantics_version() {
        let base_table = actor_table(ACTOR_SEMANTICS_VERSION, CAPABILITIES, ABILITIES);
        let base = actor_bytes(&base_table);

        let reordered_caps: Vec<&str> = CAPABILITIES.iter().rev().copied().collect();
        let reordered_table = actor_table(ACTOR_SEMANTICS_VERSION, &reordered_caps, ABILITIES);
        assert_ne!(actor_bytes(&reordered_table), base);

        let versioned_table = actor_table(ACTOR_SEMANTICS_VERSION + 1, CAPABILITIES, ABILITIES);
        assert_ne!(actor_bytes(&versioned_table), base);

        let fewer_abilities: Vec<_> = ABILITIES
            .iter()
            .take(ABILITIES.len() - 1)
            .copied()
            .collect();
        let fewer_table = actor_table(ACTOR_SEMANTICS_VERSION, CAPABILITIES, &fewer_abilities);
        assert_ne!(actor_bytes(&fewer_table), base);
    }

    #[test]
    fn definition_identity_is_stable_and_versioned() {
        let first = CoreGameBuilder::default().prepare().unwrap();
        let second = CoreGameBuilder::default().prepare().unwrap();
        let first = first.definition();
        let second = second.definition();
        assert_eq!(first.fingerprint(), second.fingerprint());
        assert_eq!(first.modules(), second.modules());
    }

    static PROBE_MANIFEST: ModManifest = ModManifest {
        id: "test:probe",
        version: 1,
        engine_api: 1,
        load_after: &[],
        load_after_optional: &[],
        conflicts: &[],
        exclusive_groups: &[],
        params: &[ParamSpec {
            key: "amount",
            ty: ParamType::Int {
                min: 0,
                max: 9,
                step: 1,
            },
            default: 1,
            scope: ParamScope::World,
            group: "test",
            visible_if: None,
        }],
        actions: &[],
        presentation: &[],
    };

    struct ProbeMod;

    impl Mod<CoreSpec> for ProbeMod {
        fn manifest(&self) -> &'static ModManifest {
            &PROBE_MANIFEST
        }
    }

    fn probe_builder(overrides: &BTreeMap<String, i64>) -> CoreGameBuilder {
        CoreGameBuilder::new(CoreMods::new().push(ProbeMod), overrides).profile(&["death"])
    }

    #[test]
    fn definition_identity_tracks_params_plugins_objects_rules_and_actor() {
        let mut overrides = BTreeMap::new();
        let base = probe_builder(&overrides).prepare().unwrap();
        let base_fp = base.definition().fingerprint();
        let base_modules = base.definition().modules().to_vec();
        overrides.insert("test:probe.amount".into(), 2);
        let changed = probe_builder(&overrides).prepare().unwrap();
        assert_ne!(changed.definition().fingerprint(), base_fp);
        let changes = diff_modules(&base_modules, changed.definition().modules());
        assert!(changes.iter().any(|change| change.id == MODULE_PARAMS));
        assert!(changes.iter().all(|change| change.id == MODULE_PARAMS));

        let death_only = CoreGameBuilder::default()
            .profile(&["death"])
            .prepare()
            .unwrap();
        let with_camera = CoreGameBuilder::default()
            .profile(&["death", "camera"])
            .prepare()
            .unwrap();
        assert_ne!(
            death_only.definition().fingerprint(),
            with_camera.definition().fingerprint()
        );
        let changes = diff_modules(
            death_only.definition().modules(),
            with_camera.definition().modules(),
        );
        assert!(changes.iter().any(|change| change.id == MODULE_PLUGINS));

        let without_actor = CoreGameBuilder::default()
            .profile(&["stable_id"])
            .read_only(true)
            .prepare()
            .unwrap();
        let with_actor = CoreGameBuilder::default()
            .profile(&["death"])
            .prepare()
            .unwrap();
        let changes = diff_modules(
            without_actor.definition().modules(),
            with_actor.definition().modules(),
        );
        assert!(changes.iter().any(|change| change.id == MODULE_ACTORS));
    }
}
