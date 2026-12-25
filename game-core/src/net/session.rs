//! Session configuration is selected before Replicon finalizes its protocol.
use super::*;
use crate::{
    input::ReadOnlySession,
    rules::{PreparedRules, RuleTick, SurvivalDefaults},
};

const RULE_PROTOCOL_VERSION: u32 = 1;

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
    assert!(
        !app.world().contains_resource::<SurvivalDefaults>(),
        "network survival requires save support"
    );
    let fingerprint = app
        .world()
        .get_resource::<PreparedRules>()
        .map(PreparedRules::fingerprint);
    assert!(
        fingerprint.is_some() || !app.world().contains_resource::<RuleTick>(),
        "running network rules require a definition fingerprint"
    );
    // Keep the original motion-only protocol for sessions without a rule runtime.
    if let Some(bytes) = fingerprint {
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
        app.add_observer(move |_: On<ProtocolMismatch>, protocol: Res<ProtocolHash>| {
            error!("Protocol mismatch: local {protocol:?}, rule version {RULE_PROTOCOL_VERSION}, definition {bytes:02x?}");
        });
    }
    app.add_systems(
        First,
        move |rules: Option<Res<PreparedRules>>, survival: Option<Res<SurvivalDefaults>>| {
            assert!(survival.is_none(), "network survival requires save support");
            if rules.as_ref().is_none_or(|r| r.is_changed()) {
                assert_eq!(
                    rules.as_deref().map(PreparedRules::fingerprint),
                    fingerprint,
                    "network definition changed; rebuild the app"
                );
            }
        },
    );
}
