//! core:rules v1：小端版本、定义指纹、已完成步、记录数，随后按稳定 ID 和规则名排列。
//! 死亡计数和待处理死亡由 DeathCheckpoint 单独保存。
use super::{
    runtime::{Active, State},
    Hunger, PreparedRules, RuleFault, RuleTick,
};
use crate::privacy::ExactHealth;
use bevy::prelude::*;
use game_engine::{
    identity::StableEntityId,
    rules::{Attribute, Rule, Trigger, MAX_TICKS},
    save::MAX_SECTION_PAYLOAD_LEN,
};
use std::collections::BTreeMap;

const VERSION: u16 = 1;
const MAX_ENTRIES: usize = super::runtime::MAX_ACTIVE;
const MAX_BYTES: usize = MAX_SECTION_PAYLOAD_LEN as usize;
const MAX_NAME: usize = 64 + 1 + 64;

#[derive(Debug)]
struct Entry {
    id: u64,
    name: String,
    // None 为 Entered；Some 为相对于已完成步的剩余步数。
    remaining: Option<u32>,
}

/// 独立于局部 Entity 和规则下标的动态规则段。
#[derive(Debug)]
pub struct RuleStateV1 {
    definition: [u8; 32],
    tick: RuleTick,
    entries: Vec<Entry>,
}

fn prepared(world: &World) -> Result<&PreparedRules, String> {
    if let Some(reason) = world.get_resource::<RuleFault>().and_then(|f| f.0.as_ref()) {
        return Err(format!("faulted rules: {reason}"));
    }
    world
        .get_resource::<PreparedRules>()
        .ok_or_else(|| "missing rules".into())
}

fn subjects(world: &mut World) -> Result<BTreeMap<u64, Entity>, String> {
    let mut ids = BTreeMap::new();
    let mut query = world.query::<(
        Entity,
        Option<&StableEntityId>,
        Has<ExactHealth>,
        Has<Hunger>,
    )>();
    for (entity, id, health, hunger) in query.iter(world) {
        let Some(&StableEntityId(id)) = id else {
            if health || hunger {
                return Err(format!("missing StableEntityId for {entity:?}"));
            }
            continue;
        };
        if id == 0 || ids.insert(id, entity).is_some() {
            return Err(format!("invalid or duplicate StableEntityId {id}"));
        }
    }
    Ok(ids)
}

fn check_subject(world: &World, entity: Entity, id: u64, rule: &Rule) -> Result<(), String> {
    if !rule.enabled
        || world.get::<ExactHealth>(entity).is_none()
        || (rule.when.attribute == Attribute::Hunger && world.get::<Hunger>(entity).is_none())
    {
        return Err(format!("invalid subject {id} for rule {}", rule.id));
    }
    Ok(())
}

fn take<const N: usize>(input: &mut &[u8]) -> Result<[u8; N], String> {
    let (value, rest) = input.split_first_chunk().ok_or("truncated core:rules")?;
    *input = rest;
    Ok(*value)
}

impl RuleStateV1 {
    /// 在固定步完成后采集，不保存派生计时索引。
    pub fn capture(world: &mut World) -> Result<Self, String> {
        let subjects = subjects(world)?;
        let rules = prepared(world)?;
        let tick = *world.get_resource::<RuleTick>().ok_or("missing RuleTick")?;
        let state = world.get_resource::<State>().ok_or("missing rule state")?;
        let mut entries = Vec::new();
        let mut observed = 0;
        // Program 的下标按完整规则名升序分配。
        for (id, entity) in subjects {
            let Some(active) = state.active.get(&entity) else {
                continue;
            };
            observed += 1;
            for (&index, &value) in active {
                if entries.len() == MAX_ENTRIES {
                    return Err("too many active rules".into());
                }
                let rule = rules
                    .program
                    .rules()
                    .get(index)
                    .ok_or("unknown active rule")?;
                check_subject(world, entity, id, rule)?;
                let remaining = match value {
                    Active::Entered => None,
                    Active::Due(due) => Some(
                        due.checked_sub(tick.0)
                            .and_then(|n| u32::try_from(n).ok())
                            .ok_or("invalid rule deadline")?,
                    ),
                };
                let entry = Entry {
                    id,
                    name: rule.id.clone(),
                    remaining,
                };
                entry.active(rule, tick)?;
                entries.push(entry);
            }
        }
        if observed != state.active.len() {
            return Err("active rule subject missing or without StableEntityId".into());
        }
        let snapshot = Self {
            definition: rules.fingerprint(),
            tick,
            entries,
        };
        snapshot.validate()?;
        Ok(snapshot)
    }

