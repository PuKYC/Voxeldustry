//! 固定步清理完成后捕获；恢复时宿主已经重建实体壳和 Actor 运行时。
use super::*;
use game_engine::actor::ActorProducerParts;
use std::collections::BTreeSet;

mod codec;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DeathCheckpoint {
    count: u32,
    producer: ActorProducerParts,
    tick: u64,
    entries: BTreeMap<u64, PendingDeath>,
}

fn identities(world: &mut World) -> Result<BTreeMap<u64, Entity>, String> {
    let mut ids = BTreeMap::new();
    for (entity, id) in world.query::<(Entity, &StableEntityId)>().iter(world) {
        if ids.insert(id.0, entity).is_some() {
            return Err(format!("duplicate StableEntityId {}", id.0));
        }
    }
    Ok(ids)
}

impl DeathCheckpoint {
    pub(crate) fn tick(&self) -> u64 {
        self.tick
    }

    /// 只读预检：结构、交付顺序与主体引用；不安装死亡运行时资源。
    pub(crate) fn validate_subjects(&self, subjects: &BTreeSet<u64>) -> Result<(), String> {
        self.encode()?;
        for &id in self.entries.keys() {
            if !subjects.contains(&id) {
                return Err(format!("missing pending death target {id}"));
            }
        }
        Ok(())
    }

    pub(crate) fn validate_read_only(&self, world: &mut World) -> Result<(), String> {
        if world
            .query_filtered::<Entity, With<PendingDespawn>>()
            .iter(world)
            .next()
            .is_some()
        {
            return Err("unexpected PendingDespawn in read-only destination".into());
        }
        let mut ids = BTreeSet::new();
        let mut duplicates = Vec::new();
        for (entity, id) in world.query::<(Entity, &StableEntityId)>().iter(world) {
            if !ids.insert(id.0) {
                duplicates.push(id.0);
            }
            let _ = entity;
        }
        if !duplicates.is_empty() {
            return Err(format!("duplicate StableEntityId {}", duplicates[0]));
        }
        self.validate_subjects(&ids)
    }

    pub(crate) fn capture(world: &mut World) -> Result<Self, String> {
        let ids = identities(world)?;
        let markers = world
            .query_filtered::<Entity, With<PendingDespawn>>()
            .iter(world)
            .count();
        let pending = world
            .get_resource::<PendingDeaths>()
            .ok_or("missing PendingDeaths")?;
        if markers != pending.entries.len() {
            return Err("pending death marker count mismatch".into());
        }
        let mut entries = BTreeMap::new();
        for (&(id, entity), &record) in &pending.entries {
            let id = id.ok_or_else(|| format!("missing StableEntityId for pending {entity:?}"))?;
            if ids.get(&id) != Some(&entity) || world.get::<PendingDespawn>(entity).is_none() {
                return Err(format!("pending death identity or marker mismatch: {id}"));
            }
            entries.insert(id, record);
        }
        Ok(Self {
            count: world
                .get_resource::<Deaths>()
                .ok_or("missing Deaths")?
                .count,
            producer: world
                .get_resource::<DeathProducer>()
                .ok_or("missing DeathProducer")?
                .0
                .to_parts(),
            tick: pending.tick,
            entries,
        })
    }

    pub(crate) fn restore(self, world: &mut World) -> Result<(), String> {
        let pending = world
            .get_resource::<PendingDeaths>()
            .ok_or("missing PendingDeaths")?;
        if pending.tick != 0
            || !pending.entries.is_empty()
            || world
                .query_filtered::<Entity, With<PendingDespawn>>()
                .iter(world)
                .next()
                .is_some()
        {
            return Err("death restore requires a fresh world".into());
        }
        let installed = world
            .get_resource::<DeathProducer>()
            .ok_or("missing DeathProducer")?;
        let allocator = world
            .get_resource::<ExtensionIdAllocator>()
            .ok_or("missing ExtensionIdAllocator")?;
        if installed.0.id() != self.producer.id
            || self.producer.id >= allocator.to_parts().next_producer
        {
            return Err("death producer ID mismatch".into());
        }
        let producer = ActorProducer::from_parts(self.producer).map_err(|e| e.to_string())?;
        let ids = identities(world)?;
        let mut entries = BTreeMap::new();
        for (id, record) in self.entries {
            let &entity = ids
                .get(&id)
                .ok_or_else(|| format!("missing pending death target {id}"))?;
            entries.insert((Some(id), entity), record);
        }
        for &(_, entity) in entries.keys() {
            world.entity_mut(entity).insert(PendingDespawn);
        }
        world.insert_resource(Deaths { count: self.count });
        world.insert_resource(DeathProducer(producer));
        world.insert_resource(PendingDeaths {
            tick: self.tick,
            entries,
        });
        Ok(())
    }
}
