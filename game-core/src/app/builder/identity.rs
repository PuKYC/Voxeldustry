//! 共同模拟定义的版本化规范二进制身份。
//!
//! 编码只包含决定模拟结果的有序数据；不包含注释、空白、绝对路径、调试
//! 字符串、哈希表迭代顺序或运行期句柄。旧 v3 存档曾用 JSON 元组计算指纹，
//! 这里同时保留逐字节兼容的 legacy 计算入口，供已有可写 v3 存档接入，
//! 但不会把不一致的定义放行。

use std::time::Duration;

use super::FrozenCore;
use crate::{
    actor::{
        abilities::{ABILITIES, BUILTIN_EVENTS, CAPABILITIES, CUSTOM_EVENTS},
        graph::{ACTOR_SEMANTICS_VERSION, ARCHETYPES, MACHINE_ID, OPTIONAL_STATES, STATE_ORDER},
    },
    input::InputBindingPlan,
    rules::{
        identity::{
            module_digest, DefinitionModule, IDENTITY_SECTION_SCHEMA, MODULE_ACTORS, MODULE_INPUT,
            MODULE_OBJECTS, MODULE_PARAMS, MODULE_PLUGINS,
        },
        PreparedRules,
    },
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
    pub legacy_fingerprint: [u8; 32],
    pub modules: Vec<DefinitionModule>,
    pub legacy_modules: Vec<DefinitionModule>,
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
        match &self.rules {
            Some(rules) => {
                overall.bool(true);
                overall.fixed32(&rules.fingerprint());
            }
            None => overall.bool(false),
        }
        let fingerprint = *blake3::hash(&overall.finish()).as_bytes();

        let mut modules = vec![plugins, objects, params, input, actors];
        modules.sort_by(|a, b| a.id.cmp(&b.id));

        let (legacy_fingerprint, legacy_modules) = self.legacy_identity_components(mods, actor)?;
        Ok(CoreIdentity {
            fingerprint,
            legacy_fingerprint,
            modules,
            legacy_modules,
        })
    }

    // 旧 v3 存档的 JSON 元组指纹。仅用于既有可写存档兼容与明确迁移；
    // 新定义一律使用上面的规范二进制编码。不要改动这里的序列化形状。
    fn legacy_identity_components(
        &self,
        mods: &PreparedMods<CoreSpec>,
        actor: bool,
    ) -> Result<([u8; 32], Vec<DefinitionModule>), ModError> {
        use static_data::item::PlacedObject;
        let objects = &self.objects;
        let blocks: Vec<_> = objects.blocks().iter().map(|b| (b.slot, b)).collect();
        let biomes: Vec<_> = objects
            .biomes()
            .iter()
            .map(|b| {
                (
                    b.id.0,
                    &b.name,
                    b.base_height,
                    b.amplitude,
                    b.surface_block,
                    b.subsurface_block,
                    b.stone_block,
                )
            })
            .collect();
        let items: Vec<_> = objects
            .items()
            .iter()
            .map(|i| {
                let places = i.places.map(|p| match p {
                    PlacedObject::Block(id) => (0, u32::from(id)),
                    PlacedObject::VoxelObject(id) => (1, id),
                    PlacedObject::Entity(id) => (2, id.0),
                });
                (
                    i.id,
                    &i.name,
                    i.category.as_u8(),
                    i.sub_category.0,
                    i.tags.iter().map(|t| t.0).collect::<Vec<_>>(),
                    i.mass_grams,
                    i.stack_capacity_grams,
                    i.world_prototype.0,
                    i.version,
                    places,
                )
            })
            .collect();
        let actions: Vec<_> = mods
            .actions
            .table()
            .iter()
            .map(|a| (a.name, a.action.0, a.channel_bit))
            .collect();
        let params: Vec<_> = self
            .params
            .iter()
            .map(|p| (&p.key, p.ty, p.scale, p.value))
            .collect();
        let applied_mods: Vec<_> = mods
            .applied
            .mods
            .iter()
            .map(|m| (&m.id, m.version))
            .collect();
        let domains: Vec<_> = self
            .data
            .domains()
            .into_iter()
            .map(|domain| {
                (
                    domain,
                    self.data
                        .sorted(domain)
                        .into_iter()
                        .map(|e| (e.id, &e.name))
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        let bytes = serde_json::to_vec(&(
            "core-definition-v1",
            &self.profile,
            &applied_mods,
            &domains,
            actor.then_some("actor-v1"),
            self.bindings.as_ref().map(InputBindingPlan::fingerprint),
            &actions,
            &params,
            &blocks,
            &biomes,
            objects.entities(),
            &items,
            self.rules.as_ref().map(PreparedRules::fingerprint),
        ))
        .map_err(|e| ModError::Definition(e.to_string()))?;
        let fingerprint = *blake3::hash(&bytes).as_bytes();
        let objects_module = legacy_module_body(&(&blocks, &biomes, objects.entities(), &items))?;
        let params_module = legacy_module_body(&params)?;
        let input_module = legacy_module_body(&(
            &actions,
            self.bindings.as_ref().map(InputBindingPlan::fingerprint),
        ))?;
        let actors_module = legacy_module_body(&actor.then_some("actor-v1"))?;
        let plugins_module = legacy_module_body(&(&self.profile, &applied_mods, &domains))?;
        let mut modules = vec![
            legacy_module(MODULE_OBJECTS, &objects_module),
            legacy_module(MODULE_PARAMS, &params_module),
            legacy_module(MODULE_INPUT, &input_module),
            legacy_module(MODULE_ACTORS, &actors_module),
            legacy_module(MODULE_PLUGINS, &plugins_module),
        ];
        modules.sort_by(|a, b| a.id.cmp(&b.id));
        Ok((fingerprint, modules))
    }
}

fn legacy_module_body<T: serde::Serialize>(value: &T) -> Result<Vec<u8>, ModError> {
    serde_json::to_vec(value).map_err(|e| ModError::Definition(e.to_string()))
}

fn legacy_module(id: &str, body: &[u8]) -> DefinitionModule {
    DefinitionModule::new(
        id,
        IDENTITY_SECTION_SCHEMA,
        module_digest(id, IDENTITY_SECTION_SCHEMA, body),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        actor::{abilities::ActorAbilityDefinition, build_runtime},
        app::CoreGameBuilder,
        mods::CoreMods,
        rules::{
            identity::{diff_modules, DefinitionIdentity, IDENTITY_SECTION_ID},
            PreparedRules, RuleCheckpoint,
        },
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
        let first = CoreGameBuilder::default()
            .offline_rules(true)
            .prepare()
            .unwrap();
        let second = CoreGameBuilder::default()
            .offline_rules(true)
            .prepare()
            .unwrap();
        let first = first.definition();
        let second = second.definition();
        assert_eq!(first.fingerprint(), second.fingerprint());
        assert_eq!(first.modules(), second.modules());
        assert_eq!(first.legacy_fingerprint(), second.legacy_fingerprint());
        assert_eq!(first.legacy_modules(), second.legacy_modules());
        assert_ne!(first.fingerprint(), first.legacy_fingerprint());
        assert!(!first.uses_legacy_fingerprint());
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
        CoreGameBuilder::new(CoreMods::new().push(ProbeMod), overrides)
            .profile(&["death"])
            .offline_rules(false)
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

        let no_rules = CoreGameBuilder::default()
            .profile(&["death"])
            .prepare()
            .unwrap();
        let death_only = CoreGameBuilder::default()
            .profile(&["death"])
            .offline_rules(false)
            .prepare()
            .unwrap();
        let survival = CoreGameBuilder::default()
            .profile(&["death"])
            .offline_rules(true)
            .prepare()
            .unwrap();
        assert_ne!(
            no_rules.definition().fingerprint(),
            death_only.definition().fingerprint()
        );
        assert_ne!(
            death_only.definition().fingerprint(),
            survival.definition().fingerprint()
        );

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

    #[test]
    fn legacy_v3_archive_restores_without_relaxing_mismatch() {
        let builder = || CoreGameBuilder::default().profile(&["death"]);
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.insert_resource(Time::<Fixed>::from_hz(60.0));
        builder()
            .offline_rules(true)
            .prepare()
            .unwrap()
            .install(&mut app);
        app.finish();
        app.cleanup();

        let step = app.world().resource::<Time<Fixed>>().timestep();
        let mut archive = RuleCheckpoint::freeze(app.world_mut()).unwrap();
        let definition = app.world().resource::<crate::app::GameDefinition>();
        let legacy_definition = definition.legacy_fingerprint();
        let legacy_modules = definition.legacy_modules().to_vec();
        let rules = app.world().resource::<PreparedRules>().fingerprint();
        let mut hash = blake3::Hasher::new();
        hash.update(b"core.simulation.v1");
        hash.update(&rules);
        hash.update(&step.as_nanos().to_le_bytes());
        hash.update(&legacy_definition);
        archive.definition_fingerprint = *hash.finalize().as_bytes();
        let identity_section = archive
            .sections
            .iter_mut()
            .find(|section| section.id == IDENTITY_SECTION_ID)
            .expect("core:identity section");
        identity_section.payload = DefinitionIdentity::new(legacy_modules)
            .unwrap()
            .encode()
            .unwrap();

        let restored = builder()
            .restore_simulation(&archive)
            .expect("legacy v3 archive must stay writable");
        {
            let restored_definition = restored.world().resource::<crate::app::GameDefinition>();
            assert!(restored_definition.uses_legacy_fingerprint());
            assert_eq!(restored_definition.fingerprint(), legacy_definition);
        }

        let mut tampered = archive.clone();
        tampered.definition_fingerprint[0] ^= 0x80;
        assert!(builder().restore_simulation(&tampered).is_err());

        let changed_definition = CoreGameBuilder::default().profile(&["death", "camera"]);
        assert!(changed_definition.restore_simulation(&archive).is_err());
    }
}
