//! 独立模拟检查点。宿主负责保存地形、其他组件与完整游戏定义。
use super::*;
use crate::rules::{
    identity::{definition_identity, DefinitionIdentity, IDENTITY_SECTION_ID},
    RuleStateV1, SimulationRole,
};
use game_engine::save::{FrozenSection, FrozenWorld, MAX_SECTION_PAYLOAD_LEN};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    survival: bool,
    tick: u64,
    step: std::time::Duration,
    next_id: Option<u64>,
    rules: [u8; 32],
}

#[derive(Serialize, Deserialize)]
struct Subject(
    StableEntityId,
    Option<ExactHealth>,
    Option<Hunger>,
    Option<Participant>,
);

fn section(name: &str, payload: Vec<u8>) -> Result<FrozenSection, String> {
    if payload.len() > MAX_SECTION_PAYLOAD_LEN as usize {
        return Err(format!("{name} exceeds section limit"));
    }
    Ok(FrozenSection {
        id: name.into(),
        schema: 1,
        payload,
    })
}

fn section_by_id<'a>(data: &'a FrozenWorld, id: &str) -> Result<&'a FrozenSection, String> {
    data.sections
        .iter()
        .find(|section| section.id == id)
        .ok_or_else(|| format!("missing {id}"))
}

fn read_config(data: &FrozenWorld) -> Result<Config, String> {
    let has_identity = data
        .sections
        .iter()
        .any(|section| section.id == IDENTITY_SECTION_ID);
    let has_diagnostics = data
        .sections
        .iter()
        .any(|section| section.id == crate::rules::frozen::DIAGNOSTICS_SECTION_ID);
    let mut names = vec!["core:actors", "core:config", "core:deaths"];
    if has_diagnostics {
        names.push(crate::rules::frozen::DIAGNOSTICS_SECTION_ID);
    }
    if has_identity {
        names.push(IDENTITY_SECTION_ID);
    }
    names.extend([
        "core:program",
        "core:rules",
        "core:schedule",
        "core:subjects",
    ]);
    if data.definition_version != 1
        || data.sections.len() != names.len()
        || data.sections.iter().zip(names).any(|(section, name)| {
            section.id.as_str() != name
                || section.schema != 1
                || section.payload.len() > MAX_SECTION_PAYLOAD_LEN as usize
        })
    {
        return Err("unsupported simulation sections".into());
    }
    let config: Config = serde_json::from_slice(&section_by_id(data, "core:config")?.payload)
        .map_err(|e| e.to_string())?;
    if config.step.is_zero() || config.next_id == Some(0) {
        return Err("invalid simulation configuration".into());
    }
    if has_identity {
        let section = section_by_id(data, IDENTITY_SECTION_ID)?;
        DefinitionIdentity::decode(&section.payload)?;
    }
    if has_diagnostics {
        let section = section_by_id(data, crate::rules::frozen::DIAGNOSTICS_SECTION_ID)?;
        crate::rules::frozen::validate_diagnostics_section(&section.payload)?;
    }
    Ok(config)
}

fn fixed_step(world: &World) -> Result<std::time::Duration, String> {
    world
        .get_resource::<Time<Fixed>>()
        .map(Time::timestep)
        .ok_or_else(|| "missing Fixed time".into())
}

fn identity(world: &World, rules: [u8; 32]) -> Result<[u8; 32], String> {
    let mut hash = blake3::Hasher::new();
    hash.update(b"core.simulation.v1");
    hash.update(&rules);
    hash.update(&fixed_step(world)?.as_nanos().to_le_bytes());
    if let Some(game) = world.get_resource::<crate::app::GameDefinition>() {
        hash.update(&game.fingerprint());
    }
    Ok(*hash.finalize().as_bytes())
}

/// 内存恢复与磁盘恢复共用的完整模拟身份：规则定义、固定步长和宿主定义指纹。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SimulationIdentity {
    pub(super) definition: [u8; 32],
    pub(super) identity: [u8; 32],
    pub(super) step: std::time::Duration,
}

impl SimulationIdentity {
    pub(super) fn capture(world: &World) -> Result<Self, String> {
        let definition = definition(world)?;
        Ok(Self {
            definition,
            identity: identity(world, definition)?,
            step: fixed_step(world)?,
        })
    }

    pub(super) fn validate(&self, world: &World) -> Result<(), String> {
        let definition = definition(world)?;
        if definition != self.definition
            || identity(world, definition)? != self.identity
            || fixed_step(world)? != self.step
        {
            return Err("simulation definition mismatch".into());
        }
        Ok(())
    }
}