    fn validate(&self) -> Result<usize, String> {
        if self.entries.len() > MAX_ENTRIES
            || self.tick.0 == u64::MAX
            || (self.tick.0 == 0 && !self.entries.is_empty())
        {
            return Err("invalid rule tick or entry count".into());
        }
        let mut size = 2 + 32 + 8 + 4;
        let mut previous = None;
        for entry in &self.entries {
            let key = (entry.id, entry.name.as_str());
            if entry.id == 0
                || !(1..=MAX_NAME).contains(&entry.name.len())
                || previous.is_some_and(|p| p >= key)
            {
                return Err("invalid or unordered active rule key".into());
            }
            previous = Some(key);
            size += 8 + 1 + entry.name.len() + 1;
            if let Some(n) = entry.remaining {
                if !(1..=MAX_TICKS).contains(&n) || self.tick.0.checked_add(u64::from(n)).is_none()
                {
                    return Err("invalid remaining rule ticks".into());
                }
                size += 4;
            }
        }
        if size > MAX_BYTES {
            return Err("core:rules too large".into());
        }
        Ok(size)
    }

    /// 编码有界的 core:rules 负载。
    pub fn encode(&self) -> Result<Vec<u8>, String> {
        let mut bytes = Vec::with_capacity(self.validate()?);
        bytes.extend(VERSION.to_le_bytes());
        bytes.extend(self.definition);
        bytes.extend(self.tick.0.to_le_bytes());
        bytes.extend((self.entries.len() as u32).to_le_bytes());
        for entry in &self.entries {
            bytes.extend(entry.id.to_le_bytes());
            bytes.push(entry.name.len() as u8);
            bytes.extend_from_slice(entry.name.as_bytes());
            bytes.push(u8::from(entry.remaining.is_some()));
            if let Some(n) = entry.remaining {
                bytes.extend(n.to_le_bytes());
            }
        }
        Ok(bytes)
    }

    /// 检查结构和顺序；实际周期和主体在绑定冻结程序时校验。
    pub fn decode(mut bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() > MAX_BYTES || u16::from_le_bytes(take(&mut bytes)?) != VERSION {
            return Err("invalid core:rules size or version".into());
        }
        let definition = take(&mut bytes)?;
        let tick = RuleTick(u64::from_le_bytes(take(&mut bytes)?));
        let count = u32::from_le_bytes(take(&mut bytes)?) as usize;
        if count > MAX_ENTRIES || count > bytes.len() / 11 {
            return Err("invalid active rule count".into());
        }
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            let id = u64::from_le_bytes(take(&mut bytes)?);
            let [len] = take(&mut bytes)?;
            let (name, rest) = bytes
                .split_at_checked(usize::from(len))
                .ok_or("truncated rule name")?;
            let name = std::str::from_utf8(name)
                .map_err(|_| "invalid rule name")?
                .to_owned();
            bytes = rest;
            let remaining = match take(&mut bytes)? {
                [0] => None,
                [1] => Some(u32::from_le_bytes(take(&mut bytes)?)),
                _ => return Err("invalid active rule tag".into()),
            };
            entries.push(Entry {
                id,
                name,
                remaining,
            });
        }
        if !bytes.is_empty() {
            return Err("trailing core:rules bytes".into());
        }
        let snapshot = Self {
            definition,
            tick,
            entries,
        };
        snapshot.validate()?;
        Ok(snapshot)
    }

    /// 只读预检：校验定义、时钟、主体引用、规则启用与计时状态，不安装资源。
    pub(crate) fn validate_readonly(
        &self,
        rules: &PreparedRules,
        expected_tick: RuleTick,
        subjects: &BTreeMap<u64, (bool, bool)>,
    ) -> Result<(), String> {
        if self.definition != rules.fingerprint() {
            return Err("rule fingerprint mismatch".into());
        }
        if self.tick != expected_tick {
            return Err("rule tick mismatch".into());
        }
        for entry in &self.entries {
            let Some(&(health, hunger)) = subjects.get(&entry.id) else {
                return Err(format!("missing rule subject {}", entry.id));
            };
            let index = rules
                .program
                .rule_id(&entry.name)
                .ok_or_else(|| format!("unknown rule {}", entry.name))?;
            let rule = &rules.program.rules()[index];
            if !rule.enabled
                || !health
                || (rule.when.attribute == Attribute::Hunger && !hunger)
            {
                return Err(format!("invalid subject {} for rule {}", entry.id, rule.id));
            }
            entry.active(rule, self.tick)?;
        }
        Ok(())
    }

    /// 在已建壳且尚未运行的候选世界恢复。保留上一步采样结果，不重新判断属性值。
    pub fn restore(self, world: &mut World) -> Result<(), String> {
        let subjects = subjects(world)?;
        let rules = prepared(world)?;
        if self.definition != rules.fingerprint() {
            return Err("rule fingerprint mismatch".into());
        }
        if world
            .get_resource::<RuleTick>()
            .is_some_and(|tick| tick.0 != 0)
            || world
                .get_resource::<State>()
                .is_some_and(|s| !s.active.is_empty())
        {
            return Err("rule restore requires a fresh world".into());
        }
        let mut state = State::default();
        for entry in self.entries {
            let &entity = subjects
                .get(&entry.id)
                .ok_or_else(|| format!("missing rule subject {}", entry.id))?;
            let index = rules
                .program
                .rule_id(&entry.name)
                .ok_or_else(|| format!("unknown rule {}", entry.name))?;
            let rule = &rules.program.rules()[index];
            check_subject(world, entity, entry.id, rule)?;
            state.set(entity, index, Some(entry.active(rule, self.tick)?));
        }
        world.insert_resource(self.tick);
        world.insert_resource(state);
        Ok(())
    }
}

