//! 新型宿主检查点的参与者控制/姿态段。
//!
//! 保存常驻的运动、朝向、控制关系、输入、原型和隐私感知需求，不保存
//! `ExactHealth` / `Hunger`：这两个原生组件的权威值由引擎以
//! `ComponentSnapshot` 唯一保存。`Prototype` 与 `CoreRequiredPerception`
//! 逐项保存完整值，缺失与公开（位 0）严格区分，恢复时不触发出生或生存默认值。
//! 编码为魔数 + 版本 + 稳定 ID 升序 JSON，解码后逐项校验。

use std::collections::BTreeSet;

use bevy::prelude::*;
use game_engine::actor::ActorInstance;
use game_engine::identity::StableEntityId;
use game_engine::input::{
    control::{ControlledBy, InputSourceId, LocalPlayer},
    snapshot::PlayerInput,
};
use game_engine::snapshot::MAX_MODULE_PAYLOAD_BYTES;
use serde::{Deserialize, Serialize};

use crate::gameplay::{Facing, Velocity};
use crate::privacy::CoreRequiredPerception;
use crate::static_data::prototype::Prototype;

const MAGIC: &[u8; 8] = b"VXHSPRT1";
const FORMAT_VERSION: u8 = 2;
const MAX_PARTICIPANTS: usize = 4096;

type PoseWire = ([f32; 3], [f32; 4], [f32; 3]);

#[derive(Clone, Debug, PartialEq, Serialize)]
struct Participant {
    pose: Option<PoseWire>,
    velocity: Option<[f32; 3]>,
    facing: Option<[f32; 2]>,
    local: bool,
    source: Option<u64>,
    input: Option<PlayerInput>,
    prototype: Option<u32>,
    perception: Option<u32>,
}

/// 读取显式存在、可为 `null` 的 u32 字段。
///
/// 使用自定义类型而非 `Option<u32>`，是为了让缺失键在 v2 里直接报错；
/// 把缺失的隐私需求静默解释为 `None` 会放宽权限。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RequiredNullableU32(Option<u32>);

impl<'de> Deserialize<'de> for RequiredNullableU32 {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = RequiredNullableU32;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("null or u32")
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(RequiredNullableU32(None))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(RequiredNullableU32(None))
            }

            fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                u32::deserialize(deserializer).map(|value| RequiredNullableU32(Some(value)))
            }

            fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                u32::try_from(value)
                    .map(|value| RequiredNullableU32(Some(value)))
                    .map_err(|_| E::custom("value out of u32 range"))
            }

            fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                u32::try_from(value)
                    .map(|value| RequiredNullableU32(Some(value)))
                    .map_err(|_| E::custom("value out of u32 range"))
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ParticipantWire {
    pose: Option<PoseWire>,
    velocity: Option<[f32; 3]>,
    facing: Option<[f32; 2]>,
    local: bool,
    source: Option<u64>,
    input: Option<PlayerInput>,
    prototype: RequiredNullableU32,
    perception: RequiredNullableU32,
}

impl<'de> Deserialize<'de> for Participant {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let wire = ParticipantWire::deserialize(deserializer)?;
        Ok(Self {
            pose: wire.pose,
            velocity: wire.velocity,
            facing: wire.facing,
            local: wire.local,
            source: wire.source,
            input: wire.input,
            prototype: wire.prototype.0,
            perception: wire.perception.0,
        })
    }
}

