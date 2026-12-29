//! Session configuration is selected before Replicon finalizes its protocol.
use super::*;
use crate::{
    app::GameDefinition,
    input::ReadOnlySession,
    rules::{
        BuiltinDeathRules, Hunger, PreparedRules, RuleCheckpoint, RuleFault, RuleSaveSession,
        RuleTick, SurvivalDefaults,
    },
    world::ModuleRole,
};
use std::time::Duration;

const RULE_PROTOCOL_VERSION: u32 = 2;

/// Public compatibility data only. Transport this through the room directory;
/// never send the server's checkpoint or its private entity state to a replica.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleRoom {
    version: u32,
    game: [u8; 32],
    rules: [u8; 32],
    step: Duration,
    survival: bool,
}

// A deserialized descriptor alone cannot authorize an authoritative world.
#[derive(Resource)]
struct VerifiedRoom(RuleRoom);

fn healthy_rule_runtime(world: &World) -> bool {
    world
        .get_resource::<RuleFault>()
        .is_some_and(|fault| fault.0.is_none())
}

impl RuleRoom {
    /// Send only the canonical program and schedule alongside the room descriptor.
    /// No actor, input, timer or subject data crosses the room directory.
    pub fn public_plan(&self, server: &App) -> Result<[Vec<u8>; 2], String> {
        let world = server.world();
        let rules = world
            .get_resource::<PreparedRules>()
            .ok_or("missing room rules")?;
        if world.get_resource::<SimulationRole>() != Some(&SimulationRole::ServerAuthority)
            || !healthy_rule_runtime(world)
            || world
                .get_resource::<GameDefinition>()
                .map(GameDefinition::fingerprint)
                != Some(self.game)
            || rules.fingerprint() != self.rules
            || world.resource::<Time<Fixed>>().timestep() != self.step
        {
            return Err("server no longer matches room descriptor".into());
        }
        Ok(rules.frozen_sections().map(|section| section.payload))
    }

    /// Preflight the host's public plan before installing anything on a fresh replica.
    /// Use the same profile, modules and world parameters as the authority.
    pub fn prepare_replica(
        &self,
        builder: crate::app::CoreGameBuilder,
        plan: [Vec<u8>; 2],
    ) -> Result<crate::app::PreparedGame, String> {
        use game_engine::save::{FrozenSection, MAX_SECTION_PAYLOAD_LEN};
        if self.version != RULE_PROTOCOL_VERSION
            || self.step.is_zero()
            || plan
                .iter()
                .any(|p| p.len() > MAX_SECTION_PAYLOAD_LEN as usize)
        {
            return Err("unsupported room version, timestep or plan length".into());
        }
        let [program, schedule] = plan;
        let sections = [
            FrozenSection {
                id: "core:program".into(),
                schema: 1,
                payload: program,
            },
            FrozenSection {
                id: "core:schedule".into(),
                schema: 1,
                payload: schedule,
            },
        ];
        let rules = PreparedRules::from_sections(&sections, self.survival, self.rules)?;
        // 副本候选在插件安装前必须持有显式 Replica 角色；builder 的单向只读
        // 收紧仍优先，不能让此入口把只读世界放宽成可写副本。
        let prepared = builder
            .role(ModuleRole::Replica)
            .prepare_with_rules(Some(rules))
            .map_err(|e| e.to_string())?;
        if prepared.definition().fingerprint() != self.game {
            return Err("game definition does not match the advertised room".into());
        }
        Ok(prepared)
    }

    /// Call after installing the prepared game (and restoring any save), before
    /// finishing Replicon or running the first frame. Installs the server role.
    pub fn host(app: &mut App) -> Result<Self, String> {
        let room = Self::inspect(app, SimulationRole::ServerAuthority)?;
        let checkpoint = RuleCheckpoint::freeze(app.world_mut())?;
        let (frozen, step) = RuleCheckpoint::prepare_frozen(&checkpoint)?;
        if frozen.fingerprint() != room.rules || step != room.step {
            return Err("checkpoint does not match the room definition".into());
        }
        if let Some(RuleSaveSession(Some(saved))) = app.world().get_resource::<RuleSaveSession>() {
            let (saved_rules, saved_step) = RuleCheckpoint::prepare_frozen(saved)?;
            if saved.definition_fingerprint != checkpoint.definition_fingerprint
                || saved_rules.fingerprint() != room.rules
                || saved_step != room.step
            {
                return Err("opened save does not match the room definition or timestep".into());
            }
        }
        app.insert_resource(VerifiedRoom(room))
            .add_plugins(CoreNetServerPlugin);
        Ok(room)
    }

