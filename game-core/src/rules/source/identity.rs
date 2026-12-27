use crate::gameplay::death::{Deaths, PendingDespawn};
use crate::privacy::ExactHealth;
use crate::rules::runtime::{Active, State};
use crate::rules::{
    Action, Attribute, Kernel, Node, Phase, Plan, Program, Trigger, MAX_ACTIONS, MAX_RULES,
    MAX_TICKS, MAX_WATCHERS,
};
use crate::rules::{Hunger, RuleTick};
use bevy::prelude::*;
use game_engine::identity::StableEntityId;

struct Encoder(blake3::Hasher);

impl Encoder {
    fn new(domain: &[u8]) -> Self {
        let mut hash = blake3::Hasher::new();
        hash.update(domain);
        Self(hash)
    }

    fn bytes(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    fn u32(&mut self, n: u32) {
        self.bytes(&n.to_le_bytes());
    }

    fn len(&mut self, n: usize) {
        // Program 和 Plan 的预算远小于 u32::MAX。
        self.u32(u32::try_from(n).expect("canonical length exceeds u32"));
    }

    fn name(&mut self, s: &str) {
        self.len(s.len());
        self.bytes(s.as_bytes());
    }

    fn phase(&mut self, phase: Phase) {
        self.bytes(&[match phase {
            Phase::PreCombat => 1,
            Phase::Reaction => 2,
        }]);
    }

    fn node(&mut self, node: Node) {
        match node {
            Node::ObservePre => self.bytes(&[1]),
            Node::Batch(id) => {
                self.bytes(&[2]);
                self.u32(id);
            }
            Node::CommitDamage => self.bytes(&[3]),
            Node::ApplyDamage => self.bytes(&[4]),
            Node::ObserveHealth => self.bytes(&[5]),
            Node::CommitDeath => self.bytes(&[6]),
            Node::Cleanup => self.bytes(&[7]),
        }
    }

    fn finish(self) -> [u8; 32] {
        *self.0.finalize().as_bytes()
    }
}

pub(super) fn fingerprint(program: &Program, plan: &Plan, survival: bool) -> [u8; 32] {
    let mut out = Encoder::new(b"voxeldustry.definition.v1");
    out.name("core:rules");
    out.u32(1); // 规则语义
    out.u32(1); // 整数比较、饱和伤害和死亡投递契约
    out.len(MAX_RULES);
    out.len(MAX_ACTIONS);
    out.len(MAX_WATCHERS);
    out.len(crate::rules::runtime::MAX_COMMANDS);
    out.len(crate::rules::runtime::MAX_CANDIDATES);
    out.len(crate::rules::runtime::MAX_ACTIVE);
    out.u32(MAX_TICKS);
    out.bytes(&[u8::from(survival)]);
    // Program::compile 已按稳定名字排序，禁用项仍在程序中。
    out.len(program.rules().len());
    for rule in program.rules() {
        out.name(&rule.id);
        out.bytes(&[u8::from(rule.enabled)]);
        out.phase(rule.phase);
        out.bytes(&rule.priority.to_le_bytes());
        match rule.trigger {
            Trigger::OnEnter => out.bytes(&[1]),
            Trigger::Interval { ticks } => {
                out.bytes(&[2]);
                out.u32(ticks);
            }
        }
        out.bytes(&[match rule.when.attribute {
            Attribute::Health => 1,
            Attribute::Hunger => 2,
        }]);
        out.bytes(&rule.when.lte.to_le_bytes());
        out.len(rule.actions.len());
        for action in &rule.actions {
            match action {
                Action::Damage { amount } => {
                    out.bytes(&[1]);
                    out.bytes(&amount.to_le_bytes());
                }
                Action::RequestDeath => out.bytes(&[2]),
            }
        }
    }
    out.u32(1); // 调度格式
    out.u32(1); // 阶段顺序与提交策略
    let mut batches: Vec<_> = plan.batches().iter().collect();
    batches.sort_unstable_by_key(|batch| batch.id);
    out.len(batches.len());
    for batch in batches {
        out.u32(batch.id);
        out.phase(batch.phase);
        out.bytes(&[match plan.kernel(batch.id) {
            None => 0,
            Some(Kernel::HealthEnter) => 1,
            Some(Kernel::HealthInterval) => 2,
            Some(Kernel::HungerEnter) => 3,
            Some(Kernel::HungerInterval) => 4,
        }]);
        out.len(batch.rules.len());
        for name in &batch.rules {
            out.name(name);
        }
    }
    out.len(plan.edges().len());
    for &(from, to) in plan.edges() {
        out.node(from);
        out.node(to);
    }
    out.finish()
}

/// 将完整定义指纹与初始化参数组合，槽位名不影响世界身份。
pub fn world_identity(definition: [u8; 32], seed: u64, generator_version: u32) -> [u8; 32] {
    let mut out = Encoder::new(b"voxeldustry.world.v1");
    out.bytes(&definition);
    out.bytes(&seed.to_le_bytes());
    out.u32(generator_version);
    out.finish()
}

fn encode_rule_state(out: &mut Encoder, world: &mut World) {
    let tick = world.get_resource::<RuleTick>().map_or(0, |tick| tick.0);
    out.bytes(&tick.to_le_bytes());
    out.u32(world.get_resource::<Deaths>().map_or(0, |d| d.count));
    let mut query = world.query::<(
        Entity,
        &StableEntityId,
        Option<&ExactHealth>,
        Option<&Hunger>,
        Has<PendingDespawn>,
    )>();
    let state = world.get_resource::<State>();
    let mut entities: Vec<_> = query
        .iter(world)
        .filter(|(entity, _, hp, hunger, dying)| {
            hp.is_some()
                || hunger.is_some()
                || *dying
                || state.is_some_and(|s| s.active.contains_key(entity))
        })
        .collect();
    entities.sort_unstable_by_key(|(_, id, ..)| id.0);
    out.len(entities.len());
    for (entity, id, hp, hunger, dying) in entities {
        out.bytes(&id.0.to_le_bytes());
        out.bytes(&[
            u8::from(dying),
            u8::from(hp.is_some()),
            u8::from(hunger.is_some()),
        ]);
        if let Some(hp) = hp {
            out.bytes(&hp.current.to_le_bytes());
            out.bytes(&hp.max.to_le_bytes());
        }
        if let Some(hunger) = hunger {
            out.bytes(&hunger.current().to_le_bytes());
            out.bytes(&hunger.max().to_le_bytes());
        }
        let active = state.and_then(|s| s.active.get(&entity));
        out.len(active.map_or(0, |entries| entries.len()));
        for (&index, entry) in active.into_iter().flatten() {
            out.len(index);
            match entry {
                Active::Entered => out.bytes(&[1]),
                Active::Due(due) => {
                    out.bytes(&[2]);
                    out.bytes(&due.to_le_bytes());
                }
            }
        }
    }
}

/// 在阶段提交后比较权威实例。没有稳定 ID 的本地实体不参与跨端比较。
/// 保留 v1 字节契约以兼容既有基线与外部比较。
pub fn rules_checksum_v1(world: &mut World) -> [u8; 32] {
    let mut out = Encoder::new(b"voxeldustry.rules.checksum.v1");
    encode_rule_state(&mut out, world);
    out.finish()
}

/// 在 v1 规则状态之外纳入完整死亡运行时：待处理死亡的受理步、投递状态、
/// 投递序号以及生产者序号。正式回归与重演使用此完整校验值。
pub fn rules_checksum_v2(world: &mut World) -> [u8; 32] {
    let mut out = Encoder::new(b"voxeldustry.rules.checksum.v2");
    encode_rule_state(&mut out, world);
    match crate::gameplay::death::checksum_bytes(world) {
        Ok(bytes) => {
            out.bytes(&[1]);
            out.len(bytes.len());
            out.bytes(&bytes);
        }
        Err(_) => out.bytes(&[0]),
    }
    out.finish()
}