impl Participant {
    fn capture(world: &World, entity: Entity) -> Option<Self> {
        let pose = world.get::<Transform>(entity);
        let velocity = world.get::<Velocity>(entity);
        let facing = world.get::<Facing>(entity);
        let local = world.get::<LocalPlayer>(entity).is_some();
        let source = world.get::<ControlledBy>(entity).map(|c| c.source.0);
        let input = world.get::<PlayerInput>(entity).copied();
        let prototype = world.get::<Prototype>(entity).map(|p| (p.0).0);
        let perception = world
            .get::<CoreRequiredPerception>(entity)
            .map(|required| required.0);
        let actor = world.get::<ActorInstance>(entity).is_some();
        if pose.is_none()
            && velocity.is_none()
            && facing.is_none()
            && !local
            && source.is_none()
            && input.is_none()
            && prototype.is_none()
            && perception.is_none()
            && !actor
        {
            return None;
        }
        Some(Self {
            pose: pose.map(|p| {
                (
                    p.translation.to_array(),
                    p.rotation.to_array(),
                    p.scale.to_array(),
                )
            }),
            velocity: velocity.map(|v| v.linear.to_array()),
            facing: facing.map(|f| [f.yaw, f.pitch]),
            local,
            source,
            input,
            prototype,
            perception,
        })
    }

    fn validate(&self) -> Result<(), String> {
        if let Some((pos, rot, size)) = self.pose {
            let pose = Transform {
                translation: Vec3::from_array(pos),
                rotation: Quat::from_array(rot),
                scale: Vec3::from_array(size),
            };
            if !pose.translation.is_finite()
                || !pose.rotation.is_normalized()
                || !pose.scale.is_finite()
            {
                return Err("invalid participant pose".into());
            }
        }
        if self
            .velocity
            .is_some_and(|velocity| !Vec3::from_array(velocity).is_finite())
        {
            return Err("invalid participant velocity".into());
        }
        if self
            .facing
            .is_some_and(|[yaw, pitch]| !yaw.is_finite() || !pitch.is_finite())
        {
            return Err("invalid participant facing".into());
        }
        if self.prototype == Some(0) {
            return Err("invalid participant prototype".into());
        }
        Ok(())
    }