    /// Check the candidate game before installing the replica role. Replicon
    /// independently verifies the same values against the actual server.
    pub fn join(&self, app: &mut App) -> Result<(), String> {
        let local = Self::inspect(app, SimulationRole::ClientReplica)?;
        if local != *self {
            return Err(format!(
                "rule room mismatch: advertised {self:?}, local {local:?}"
            ));
        }
        app.insert_resource(VerifiedRoom(local))
            .add_plugins(CoreNetClientPlugin);
        Ok(())
    }

    pub fn timestep(&self) -> Duration {
        self.step
    }

    fn inspect(app: &App, role: SimulationRole) -> Result<Self, String> {
        let world = app.world();
        let current = world
            .get_resource::<SimulationRole>()
            .copied()
            .unwrap_or_default();
        if app.is_plugin_added::<CoreNetSharedPlugin>()
            || world.contains_resource::<ReadOnlySession>()
            || (current != SimulationRole::OfflineAuthority && current != role)
            || world.contains_resource::<VerifiedRoom>()
            || world.get_resource::<AuthMethod>() != Some(&AuthMethod::ProtocolCheck)
            || !world.contains_resource::<ProtocolHasher>()
        {
            return Err("rule room requires a fresh, writable ProtocolCheck candidate".into());
        }
        let game = world
            .get_resource::<GameDefinition>()
            .ok_or("missing game definition")?;
        let prepared = game.rules().ok_or("game definition has no frozen rules")?;
        let rules = prepared.fingerprint();
        if world
            .get_resource::<PreparedRules>()
            .map(PreparedRules::fingerprint)
            != Some(rules)
            || !world.contains_resource::<RuleTick>()
            || !healthy_rule_runtime(world)
        {
            return Err("missing, mismatched or faulted rule runtime".into());
        }
        // A newly created or restored authority can still be at tick zero.
        if role == SimulationRole::ClientReplica
            && (world.resource::<RuleTick>().0 != 0
                || world.contains_resource::<RuleSaveSession>()
                || world.iter_entities().any(|e| {
                    e.contains::<ActorInstance>()
                        || e.contains::<ExactHealth>()
                        || e.contains::<Hunger>()
                }))
        {
            return Err("replicas must start without authoritative simulation state".into());
        }
        PreparedRules::from_sections(
            &prepared.frozen_sections(),
            world.contains_resource::<SurvivalDefaults>(),
            rules,
        )?;
        let step = world
            .get_resource::<Time<Fixed>>()
            .ok_or("missing fixed clock")?
            .timestep();
        Ok(Self {
            version: RULE_PROTOCOL_VERSION,
            game: game.fingerprint(),
            rules,
            step,
            survival: world.contains_resource::<SurvivalDefaults>(),
        })
    }
}

pub(super) fn can_publish(
    role: Option<Res<SimulationRole>>,
    read_only: Option<Res<ReadOnlySession>>,
    rules: Option<Res<PreparedRules>>,
    fault: Option<Res<RuleFault>>,
) -> bool {
    role.as_deref() == Some(&SimulationRole::ServerAuthority)
        && read_only.is_none()
        && fault.as_ref().map_or(rules.is_none(), |f| f.0.is_none())
}

pub(super) fn lock_role(app: &mut App, expected: SimulationRole) {
    let current = app
        .world()
        .get_resource::<SimulationRole>()
        .copied()
        .unwrap_or_default();
    assert!(
        current == SimulationRole::OfflineAuthority || current == expected,
        "network role conflicts with the configured simulation role"
    );
    assert!(
        !app.world().contains_resource::<ReadOnlySession>(),
        "read-only sessions cannot join a network game"
    );
    let verify = move |role: Option<Res<SimulationRole>>,
                       read_only: Option<Res<ReadOnlySession>>| {
        assert!(
            role.as_deref() == Some(&expected) && read_only.is_none(),
            "network simulation role changed; rebuild the app"
        );
    };
    app.insert_resource(expected)
        .add_systems(First, verify)
        .add_systems(FixedPreUpdate, verify.before(InputSet::Availability));
}

fn hash_definition(hasher: &mut ProtocolHasher, version: u32, fingerprint: [u8; 32]) {
    hasher.add_custom(("core-definition-v1", version, fingerprint));
}

