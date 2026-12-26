//! 单独运行实际装配的规则，避免生存实体进入位姿校验或被位姿回滚清理。
use super::{VerificationError, VerificationReport, VerifyOptions};
use crate::{
    gameplay::{death::DeathRequest, DeathPlugin, EngineSetPlugin},
    privacy::ExactHealth,
    rules::{
        source::{installed, rules_checksum_v1},
        DamageEvent, EventDeath, Hunger, PreparedRules, RuleCheckpoint, RuleFault, RuleTick,
    },
};
use bevy::{ecs::message::Messages, prelude::*};
use game_engine::identity::StableEntityId;
use std::collections::HashMap;

#[derive(Debug, PartialEq, Eq)]
struct Step {
    checksum: [u8; 32],
    damage: Vec<(u64, i32)>,
    requests: Vec<u64>,
    deaths: Vec<u64>,
}

impl Step {
    fn compare(&self, world: &mut World, tick: u32) -> Result<(), String> {
        let actual = step(world, tick)?;
        if self.damage != actual.damage {
            return Err("伤害目标、数值或顺序不同".into());
        }
        if self.requests != actual.requests {
            return Err("死亡请求序列不同".into());
        }
        if self.deaths != actual.deaths {
            return Err("死亡事件序列不同".into());
        }
        if self.checksum != actual.checksum {
            return Err(format!(
                "规则校验值不同：{:02x?} / {:02x?}",
                self.checksum, actual.checksum
            ));
        }
        Ok(())
    }
}

fn empty(rules: PreparedRules) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .insert_resource(rules)
        .add_plugins((EngineSetPlugin, DeathPlugin));
    app.finish();
    app.cleanup();
    app
}

fn seeded(rules: PreparedRules) -> Result<App, String> {
    let mut app = empty(rules);
    // 首步死亡、饥饿致死、持续饥饿、反复退出/进入饥饿。
    for (id, hp, food) in [(1, 0, 10), (2, 1, 0), (3, 100, 0), (4, 100, 10)] {
        app.world_mut().spawn((
            StableEntityId(id),
            ExactHealth {
                current: hp,
                max: 100,
            },
            Hunger::new(food, 10)?,
        ));
    }
    Ok(app)
}

fn replay_from(world: &mut World) -> Result<App, String> {
    let checkpoint = RuleCheckpoint::capture(world)?;
    let mut replay = empty(world.resource::<PreparedRules>().clone());
    checkpoint.restore(replay.world_mut())?;
    if rules_checksum_v1(world) != rules_checksum_v1(replay.world_mut()) {
        return Err("恢复瞬间规则校验值不一致".into());
    }
    Ok(replay)
}

fn step(world: &mut World, tick: u32) -> Result<Step, String> {
    // 清理阶段可能已销毁目标，必须在步前记录本世界的 Entity 映射。
    let mut ids = HashMap::new();
    for (entity, id, mut hunger) in world
        .query::<(Entity, &StableEntityId, &mut Hunger)>()
        .iter_mut(world)
    {
        ids.insert(entity, id.0);
        if id.0 == 4 && tick % 20 == 2 {
            hunger.set_current(if tick % 40 == 2 { 0 } else { 10 });
        }
    }
    world.run_schedule(FixedUpdate);
    if let Some(reason) = &world.resource::<RuleFault>().0 {
        return Err(reason.clone());
    }
    if world.resource::<RuleTick>().0 != u64::from(tick) {
        return Err("规则时钟未按固定步推进".into());
    }
    // 命令保留提交顺序和重复次数。仅在所有消费系统执行完后取走本步消息。
    let id = |entity| ids.get(&entity).copied().ok_or("规则输出指向未知探针");
    Ok(Step {
        checksum: rules_checksum_v1(world),
        damage: world
            .resource_mut::<Messages<DamageEvent>>()
            .drain()
            .map(|event| id(event.entity).map(|target| (target, event.amount)))
            .collect::<Result<_, _>>()?,
        requests: world
            .resource_mut::<Messages<DeathRequest>>()
            .drain()
            .map(|request| id(request.0))
            .collect::<Result<_, _>>()?,
        deaths: world
            .resource_mut::<Messages<EventDeath>>()
            .drain()
            .map(|event| id(event.entity))
            .collect::<Result<_, _>>()?,
    })
}

pub(super) struct Probes {
    live: App,
    other: App,
}