impl RuleCheckpoint {
    /// 打包固定步边界的模拟状态，供 v3 容器编码。复制端、只读端和故障世界拒绝采集。
    pub fn freeze(world: &mut World) -> Result<FrozenWorld, String> {
        if world.contains_resource::<crate::input::ReadOnlySession>()
            || matches!(
                world.get_resource::<SimulationRole>(),
                Some(SimulationRole::ClientReplica | SimulationRole::ReadOnly)
            )
        {
            return Err("only authoritative worlds can save rules".into());
        }
        let saved = Self::capture(world)?;
        if saved.deaths.tick() != saved.tick.0 {
            return Err("inconsistent death tick".into());
        }
        let rules = world.resource::<PreparedRules>();
        let [program, schedule] = rules.frozen_sections();
        let diagnostics = rules.frozen_diagnostics_section()?;
        let step = saved.simulation.step;
        let definition_fingerprint = saved.simulation.identity;
        let core_modules = world
            .get_resource::<crate::app::GameDefinition>()
            .map(crate::app::GameDefinition::modules)
            .unwrap_or(&[]);
        let modules = definition_identity(Some(rules), core_modules, Some(step))?;
        let identity_section = section(IDENTITY_SECTION_ID, modules.encode()?)?;
        let config = Config {
            survival: rules.survival,
            step,
            tick: saved.tick.0,
            next_id: saved.next_id,
            rules: saved.simulation.definition,
        };
        // Actor 的相对次序决定跨角色发布顺序，建壳时要保留；其他主体按稳定 ID 写出。
        let actors: BTreeSet<_> = world
            .query_filtered::<&StableEntityId, With<game_engine::actor::ActorInstance>>()
            .iter(world)
            .map(|id| id.0)
            .collect();
        let mut subjects: Vec<_> = saved
            .shells
            .into_iter()
            .map(|s| Subject(s.id, s.health, s.hunger, s.participant))
            .collect();
        subjects.sort_by_key(|Subject(id, ..)| (!actors.contains(&id.0)).then_some(id.0));
        let sections = vec![
            section("core:actors", saved.actors.encode_v1()?)?,
            section(
                "core:config",
                serde_json::to_vec(&config).map_err(|e| e.to_string())?,
            )?,
            section("core:deaths", saved.deaths.encode()?)?,
            diagnostics,
            identity_section,
            program,
            section("core:rules", RuleStateV1::capture(world)?.encode()?)?,
            schedule,
            section(
                "core:subjects",
                serde_json::to_vec(&subjects).map_err(|e| e.to_string())?,
            )?,
        ];
        Ok(FrozenWorld {
            definition_version: 1,
            definition_fingerprint,
            sections,
        })
    }

    /// 在插件安装之前读取冻结程序和图，调用者须使用返回的固定步长。
    pub fn prepare_frozen(
        data: &FrozenWorld,
    ) -> Result<(PreparedRules, std::time::Duration), String> {
        let config = read_config(data)?;
        let rules = PreparedRules::from_sections(&data.sections, config.survival, config.rules)?;
        Ok((rules, config.step))
    }

    /// 只读查看用的冻结配置摘要；不安装任何规则运行时。
    pub(crate) fn frozen_summary(data: &FrozenWorld) -> Result<SavedRuleConfig, String> {
        let config = read_config(data)?;
        let modules = if data
            .sections
            .iter()
            .any(|section| section.id == IDENTITY_SECTION_ID)
        {
            let section = section_by_id(data, IDENTITY_SECTION_ID)?;
            Some(DefinitionIdentity::decode(&section.payload)?)
        } else {
            None
        };
        Ok(SavedRuleConfig {
            identity: data.definition_fingerprint,
            rules: config.rules,
            step: config.step,
            survival: config.survival,
            modules,
        })
    }

    /// 解码保存的规则程序供只读字段差异使用；不重新规划，不修改世界。
    pub(crate) fn saved_program(data: &FrozenWorld) -> Result<crate::rules::Program, String> {
        read_config(data)?;
        let section = section_by_id(data, "core:program")?;
        crate::rules::Program::from_canonical_bytes(&section.payload)
            .map_err(|error| error.to_string())
    }

    /// 按 `core.simulation.v1` 计算当前世界的模拟定义身份（缺时钟时为 None）。
    pub(crate) fn current_identity(world: &World, rules: &PreparedRules) -> Option<[u8; 32]> {
        identity(world, rules.fingerprint()).ok()
    }