pub(super) fn bind_definition(app: &mut App) {
    let room = app
        .world_mut()
        .remove_resource::<VerifiedRoom>()
        .map(|r| r.0);
    let survival = app.world().contains_resource::<SurvivalDefaults>();
    assert!(
        !survival || room.is_some(),
        "network survival requires a verified RuleRoom"
    );
    let game = app
        .world()
        .get_resource::<GameDefinition>()
        .map(GameDefinition::fingerprint);
    let fingerprint = app
        .world()
        .get_resource::<PreparedRules>()
        .map(PreparedRules::fingerprint);
    let builtin = app.world().get_resource::<BuiltinDeathRules>().map(|r| r.0);
    assert!(
        fingerprint.or(builtin).is_some() || !app.world().contains_resource::<RuleTick>(),
        "running network rules require a definition fingerprint"
    );
    // Keep the original motion-only protocol for sessions without a rule runtime.
    if let Some(bytes) = fingerprint.or(builtin) {
        if room.is_none() && builtin.is_none() {
            // Removing SurvivalDefaults must not turn a survival program into
            // a legacy death-only session.
            let rules = app.world().resource::<PreparedRules>();
            PreparedRules::from_sections(&rules.frozen_sections(), false, bytes)
                .expect("network survival requires a verified RuleRoom");
        }
        assert_eq!(
            *app.world().resource::<AuthMethod>(),
            AuthMethod::ProtocolCheck,
            "rule sessions require Replicon protocol verification"
        );
        hash_definition(
            &mut app.world_mut().resource_mut::<ProtocolHasher>(),
            RULE_PROTOCOL_VERSION,
            bytes,
        );
        if builtin.is_some() {
            app.world_mut()
                .resource_mut::<ProtocolHasher>()
                .add_custom("core-builtin-death-v1");
        }
        if let Some(identity) = game {
            app.world_mut()
                .resource_mut::<ProtocolHasher>()
                .add_custom(("core-game-definition-v1", identity));
        }
        if let Some(room) = room {
            app.world_mut()
                .resource_mut::<ProtocolHasher>()
                .add_custom(("core-rule-room-v1", room.version));
        }
        app.add_observer(move |_: On<ProtocolMismatch>, protocol: Res<ProtocolHash>| {
            error!("Protocol mismatch: local {protocol:?}, rule version {RULE_PROTOCOL_VERSION}, definition {bytes:02x?}");
        });
        app.add_observer(move |remote: On<FromClient<ProtocolHash>>, local: Res<ProtocolHash>| {
            if **remote != *local {
                warn!("Protocol mismatch: client {:?}, server {:?}, rule version {RULE_PROTOCOL_VERSION}, definition {bytes:02x?}", **remote, *local);
            }
        });
    }
    let verify = move |rules: Option<Res<PreparedRules>>,
                       defaults: Option<Res<SurvivalDefaults>>,
                       definition: Option<Res<GameDefinition>>| {
        assert_eq!(
            defaults.is_some(),
            survival,
            "network survival configuration changed"
        );
        if fingerprint.or(builtin).is_some() {
            assert_eq!(
                definition.as_deref().map(GameDefinition::fingerprint),
                game,
                "network game definition changed; rebuild the app"
            );
        }
        if rules.as_ref().is_none_or(|r| r.is_changed()) {
            assert_eq!(
                rules.as_deref().map(PreparedRules::fingerprint),
                fingerprint,
                "network definition changed; rebuild the app"
            );
        }
    };
    app.add_systems(First, verify)
        .add_systems(FixedPreUpdate, verify.before(InputSet::Availability))
        .add_systems(PostUpdate, verify.before(ServerSystems::Send));
}

#[test]
fn protocol_includes_version_and_last_fingerprint_byte() {
    let protocol = |version, last| {
        let mut app = App::new();
        app.add_plugins((
            MinimalPlugins,
            bevy::state::app::StatesPlugin,
            RepliconPlugins,
        ));
        let mut bytes = [0; 32];
        bytes[31] = last;
        hash_definition(
            &mut app.world_mut().resource_mut::<ProtocolHasher>(),
            version,
            bytes,
        );
        app.finish();
        *app.world().resource::<ProtocolHash>()
    };
    let base = protocol(1, 0);
    assert_ne!(base, protocol(2, 0));
    assert_ne!(base, protocol(1, 1));
}