impl Probes {
    pub(super) fn new(a: &World, b: &World) -> Result<Self, String> {
        let prepare =
            |world| installed(world, true).map(|program| PreparedRules::new(program, true));
        let (a, b) = (prepare(a)?, prepare(b)?);
        if a.fingerprint() != b.fingerprint() {
            return Err("双跑规则定义不一致".into());
        }
        Ok(Self {
            live: seeded(a)?,
            other: seeded(b)?,
        })
    }

    pub(super) fn verify(
        mut self,
        options: VerifyOptions,
        run_ticks: u32,
        report: &mut VerificationReport,
    ) {
        let mut replay: Option<App> = None;
        let mut compare_other = true;
        let end = options.rollback_at.saturating_add(options.rollback_ticks);
        // 在同一逻辑步并排推进恢复世界和原世界，无需保留整段命令历史。
        for tick in 0..=run_ticks {
            if tick > 0 {
                let expected = match step(self.live.world_mut(), tick) {
                    Ok(output) => output,
                    Err(reason) => {
                        report.deterministic = false;
                        report.rollback_equivalent = false;
                        report.errors.push(VerificationError {
                            code: "verify.rule_fault".into(),
                            message: format!("第 {tick} 步规则探针失败：{reason}"),
                            tick: Some(tick),
                        });
                        return;
                    }
                };
                if compare_other && tick <= options.ticks {
                    if let Err(reason) = expected.compare(self.other.world_mut(), tick) {
                        report.deterministic = false;
                        report.first_divergence_tick = Some(
                            report
                                .first_divergence_tick
                                .map_or(tick, |old| old.min(tick)),
                        );
                        report.errors.push(VerificationError {
                            code: "verify.nondeterministic".into(),
                            message: format!("第 {tick} 步规则双跑分叉：{reason}"),
                            tick: Some(tick),
                        });
                        compare_other = false;
                    }
                }
                if let Some(app) = &mut replay {
                    if let Err(reason) = expected.compare(app.world_mut(), tick) {
                        report.rollback_equivalent = false;
                        report.errors.push(VerificationError {
                            code: "verify.rollback_mismatch".into(),
                            message: format!("第 {tick} 步规则回滚分叉：{reason}"),
                            tick: Some(tick),
                        });
                        replay = None;
                    }
                }
            }
            if tick == options.rollback_at {
                match replay_from(self.live.world_mut()) {
                    Ok(app) => replay = Some(app),
                    Err(reason) => {
                        report.rollback_equivalent = false;
                        report.errors.push(VerificationError {
                            code: "verify.rollback_unavailable".into(),
                            message: format!("第 {tick} 步规则检查点恢复失败：{reason}"),
                            tick: Some(tick),
                        });
                    }
                }
            }
            if tick == end {
                replay = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::source::{with_options, Options};

    #[test]
    fn replay_preserves_mid_interval_and_death_outputs_by_stable_id() {
        let resolved = with_options(
            &[],
            Options {
                survival: Some(true),
                interval_ticks: Some(3),
                damage_amount: Some(2),
            },
        )
        .unwrap();
        let mut live = seeded(PreparedRules::new(resolved.program, true)).unwrap();
        let first = step(live.world_mut(), 1).unwrap();
        assert_eq!(first.requests, [1]);
        assert_eq!(first.deaths, [1]);
        assert!(first.damage.is_empty());
        step(live.world_mut(), 2).unwrap();
        let mut replay = replay_from(live.world_mut()).unwrap();
        for tick in 3..=8 {
            let actual = step(replay.world_mut(), tick).unwrap();
            assert_eq!(actual, step(live.world_mut(), tick).unwrap());
            if tick == 4 {
                assert_eq!(actual.damage, [(2, 2), (3, 2)]);
                assert_eq!(actual.requests, [2]);
                assert_eq!(actual.deaths, [2]);
            }
        }
    }

    #[test]
    fn command_difference_is_visible_even_when_state_matches() {
        let rules = PreparedRules::builtin(true).unwrap();
        let mut a = seeded(rules.clone()).unwrap();
        let mut b = seeded(rules).unwrap();
        let world = b.world_mut();
        let entity = world
            .query::<(Entity, &StableEntityId)>()
            .iter(world)
            .find_map(|(e, id)| (id.0 == 3).then_some(e))
            .unwrap();
        world.write_message(DamageEvent { entity, amount: 0 });
        let left = step(a.world_mut(), 1).unwrap();
        assert!(left.compare(world, 1).unwrap_err().contains("伤害"));
        assert_eq!(left.checksum, rules_checksum_v1(world));
    }
}