    fn install(self, target: &mut EntityWorldMut<'_>, disk: bool) -> Result<(), String> {
        self.validate()?;
        if let Some((pos, rot, size)) = self.pose {
            let pose = Transform {
                translation: Vec3::from_array(pos),
                rotation: Quat::from_array(rot),
                scale: Vec3::from_array(size),
            };
            target.insert(pose);
        }
        if let Some(velocity) = self.velocity {
            target.insert(Velocity {
                linear: Vec3::from_array(velocity),
            });
        }
        if let Some([yaw, pitch]) = self.facing {
            target.insert(Facing { yaw, pitch });
        }
        if let Some(source) = self.source {
            target.insert(ControlledBy {
                source: InputSourceId(source),
            });
        }
        if let Some(input) = self.input {
            target.insert(if disk { PlayerInput::NONE } else { input });
        }
        if let Some(prototype) = self.prototype {
            target.insert(Prototype::new(prototype));
        }
        if let Some(perception) = self.perception {
            target.insert(CoreRequiredPerception::new(perception));
        }
        if self.local {
            target.insert(LocalPlayer);
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireParticipant {
    id: u64,
    participant: Participant,
}

/// 解码后的参与者段；条目按稳定 ID 升序且无重复。
#[derive(Clone, Debug, PartialEq)]
pub(super) struct ParticipantSet {
    entries: Vec<(u64, Participant)>,
}

impl ParticipantSet {
    pub(super) fn capture(world: &World) -> Result<Self, String> {
        let mut entries = Vec::new();
        for entity_ref in world.iter_entities() {
            let Some(&id) = entity_ref.get::<StableEntityId>() else {
                continue;
            };
            if id.0 == 0 {
                return Err("participant stable id cannot be 0".into());
            }
            if super::classify_presentation_group(world, entity_ref.id())? {
                continue;
            }
            if let Some(participant) = Participant::capture(world, entity_ref.id()) {
                participant.validate()?;
                entries.push((id.0, participant));
            }
        }
        entries.sort_by_key(|(id, _)| *id);
        for pair in entries.windows(2) {
            if pair[0].0 == pair[1].0 {
                return Err(format!("duplicate participant stable id {}", pair[0].0));
            }
        }
        if entries.len() > MAX_PARTICIPANTS {
            return Err("too many participant records".into());
        }
        Ok(Self { entries })
    }

    pub(super) fn validate_subjects(&self, subjects: &BTreeSet<u64>) -> Result<(), String> {
        if self.entries.len() > MAX_PARTICIPANTS {
            return Err("too many participant records".into());
        }
        let mut previous = None;
        for (id, participant) in &self.entries {
            if *id == 0 {
                return Err("participant stable id cannot be 0".into());
            }
            if previous.is_some_and(|previous| *id <= previous) {
                return Err(format!("participant ids not strictly increasing: {id}"));
            }
            previous = Some(*id);
            if !subjects.contains(id) {
                return Err(format!("participant references missing subject {id}"));
            }
            participant.validate()?;
        }
        Ok(())
    }

    pub(super) fn encode(&self) -> Result<Vec<u8>, String> {
        let entries: Vec<WireParticipant> = self
            .entries
            .iter()
            .map(|(id, participant)| WireParticipant {
                id: *id,
                participant: participant.clone(),
            })
            .collect();
        let body = serde_json::to_vec(&entries).map_err(|error| error.to_string())?;
        let mut out = Vec::with_capacity(MAGIC.len() + 1 + body.len());
        out.extend_from_slice(MAGIC);
        out.push(FORMAT_VERSION);
        out.extend_from_slice(&body);
        if out.len() > MAX_MODULE_PAYLOAD_BYTES {
            return Err("participant module exceeds payload budget".into());
        }
        Ok(out)
    }

    pub(super) fn decode(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() > MAX_MODULE_PAYLOAD_BYTES {
            return Err("participant module exceeds payload budget".into());
        }
        if bytes.len() < MAGIC.len() + 1 || &bytes[..MAGIC.len()] != MAGIC {
            return Err("unknown participant module format".into());
        }
        if bytes[MAGIC.len()] != FORMAT_VERSION {
            return Err("unsupported participant module version".into());
        }
        let wire: Vec<WireParticipant> = serde_json::from_slice(&bytes[MAGIC.len() + 1..])
            .map_err(|error| format!("invalid participant module payload: {error}"))?;
        if wire.len() > MAX_PARTICIPANTS {
            return Err("too many participant records".into());
        }
        let mut entries = Vec::with_capacity(wire.len());
        let mut previous = None;
        for item in wire {
            if item.id == 0 {
                return Err("participant stable id cannot be 0".into());
            }
            if previous.is_some_and(|previous| item.id <= previous) {
                return Err(format!(
                    "participant ids not strictly increasing: {}",
                    item.id
                ));
            }
            previous = Some(item.id);
            item.participant.validate()?;
            entries.push((item.id, item.participant));
        }
        Ok(Self { entries })
    }

    pub(super) fn restore(
        self,
        world: &mut World,
        subjects: &BTreeSet<u64>,
        disk: bool,
    ) -> Result<(), String> {
        self.validate_subjects(subjects)?;
        let mut shell_map = std::collections::BTreeMap::new();
        for (entity, &id) in world.query::<(Entity, &StableEntityId)>().iter(world) {
            if shell_map.insert(id.0, entity).is_some() {
                return Err(format!("duplicate destination stable id {}", id.0));
            }
        }
        for (id, participant) in self.entries {
            let &entity = shell_map
                .get(&id)
                .ok_or_else(|| format!("missing destination participant entity {id}"))?;
            participant.install(&mut world.entity_mut(entity), disk)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::gameplay::survival::{Hunger, SurvivalDefaults};
    use crate::privacy::ExactHealth;
    use crate::static_data::prototype::PrototypeId;

    fn entity_by_id(world: &mut World, id: u64) -> Entity {
        world
            .query::<(Entity, &StableEntityId)>()
            .iter(world)
            .find_map(|(entity, stable)| (stable.0 == id).then_some(entity))
            .expect("stable entity")
    }

    fn wire_payload(version: u8, value: serde_json::Value) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(MAGIC);
        payload.push(version);
        payload.extend_from_slice(&serde_json::to_vec(&value).expect("wire JSON"));
        payload
    }

    #[test]
    fn roundtrip_preserves_prototype_perception_and_missing_components() {
        let mut source = World::new();
        source.spawn((
            StableEntityId(1),
            Prototype::new(42),
            CoreRequiredPerception::new(0xA5A5_0102),
        ));
        source.spawn((
            StableEntityId(2),
            Prototype::new(crate::static_data::prototype::PROTOTYPE_DRIFTER),
        ));
        source.spawn((StableEntityId(3), CoreRequiredPerception::new(0b0100)));
        source.spawn((StableEntityId(4), CoreRequiredPerception::PUBLIC));
        source.spawn((StableEntityId(5), Transform::from_xyz(4.0, 5.0, 6.0)));

        let set = ParticipantSet::capture(&source).expect("capture participants");
        assert_eq!(set.entries.len(), 5);
        assert_eq!(set.entries[0].1.prototype, Some(42));
        assert_eq!(set.entries[0].1.perception, Some(0xA5A5_0102));
        assert_eq!(set.entries[1].1.perception, None);
        assert_eq!(set.entries[2].1.prototype, None);
        assert_eq!(set.entries[3].1.perception, Some(0));

        let encoded = set.encode().expect("encode participants");
        let decoded = ParticipantSet::decode(&encoded).expect("decode participants");
        assert_eq!(decoded, set);

        let mut target = World::new();
        let hunger = Hunger::new(9, 10).expect("valid hunger");
        target.insert_resource(
            SurvivalDefaults::new([(PrototypeId(42), 7, hunger)]).expect("valid defaults"),
        );
        for id in 1..=5 {
            target.spawn(StableEntityId(id));
        }
        let subjects: BTreeSet<u64> = (1..=5).collect();
        decoded
            .clone()
            .restore(&mut target, &subjects, false)
            .expect("restore participants");

        let first = entity_by_id(&mut target, 1);
        assert_eq!(target.get::<Prototype>(first).map(|p| (p.0).0), Some(42));
        assert_eq!(
            target.get::<CoreRequiredPerception>(first).map(|p| p.0),
            Some(0xA5A5_0102)
        );
        // 恢复不触发出生或生存默认值，也不写入权威生命/饥饿。
        assert!(target.get::<ExactHealth>(first).is_none());
        assert!(target.get::<Hunger>(first).is_none());

        let second = entity_by_id(&mut target, 2);
        assert_eq!(
            target.get::<Prototype>(second).map(|p| (p.0).0),
            Some(crate::static_data::prototype::PROTOTYPE_DRIFTER)
        );
        assert!(target.get::<CoreRequiredPerception>(second).is_none());

        let third = entity_by_id(&mut target, 3);
        assert!(target.get::<Prototype>(third).is_none());
        assert_eq!(
            target.get::<CoreRequiredPerception>(third).map(|p| p.0),
            Some(0b0100)
        );

        let fourth = entity_by_id(&mut target, 4);
        assert!(target.get::<Prototype>(fourth).is_none());
        assert_eq!(
            target.get::<CoreRequiredPerception>(fourth).map(|p| p.0),
            Some(0),
            "显式 PUBLIC 必须与缺失严格区分"
        );
        assert!(target.get::<ExactHealth>(fourth).is_none());

        let fifth = entity_by_id(&mut target, 5);
        assert_eq!(
            target.get::<Transform>(fifth).map(|t| t.translation),
            Some(Vec3::new(4.0, 5.0, 6.0))
        );
        assert!(target.get::<Prototype>(fifth).is_none());
        assert!(target.get::<CoreRequiredPerception>(fifth).is_none());
    }

    #[test]
    fn restore_keeps_authoritative_health_and_hunger_unchanged() {
        let mut source = World::new();
        source.spawn((
            StableEntityId(7),
            Prototype::new(42),
            CoreRequiredPerception::new(0b0100),
        ));
        let set = ParticipantSet::capture(&source).expect("capture participants");
        let encoded = set.encode().expect("encode participants");
        let decoded = ParticipantSet::decode(&encoded).expect("decode participants");

        let mut target = World::new();
        let hunger = Hunger::new(3, 10).expect("valid hunger");
        let defaults_hunger = Hunger::new(9, 10).expect("valid default hunger");
        target.insert_resource(
            SurvivalDefaults::new([(PrototypeId(42), 99, defaults_hunger)])
                .expect("valid defaults"),
        );
        let entity = target
            .spawn((
                StableEntityId(7),
                ExactHealth { current: 2, max: 8 },
                hunger,
            ))
            .id();
        let subjects = BTreeSet::from([7u64]);
        decoded
            .restore(&mut target, &subjects, true)
            .expect("restore participants");

        assert_eq!(
            target.get::<ExactHealth>(entity),
            Some(&ExactHealth { current: 2, max: 8 })
        );
        assert_eq!(
            target.get::<Hunger>(entity).map(|h| (h.current(), h.max())),
            Some((3, 10))
        );
        assert_eq!(target.get::<Prototype>(entity).map(|p| (p.0).0), Some(42));
        assert_eq!(
            target.get::<CoreRequiredPerception>(entity).map(|p| p.0),
            Some(0b0100)
        );
    }

    #[test]
    fn decode_rejects_wrong_version_bad_values_and_missing_privacy_fields() {
        let valid = serde_json::json!([{
            "id": 1,
            "participant": {
                "local": false,
                "prototype": 42,
                "perception": 1024
            }
        }]);
        let decoded = ParticipantSet::decode(&wire_payload(FORMAT_VERSION, valid.clone()))
            .expect("valid wire");
        assert_eq!(decoded.entries[0].1.prototype, Some(42));
        assert_eq!(decoded.entries[0].1.perception, Some(1024));

        for version in [1, FORMAT_VERSION + 1] {
            assert!(ParticipantSet::decode(&wire_payload(version, valid.clone())).is_err());
        }

        let missing_prototype = serde_json::json!([{
            "id": 1,
            "participant": { "local": false, "perception": 4 }
        }]);
        assert!(ParticipantSet::decode(&wire_payload(FORMAT_VERSION, missing_prototype)).is_err());

        let missing_perception = serde_json::json!([{
            "id": 1,
            "participant": { "local": false, "prototype": 42 }
        }]);
        assert!(ParticipantSet::decode(&wire_payload(FORMAT_VERSION, missing_perception)).is_err());

        for bad in [
            serde_json::json!([{
                "id": 1,
                "participant": { "local": false, "prototype": 0, "perception": 4 }
            }]),
            serde_json::json!([{
                "id": 1,
                "participant": { "local": false, "prototype": -1, "perception": 4 }
            }]),
            serde_json::json!([{
                "id": 1,
                "participant": { "local": false, "prototype": 42, "perception": -1 }
            }]),
            serde_json::json!([{
                "id": 1,
                "participant": { "local": false, "prototype": 42, "perception": 4, "extra": 1 }
            }]),
        ] {
            assert!(
                ParticipantSet::decode(&wire_payload(FORMAT_VERSION, bad)).is_err(),
                "坏数据必须被拒绝"
            );
        }

        let missing_subject = valid;
        let decoded = ParticipantSet::decode(&wire_payload(FORMAT_VERSION, missing_subject))
            .expect("valid wire");
        assert!(decoded.validate_subjects(&BTreeSet::new()).is_err());
    }
}
