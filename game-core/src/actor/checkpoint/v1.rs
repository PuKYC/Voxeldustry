//! V1 只保存稳定键与逻辑状态。编译索引依赖宿主冻结的状态图和注册表。

mod actor;
#[cfg(test)]
mod tests;
mod values;

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use game_engine::actor::*;
use game_engine::identity::StableEntityId;
use serde::{Deserialize, Serialize};

use super::{ActorCheckpoint, ActorInputProducers};
use actor::{Actor, Effect, Event, Key, Source};
use values::{Attributes, Tags};

#[derive(Serialize, Deserialize)]
enum Versioned {
    V1(ActorCheckpointV1),
}

#[derive(Serialize, Deserialize)]
enum ActorCheckpointV1 {
    Absent,
    Present(Box<Snapshot>),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    machine_id: String,
    tick: u64,
    fixed_timestep: Duration,
    next_producer: u32,
    next_source_token: u64,
    timers: Vec<(u64, Key, u64)>,
    initial: Vec<(u64, Effect)>,
    inbox: Vec<Message>,
    entities: Vec<EntityState>,
    inputs: Vec<Input>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    source: u64,
    id: u32,
    sequence: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EntityState {
    entity: u64,
    actor: Option<Actor>,
    attributes: Option<Attributes>,
    tags: Option<Tags>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Message {
    target: u64,
    producer: u32,
    sequence: u64,
    body: Body,
}

#[derive(Serialize, Deserialize)]
enum Body {
    Actor(Event),
    Set(u64, Source),
    Remove(u64),
}

impl From<InboxParts<StableEntityId>> for Message {
    fn from(value: InboxParts<StableEntityId>) -> Self {
        let (target, order, body) = match value {
            InboxParts::Actor(e, o, event) => (e, o, Body::Actor(event.into())),
            InboxParts::Capability(e, o, update) => {
                let body = match update {
                    CapabilityUpdate::Set(token, source) => Body::Set(token.0, source.into()),
                    CapabilityUpdate::Remove(token) => Body::Remove(token.0),
                };
                (e, o, body)
            }
        };
        Self {
            target: target.0,
            producer: order.producer,
            sequence: order.sequence,
            body,
        }
    }
}

impl From<Message> for InboxParts<StableEntityId> {
    fn from(value: Message) -> Self {
        let target = StableEntityId(value.target);
        let order = ActorOrder {
            producer: value.producer,
            sequence: value.sequence,
        };
        let update = match value.body {
            Body::Actor(event) => return Self::Actor(target, order, event.into()),
            Body::Set(id, source) => CapabilityUpdate::Set(SourceToken(id), source.into()),
            Body::Remove(id) => CapabilityUpdate::Remove(SourceToken(id)),
        };
        Self::Capability(target, order, update)
    }
}

impl ActorCheckpoint {
    /// 编码独立的 Actor 段。宿主负责保存匹配的规则版本和其他玩法段。
    pub fn encode_v1(&self) -> Result<Vec<u8>, String> {
        let state = match self.parts.clone() {
            None if self.inputs.is_empty() => ActorCheckpointV1::Absent,
            None => return Err("Actor inputs without runtime".into()),
            Some(parts) => ActorCheckpointV1::Present(Box::new(self.snapshot(parts))),
        };
        serde_json::to_vec(&Versioned::V1(state)).map_err(|e| e.to_string())
    }

    /// 解码独立的 Actor 段。注册表、目标壳和运行时约束仍由 `restore` 验证。
    pub fn decode_v1(bytes: &[u8]) -> Result<Self, String> {
        let Versioned::V1(state) = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        match state {
            ActorCheckpointV1::Absent => Ok(Self {
                parts: None,
                inputs: BTreeMap::new(),
            }),
            ActorCheckpointV1::Present(snapshot) => snapshot.into_checkpoint(),
        }
    }

    fn snapshot(&self, parts: WorldParts<StableEntityId>) -> Snapshot {
        let r = parts.runtime;
        Snapshot {
            machine_id: parts.machine_id,
            tick: r.tick,
            fixed_timestep: r.fixed_timestep,
            next_producer: r.allocator.next_producer,
            next_source_token: r.allocator.next_source_token,
            timers: r
                .timers
                .entries
                .into_iter()
                .map(|t| (t.target.0, t.key.into(), t.remaining_ticks))
                .collect(),
            initial: r
                .initial
                .into_iter()
                .map(|(e, v)| (e.0, v.into()))
                .collect(),
            inbox: r.inbox.into_iter().map(Into::into).collect(),
            entities: parts
                .entities
                .into_iter()
                .map(|e| EntityState {
                    entity: e.entity.0,
                    actor: e.actor.map(Into::into),
                    attributes: e.attributes.map(Into::into),
                    tags: e.tags.map(Into::into),
                })
                .collect(),
            inputs: self
                .inputs
                .iter()
                .map(|(&source, p)| Input {
                    source,
                    id: p.id,
                    sequence: p.sequence,
                })
                .collect(),
        }
    }
}

impl Snapshot {
    fn into_checkpoint(self) -> Result<ActorCheckpoint, String> {
        let mut inputs = BTreeMap::new();
        for p in self.inputs {
            let producer = ActorProducerParts::new(p.id, p.sequence);
            if inputs.insert(p.source, producer).is_some() {
                return Err(format!("duplicate Actor input source {}", p.source));
            }
        }
        ActorInputProducers::from_parts(&inputs, self.next_producer)?;
        let allocator = ExtensionIdAllocatorParts::new(self.next_producer, self.next_source_token);
        let mut runtime = RuntimeParts::new(self.tick, allocator);
        runtime.fixed_timestep = self.fixed_timestep;
        runtime.timers = TimerQueueParts::new(
            self.timers
                .into_iter()
                .map(|(target, key, remaining_ticks)| TimerQueueEntryParts {
                    target: StableEntityId(target),
                    key: key.into(),
                    remaining_ticks,
                })
                .collect(),
        );
        runtime.initial = self
            .initial
            .into_iter()
            .map(|(e, v)| (StableEntityId(e), v.into()))
            .collect();
        runtime.inbox = self.inbox.into_iter().map(Into::into).collect();
        let mut parts = WorldParts::new(self.machine_id, runtime);
        let mut ids = HashSet::new();
        for e in self.entities {
            if !ids.insert(e.entity) {
                return Err(format!("duplicate StableEntityId {}", e.entity));
            }
            let mut item = EntityParts::new(StableEntityId(e.entity));
            item.actor = e.actor.map(Into::into);
            item.attributes = e.attributes.map(Into::into);
            item.tags = e.tags.map(Into::into);
            parts.entities.push(item);
        }
        Ok(ActorCheckpoint {
            parts: Some(parts),
            inputs,
        })
    }
}