impl Entry {
    fn active(&self, rule: &Rule, tick: RuleTick) -> Result<Active, String> {
        match (rule.trigger, self.remaining) {
            (Trigger::OnEnter, None) => Ok(Active::Entered),
            (Trigger::Interval { ticks }, Some(n)) if (1..=ticks).contains(&n) => tick
                .0
                .checked_add(u64::from(n))
                .map(Active::Due)
                .ok_or_else(|| "rule timer overflow".into()),
            _ => Err(format!(
                "invalid active state for {}: {}",
                self.id, self.name
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gameplay::{DeathPlugin, GameplayPlugin};
    use game_engine::rules::Program;

    fn app() -> App {
        let built = PreparedRules::builtin(true).unwrap();
        let mut rules = built.program.rules().to_vec();
        let mut enter = rules[built.program.rule_id("core:starvation").unwrap()].clone();
        enter.id = "test:enter".into();
        enter.trigger = Trigger::OnEnter;
        rules.push(enter);
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .insert_resource(PreparedRules::new(Program::compile(rules).unwrap(), true))
            .add_plugins((GameplayPlugin, DeathPlugin));
        app
    }

    fn spawn(world: &mut World, id: u64) -> Entity {
        world
            .spawn((
                StableEntityId(id),
                ExactHealth::full(10),
                Hunger::new(0, 10).unwrap(),
            ))
            .id()
    }

    fn snapshot() -> RuleStateV1 {
        let mut source = app();
        let world = source.world_mut();
        let rules = world.resource::<PreparedRules>();
        let interval = rules.program.rule_id("core:starvation").unwrap();
        let enter = rules.program.rule_id("test:enter").unwrap();
        world.insert_resource(RuleTick(190));
        for id in [42, 7] {
            let entity = spawn(world, id);
            let mut state = world.resource_mut::<State>();
            state.set(entity, enter, Some(Active::Entered));
            state.set(entity, interval, Some(Active::Due(220)));
        }
        RuleStateV1::capture(world).unwrap()
    }

    #[test]
    fn remap_preserves_entered_and_wakes_unchanged_subject_at_220() {
        let saved = snapshot();
        assert_eq!(
            saved
                .entries
                .iter()
                .map(|e| (e.id, e.name.as_str()))
                .collect::<Vec<_>>(),
            [
                (7, "core:starvation"),
                (7, "test:enter"),
                (42, "core:starvation"),
                (42, "test:enter")
            ]
        );
        let bytes = saved.encode().unwrap();
        let mut target = app();
        let world = target.world_mut();
        world.spawn_empty();
        let entity = spawn(world, 7);
        spawn(world, 42);
        RuleStateV1::decode(&bytes).unwrap().restore(world).unwrap();
        assert_eq!(
            RuleStateV1::capture(world).unwrap().encode().unwrap(),
            bytes
        );
        for _ in 191..220 {
            world.run_schedule(FixedUpdate);
        }
        assert_eq!(world.get::<ExactHealth>(entity).unwrap().current, 10);
        world.run_schedule(FixedUpdate);
        assert_eq!(world.resource::<RuleTick>().0, 220);
        assert_eq!(world.get::<ExactHealth>(entity).unwrap().current, 9);
    }

    #[test]
    fn rejects_corrupt_or_unbounded_payloads() {
        let bytes = snapshot().encode().unwrap();
        for end in 0..bytes.len() {
            assert!(RuleStateV1::decode(&bytes[..end]).is_err());
        }
        let mut trailing = bytes.clone();
        trailing.push(0);
        assert!(RuleStateV1::decode(&trailing).is_err());
        assert!(RuleStateV1::decode(&vec![0; MAX_BYTES + 1]).is_err());

        let first = 2 + 32 + 8 + 4;
        let tag = first + 9 + "core:starvation".len();
        let second_subject = tag + 5 + 10 + "test:enter".len();
        for (start, len, byte) in [
            (0, 2, 0),
            (34, 8, 0),
            (42, 4, 255),
            (first, 8, 0),
            (first + 8, 1, 255),
            (first + 9, 1, 255),
            (tag, 1, 2),
            (tag + 1, 4, 0),
            (tag + 1, 4, 255),
            (second_subject, 1, 7),
            (second_subject, 1, 6),
        ] {
            let mut bad = bytes.clone();
            bad[start..start + len].fill(byte);
            assert!(RuleStateV1::decode(&bad).is_err(), "offset {start}");
        }
        let mut overflow = bytes;
        overflow[34..42].copy_from_slice(&(u64::MAX - 29).to_le_bytes());
        assert!(RuleStateV1::decode(&overflow).is_err());
    }

    #[test]
    fn capture_rejects_bad_timers_and_missing_subjects() {
        let mut source = app();
        let world = source.world_mut();
        let index = world
            .resource::<PreparedRules>()
            .program
            .rule_id("core:starvation")
            .unwrap();
        world.insert_resource(RuleTick(190));
        let entity = spawn(world, 7);
        for value in [
            Active::Due(189),
            Active::Due(190),
            Active::Due(251),
            Active::Due(u64::MAX),
            Active::Entered,
        ] {
            world
                .resource_mut::<State>()
                .set(entity, index, Some(value));
            assert!(RuleStateV1::capture(world).is_err(), "{value:?}");
        }
        for due in [191, 250] {
            world
                .resource_mut::<State>()
                .set(entity, index, Some(Active::Due(due)));
            let saved = RuleStateV1::capture(world).unwrap();
            assert_eq!(saved.entries[0].remaining, Some((due - 190) as u32));
        }
        world.entity_mut(entity).remove::<StableEntityId>();
        assert!(RuleStateV1::capture(world).is_err());
        world.despawn(entity);
        assert!(RuleStateV1::capture(world).is_err());
    }

    #[test]
    fn invalid_bindings_do_not_publish_partial_state() {
        let mut target = app();
        let world = target.world_mut();
        spawn(world, 7);
        assert!(snapshot().restore(world).is_err());
        let entity = spawn(world, 42);
        for change in 0..4 {
            let mut bad = snapshot();
            match change {
                0 => bad.definition[0] ^= 1,
                1 => bad.entries[2].name = "core:missing".into(),
                2 => bad.entries[2].remaining = Some(61),
                _ => bad.entries[3].remaining = Some(1),
            }
            let bytes = bad.encode().unwrap();
            assert!(RuleStateV1::decode(&bytes).unwrap().restore(world).is_err());
            assert_eq!(world.resource::<RuleTick>().0, 0);
            assert!(world.resource::<State>().active.is_empty());
        }
        world.entity_mut(entity).remove::<Hunger>();
        assert!(snapshot().restore(world).is_err());
        spawn(world, 42);
        assert!(RuleStateV1::capture(world).is_err());
        assert!(snapshot().restore(world).is_err());
    }
}