    /// 只读预检全部必需段、动态状态、Actor/死亡引用和计时；不碰目标世界。
    pub(crate) fn preflight_read_only(
        data: &FrozenWorld,
        expected_tick: u64,
        expected_next_id: u64,
    ) -> Result<PreparedRuleReadOnly, String> {
        let config = read_config(data)?;
        let (saved_rules, _) = Self::prepare_frozen(data)?;
        if config.tick != expected_tick {
            return Err("checkpoint tick differs from world.meta".into());
        }
        if config.next_id.is_some_and(|next| next != expected_next_id) {
            return Err("checkpoint next id differs from world.meta".into());
        }
        let subjects: Vec<Subject> =
            serde_json::from_slice(&section_by_id(data, "core:subjects")?.payload)
                .map_err(|e| e.to_string())?;
        let mut ids = BTreeSet::new();
        let mut subject_map = BTreeMap::new();
        let mut shells = Vec::new();
        for Subject(id, health, hunger, participant) in subjects {
            if id.0 == 0
                || id.0 >= expected_next_id
                || config.next_id.is_some_and(|next| id.0 >= next)
                || !ids.insert(id.0)
                || health.is_some_and(|h| h.max <= 0 || h.current > h.max)
            {
                return Err(format!("invalid subject {}", id.0));
            }
            if let Some(participant) = &participant {
                participant.validate()?;
            }
            subject_map.insert(id.0, (health.is_some(), hunger.is_some()));
            shells.push(Shell {
                id,
                health,
                hunger,
                participant,
                entries: BTreeMap::new(),
            });
        }
        let dynamic = RuleStateV1::decode(&section_by_id(data, "core:rules")?.payload)?;
        dynamic.validate_readonly(&saved_rules, RuleTick(config.tick), &subject_map)?;
        let actors = ActorCheckpoint::decode_v1(&section_by_id(data, "core:actors")?.payload)?;
        actors.validate_subjects(&ids)?;
        let deaths = DeathCheckpoint::decode(&section_by_id(data, "core:deaths")?.payload)?;
        if deaths.tick() != config.tick {
            return Err("inconsistent death tick".into());
        }
        deaths.validate_subjects(&ids)?;
        Ok(PreparedRuleReadOnly {
            clock: RuleClock {
                tick: config.tick,
                next_id: config.next_id,
            },
            shells,
            actors,
            deaths,
        })
    }

    /// 恢复到尚未发布的空候选世界；错误时须丢弃整个候选世界。
    pub fn restore_frozen(data: &FrozenWorld, world: &mut World) -> Result<(), String> {
        let config = read_config(data)?;
        let (saved_rules, _) = Self::prepare_frozen(data)?;
        if saved_rules.fingerprint() != definition(world)? {
            return Err("simulation definition mismatch".into());
        }
        let simulation = SimulationIdentity {
            definition: config.rules,
            identity: data.definition_fingerprint,
            step: config.step,
        };
        simulation.validate(world)?;
        let subjects: Vec<Subject> =
            serde_json::from_slice(&section_by_id(data, "core:subjects")?.payload)
                .map_err(|e| e.to_string())?;
        let mut ids = BTreeSet::new();
        let mut shells = Vec::new();
        for Subject(id, health, hunger, participant) in subjects {
            if id.0 == 0
                || !ids.insert(id.0)
                || config.next_id.is_some_and(|next| id.0 >= next)
                || health.is_some_and(|h| h.max <= 0 || h.current > h.max)
            {
                return Err(format!("invalid subject {}", id.0));
            }
            shells.push(Shell {
                id,
                health,
                hunger,
                participant,
                entries: BTreeMap::new(),
            });
        }
        let dynamic = RuleStateV1::decode(&section_by_id(data, "core:rules")?.payload)?;
        let snapshot = Self {
            simulation,
            tick: RuleTick(0),
            shells,
            next_id: config.next_id,
            actors: ActorCheckpoint::decode_v1(&section_by_id(data, "core:actors")?.payload)?,
            deaths: DeathCheckpoint::decode(&section_by_id(data, "core:deaths")?.payload)?,
        };
        if snapshot.deaths.tick() != config.tick {
            return Err("inconsistent death tick".into());
        }
        snapshot.install(world, true)?;
        dynamic.restore(world)?;
        if world.resource::<RuleTick>().0 != config.tick {
            return Err("inconsistent checkpoint tick".into());
        }
        Ok(())
    }
}
