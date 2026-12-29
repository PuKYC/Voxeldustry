//! §13.3 / §14.3：快照首处分歧诊断与多维度兼容性结论集成测试。
//!
//! 全部使用真实夹具编译出的 `CompiledSimulation` 身份、规则、wire 协议版本和
//! 表现字段目录；不创建 World、不执行规则、不写入槽位，也不断言物理布局。

use std::time::Duration;

use game_engine::definition::{
    CompiledSimulation, DeclarationFile, FieldId, HostAuthorization, RuleCapabilities,
};
use game_engine::identity::StableEntityId;
use game_engine::ids::StableTypeId;
use game_engine::modding::{preflight_api4, ManifestInput};
use game_engine::presentation::FieldCatalog;
use game_engine::projection::WIRE_PROTOCOL_VERSION;
use game_engine::sim::DEFAULT_FIXED_HZ;
use game_engine::snapshot::{
    assess_compatibility, compare_presentation_catalogs, compare_snapshots, CompatibilityBlocker,
    CompatibilityContext, CompatibilityStatus, ComponentSnapshot, EntitySnapshot, FieldSnapshot,
    FieldValue, GlobalSnapshot, InspectionExpectations, ModuleExpectation, ModuleSnapshot,
    PresentationCatalogDifference, RuleEntered, RuleTimer, SafeInspectionIssue,
    SnapshotDivergenceKind, MAX_RECORDED_DIVERGENCES,
};

const ENGINE_MANIFEST: &str = include_str!("fixtures/incubator/engine/mod.json");
const ENGINE_IDENTITY: &str = include_str!("fixtures/incubator/engine/data/identity.jsonc");
const LAB_MANIFEST: &str = include_str!("fixtures/incubator/lab/mod.json");
const LAB_COMPONENTS: &str = include_str!("fixtures/incubator/lab/data/components.jsonc");
const LAB_PROTOTYPES: &str = include_str!("fixtures/incubator/lab/data/prototypes.jsonc");
const LAB_RULES: &str = include_str!("fixtures/incubator/lab/rules/heat.jsonc");
const LAB_VIEWS: &str = include_str!("fixtures/incubator/lab/views/thermal.jsonc");

fn compile_with_rules_and_views(rules: &str, views: &str) -> CompiledSimulation {
    let preflight = preflight_api4(&[
        ManifestInput::trusted_engine("engine/mod.json", ENGINE_MANIFEST),
        ManifestInput::new("lab/mod.json", LAB_MANIFEST),
    ])
    .expect("清单预检成功");
    preflight
        .compile_simulation(
            &[
                DeclarationFile::new("engine", "data/identity.jsonc", ENGINE_IDENTITY),
                DeclarationFile::new("lab", "data/components.jsonc", LAB_COMPONENTS),
                DeclarationFile::new("lab", "data/prototypes.jsonc", LAB_PROTOTYPES),
            ],
            &[DeclarationFile::new("lab", "rules/heat.jsonc", rules)],
            &[DeclarationFile::new("lab", "views/thermal.jsonc", views)],
            &HostAuthorization::with_stable_entity_id(),
            &RuleCapabilities::with_core_ops(),
        )
        .expect("温控夹具编译成功")
}

fn compile_with_views(views: &str) -> CompiledSimulation {
    compile_with_rules_and_views(LAB_RULES, views)
}

fn compiled() -> CompiledSimulation {
    compile_with_views(LAB_VIEWS)
}

fn expected_network_timestep() -> Duration {
    Duration::from_secs_f64(1.0 / f64::from(DEFAULT_FIXED_HZ))
}

fn entity(id: u64, current: i32, target: i32) -> EntitySnapshot {
    EntitySnapshot {
        id: StableEntityId(id),
        components: vec![
            ComponentSnapshot {
                type_id: StableTypeId::new(7001),
                version: 1,
                fields: vec![
                    FieldSnapshot {
                        field_id: FieldId::new(1),
                        value: FieldValue::I32(current),
                    },
                    FieldSnapshot {
                        field_id: FieldId::new(2),
                        value: FieldValue::I32(target),
                    },
                ],
            },
            ComponentSnapshot {
                type_id: StableTypeId::new(7002),
                version: 1,
                fields: vec![
                    FieldSnapshot {
                        field_id: FieldId::new(1),
                        value: FieldValue::Bool(true),
                    },
                    FieldSnapshot {
                        field_id: FieldId::new(2),
                        value: FieldValue::I32(250),
                    },
                ],
            },
        ],
    }
}

fn base_snapshot(compiled: &CompiledSimulation) -> GlobalSnapshot {
    GlobalSnapshot {
        tick: 12,
        fixed_hz: 60,
        next_entity_id: 10,
        definition: compiled.simulation_identity_bytes(),
        modules: Vec::new(),
        entities: vec![entity(1, 20_000, 20_500), entity(2, 21_000, 21_500)],
        rule_timers: vec![RuleTimer {
            entity: StableEntityId(1),
            rule: "lab:heat".to_string(),
            remaining_ticks: 3,
        }],
        entered: Vec::new(),
    }
}

#[test]
fn comparison_is_order_independent_and_reports_ordered_first_divergences() {
    let compiled = compiled();
    let expected = base_snapshot(&compiled);
    let mut shuffled = expected.clone();
    shuffled.entities.reverse();
    for entity in &mut shuffled.entities {
        entity.components.reverse();
        for component in &mut entity.components {
            component.fields.reverse();
        }
    }
    let identical = compare_snapshots(&expected, &shuffled).unwrap();
    assert!(identical.identical());
    assert!(identical.first_divergence().is_none());

    let mut tick = expected.clone();
    tick.tick = 13;
    let report = compare_snapshots(&expected, &tick).unwrap();
    assert_eq!(
        report.first_divergence().unwrap().kind,
        SnapshotDivergenceKind::Tick {
            expected: 12,
            actual: 13
        }
    );

    let mut fixed_hz = expected.clone();
    fixed_hz.fixed_hz = 30;
    let report = compare_snapshots(&expected, &fixed_hz).unwrap();
    assert!(matches!(
        report.first_divergence().unwrap().kind,
        SnapshotDivergenceKind::FixedHz {
            expected: 60,
            actual: 30
        }
    ));

    let mut next_id = expected.clone();
    next_id.next_entity_id = 11;
    let report = compare_snapshots(&expected, &next_id).unwrap();
    assert!(matches!(
        report.first_divergence().unwrap().kind,
        SnapshotDivergenceKind::NextEntityId {
            expected: 10,
            actual: 11
        }
    ));

    let mut definition = expected.clone();
    definition.definition = b"different-definition".to_vec();
    let report = compare_snapshots(&expected, &definition).unwrap();
    let first = report.first_divergence().unwrap();
    assert!(matches!(
        first.kind,
        SnapshotDivergenceKind::Definition { .. }
    ));
    assert_ne!(first.expected_fingerprint, first.actual_fingerprint);

    let mut changed_field = expected.clone();
    changed_field.entities[0].components[0].fields[0].value = FieldValue::I32(19_999);
    let report = compare_snapshots(&expected, &changed_field).unwrap();
    let first = report.first_divergence().unwrap();
    assert_eq!(first.subject, Some(StableEntityId(1)));
    assert_eq!(first.component, Some(StableTypeId::new(7001)));
    assert_eq!(first.field, Some(FieldId::new(1)));
    assert!(matches!(
        first.kind,
        SnapshotDivergenceKind::FieldChanged { .. }
    ));
    assert_ne!(first.expected_fingerprint, first.actual_fingerprint);

    let mut component_version = expected.clone();
    component_version.entities[1].components[0].version = 2;
    let report = compare_snapshots(&expected, &component_version).unwrap();
    let first = report.first_divergence().unwrap();
    assert_eq!(first.subject, Some(StableEntityId(2)));
    assert_eq!(first.component, Some(StableTypeId::new(7001)));
    assert_eq!(
        first.kind,
        SnapshotDivergenceKind::ComponentVersion {
            expected: 1,
            actual: 2
        }
    );

    let mut removed_entity = expected.clone();
    removed_entity.entities.pop();
    let report = compare_snapshots(&expected, &removed_entity).unwrap();
    let first = report.first_divergence().unwrap();
    assert_eq!(first.subject, Some(StableEntityId(2)));
    assert_eq!(first.kind, SnapshotDivergenceKind::EntityRemoved);

    let mut timer = expected.clone();
    timer.rule_timers[0].remaining_ticks = 4;
    let report = compare_snapshots(&expected, &timer).unwrap();
    let first = report.first_divergence().unwrap();
    assert_eq!(first.subject, Some(StableEntityId(1)));
    assert_eq!(first.rule.as_deref(), Some("lab:heat"));
    assert_eq!(
        first.kind,
        SnapshotDivergenceKind::RuleTimerChanged {
            expected_remaining: 3,
            actual_remaining: 4
        }
    );

    let mut entered = expected.clone();
    entered.entered.push(RuleEntered {
        entity: StableEntityId(1),
        rule: "lab:other".to_string(),
    });
    let report = compare_snapshots(&expected, &entered).unwrap();
    let first = report.first_divergence().unwrap();
    assert_eq!(first.subject, Some(StableEntityId(1)));
    assert_eq!(first.rule.as_deref(), Some("lab:other"));
    assert_eq!(first.kind, SnapshotDivergenceKind::RuleEnteredAdded);
}

#[test]
fn comparison_reports_module_identity_and_content_without_raw_payloads() {
    let compiled = compiled();
    let mut expected = base_snapshot(&compiled);
    expected.modules.push(ModuleSnapshot {
        id: "lab:secret".to_string(),
        version: 1,
        payload: b"PRIVATE-MODULE-PAYLOAD-ONE".to_vec(),
    });
    let mut actual = expected.clone();
    actual.modules[0].version = 2;
    let report = compare_snapshots(&expected, &actual).unwrap();
    let first = report.first_divergence().unwrap();
    assert_eq!(first.module.as_deref(), Some("lab:secret"));
    assert_eq!(
        first.kind,
        SnapshotDivergenceKind::ModuleVersion {
            expected: 1,
            actual: 2
        }
    );

    actual.modules[0].version = 1;
    actual.modules[0].payload = b"PRIVATE-MODULE-PAYLOAD-TWO".to_vec();
    let report = compare_snapshots(&expected, &actual).unwrap();
    let first = report.first_divergence().unwrap();
    assert_eq!(first.module.as_deref(), Some("lab:secret"));
    assert!(matches!(
        first.kind,
        SnapshotDivergenceKind::ModuleContent { .. }
    ));
    assert_ne!(first.expected_fingerprint, first.actual_fingerprint);
    let text = format!("{report}");
    assert!(!text.contains("PRIVATE-MODULE-PAYLOAD"));

    actual.modules.clear();
    let report = compare_snapshots(&expected, &actual).unwrap();
    assert!(matches!(
        report.first_divergence().unwrap().kind,
        SnapshotDivergenceKind::ModuleRemoved { .. }
    ));
    let report = compare_snapshots(&actual, &expected).unwrap();
    assert!(matches!(
        report.first_divergence().unwrap().kind,
        SnapshotDivergenceKind::ModuleAdded { .. }
    ));
}

#[test]
fn comparison_is_bounded_and_deterministic() {
    fn snapshot(value: i32) -> GlobalSnapshot {
        GlobalSnapshot {
            tick: 7,
            fixed_hz: 60,
            next_entity_id: 200,
            definition: b"bounded-definition".to_vec(),
            modules: Vec::new(),
            entities: (1..=150u64)
                .map(|id| EntitySnapshot {
                    id: StableEntityId(id),
                    components: vec![ComponentSnapshot {
                        type_id: StableTypeId::new(7001),
                        version: 1,
                        fields: vec![FieldSnapshot {
                            field_id: FieldId::new(1),
                            value: FieldValue::I32(value),
                        }],
                    }],
                })
                .collect(),
            rule_timers: Vec::new(),
            entered: Vec::new(),
        }
    }
    let expected = snapshot(1);
    let mut actual = snapshot(2);
    actual.entities.reverse();
    let report = compare_snapshots(&expected, &actual).unwrap();
    assert_eq!(report.divergences.len(), MAX_RECORDED_DIVERGENCES);
    assert!(report.truncated);
    let first = report.first_divergence().unwrap();
    assert_eq!(first.subject, Some(StableEntityId(1)));
    assert_eq!(first.tick, 7);

    actual.entities.reverse();
    let reversed_report = compare_snapshots(&expected, &actual).unwrap();
    assert_eq!(report, reversed_report);
}

#[test]
fn compatibility_requires_explicit_peer_metadata_and_separates_verdicts() {
    let compiled = compiled();
    let snapshot = base_snapshot(&compiled);
    let expectations = InspectionExpectations::new();
    let local_catalog =
        FieldCatalog::from_views(compiled.definition(), compiled.views()).expect("本地目录");
    let context = CompatibilityContext::new(&compiled, &expectations)
        .with_peer_wire_protocol(WIRE_PROTOCOL_VERSION)
        .with_peer_compiled(&compiled)
        .with_peer_timestep(expected_network_timestep())
        .with_peer_presentation_catalog(&local_catalog);
    let report = assess_compatibility(&snapshot, &context).unwrap();
    assert_eq!(report.resume.status, CompatibilityStatus::Compatible);
    assert_eq!(report.read_only.status, CompatibilityStatus::Compatible);
    assert_eq!(report.migration.status, CompatibilityStatus::Compatible);
    assert_eq!(report.network.status, CompatibilityStatus::Compatible);
    assert_eq!(report.presentation.status, CompatibilityStatus::Compatible);
    assert!(report
        .presentation_catalog
        .as_ref()
        .is_some_and(|diff| diff.identical()));

    let missing_peer = assess_compatibility(
        &snapshot,
        &CompatibilityContext::new(&compiled, &expectations),
    )
    .unwrap();
    assert_eq!(missing_peer.resume.status, CompatibilityStatus::Compatible);
    assert_eq!(
        missing_peer.migration.status,
        CompatibilityStatus::Compatible
    );
    assert_eq!(missing_peer.network.status, CompatibilityStatus::Unknown);
    assert_eq!(
        missing_peer.presentation.status,
        CompatibilityStatus::Unknown
    );
    assert!(missing_peer
        .network
        .blockers
        .iter()
        .any(|blocker| matches!(blocker, CompatibilityBlocker::WireProtocolMissing)));
    assert!(missing_peer.network.blockers.iter().any(|blocker| matches!(
        blocker,
        CompatibilityBlocker::NetworkSimulationIdentityMissing
    )));
    assert!(missing_peer
        .network
        .blockers
        .iter()
        .any(|blocker| matches!(blocker, CompatibilityBlocker::NetworkViewsMissing)));
    assert!(missing_peer
        .network
        .blockers
        .iter()
        .any(|blocker| matches!(blocker, CompatibilityBlocker::NetworkTimestepMissing)));
    assert!(missing_peer
        .presentation
        .blockers
        .iter()
        .any(|blocker| matches!(
            blocker,
            CompatibilityBlocker::PresentationCatalogMissing { .. }
        )));

    let empty_catalog = FieldCatalog::empty();
    let mismatched = CompatibilityContext::new(&compiled, &expectations)
        .with_peer_wire_protocol(WIRE_PROTOCOL_VERSION.wrapping_add(1))
        .with_peer_compiled(&compiled)
        .with_peer_timestep(expected_network_timestep())
        .with_peer_presentation_catalog(&empty_catalog);
    let report = assess_compatibility(&snapshot, &mismatched).unwrap();
    assert_eq!(report.network.status, CompatibilityStatus::Incompatible);
    assert_eq!(
        report.presentation.status,
        CompatibilityStatus::Incompatible
    );
    assert!(report
        .presentation_catalog
        .as_ref()
        .is_some_and(|diff| !diff.identical()));
}

#[test]
fn network_compatibility_requires_identity_views_and_timestep_evidence() {
    let compiled = compiled();
    let snapshot = base_snapshot(&compiled);
    let expectations = InspectionExpectations::new();
    let network_base = CompatibilityContext::new(&compiled, &expectations)
        .with_peer_wire_protocol(WIRE_PROTOCOL_VERSION)
        .with_peer_timestep(expected_network_timestep());

    let same_peer =
        assess_compatibility(&snapshot, &network_base.with_peer_compiled(&compiled)).unwrap();
    assert_eq!(same_peer.network.status, CompatibilityStatus::Compatible);
    assert!(same_peer.network.blockers.is_empty());

    let altered_rules = LAB_RULES.replace("\"priority\": 0", "\"priority\": 1");
    let rules_peer = compile_with_rules_and_views(&altered_rules, LAB_VIEWS);
    assert_ne!(
        compiled.simulation_identity_bytes(),
        rules_peer.simulation_identity_bytes()
    );
    let report =
        assess_compatibility(&snapshot, &network_base.with_peer_compiled(&rules_peer)).unwrap();
    assert_eq!(report.network.status, CompatibilityStatus::Incompatible);
    assert!(report.network.blockers.iter().any(|blocker| matches!(
        blocker,
        CompatibilityBlocker::NetworkSimulationIdentityMismatch { .. }
    )));
    assert!(!report
        .network
        .blockers
        .iter()
        .any(|blocker| matches!(blocker, CompatibilityBlocker::NetworkViewsMismatch { .. })));
    let text = format!("{report}");
    assert!(!text.contains("\"priority\""));
    assert!(!text.contains("step_toward_i32"));

    let altered_views = LAB_VIEWS.replace("temperature_c", "temp_c");
    let views_peer = compile_with_views(&altered_views);
    assert_eq!(
        compiled.simulation_identity_bytes(),
        views_peer.simulation_identity_bytes()
    );
    assert_ne!(compiled.views(), views_peer.views());
    let report =
        assess_compatibility(&snapshot, &network_base.with_peer_compiled(&views_peer)).unwrap();
    assert_eq!(report.network.status, CompatibilityStatus::Incompatible);
    assert!(report
        .network
        .blockers
        .iter()
        .any(|blocker| matches!(blocker, CompatibilityBlocker::NetworkViewsMismatch { .. })));
    assert!(!report.network.blockers.iter().any(|blocker| matches!(
        blocker,
        CompatibilityBlocker::NetworkSimulationIdentityMismatch { .. }
    )));

    let timestep_peer = network_base
        .with_peer_compiled(&compiled)
        .with_peer_timestep(expected_network_timestep() + Duration::from_nanos(1));
    let report = assess_compatibility(&snapshot, &timestep_peer).unwrap();
    assert_eq!(report.network.status, CompatibilityStatus::Incompatible);
    assert!(report.network.blockers.iter().any(|blocker| matches!(
        blocker,
        CompatibilityBlocker::NetworkTimestepMismatch { .. }
    )));

    let missing_compiled = CompatibilityContext::new(&compiled, &expectations)
        .with_peer_wire_protocol(WIRE_PROTOCOL_VERSION)
        .with_peer_timestep(expected_network_timestep());
    let report = assess_compatibility(&snapshot, &missing_compiled).unwrap();
    assert_eq!(report.network.status, CompatibilityStatus::Unknown);
    assert!(report.network.blockers.iter().any(|blocker| matches!(
        blocker,
        CompatibilityBlocker::NetworkSimulationIdentityMissing
    )));
    assert!(report
        .network
        .blockers
        .iter()
        .any(|blocker| matches!(blocker, CompatibilityBlocker::NetworkViewsMissing)));
    assert!(!report
        .network
        .blockers
        .iter()
        .any(|blocker| matches!(blocker, CompatibilityBlocker::NetworkTimestepMissing)));

    let missing_timestep = CompatibilityContext::new(&compiled, &expectations)
        .with_peer_wire_protocol(WIRE_PROTOCOL_VERSION)
        .with_peer_compiled(&compiled);
    let report = assess_compatibility(&snapshot, &missing_timestep).unwrap();
    assert_eq!(report.network.status, CompatibilityStatus::Unknown);
    assert!(report
        .network
        .blockers
        .iter()
        .any(|blocker| matches!(blocker, CompatibilityBlocker::NetworkTimestepMissing)));
}

#[test]
fn incompatible_definitions_stay_readable_and_defer_migration() {
    let compiled = compiled();
    let expectations = InspectionExpectations::new();
    let local_catalog =
        FieldCatalog::from_views(compiled.definition(), compiled.views()).expect("本地目录");
    let context = CompatibilityContext::new(&compiled, &expectations)
        .with_peer_wire_protocol(WIRE_PROTOCOL_VERSION)
        .with_peer_presentation_catalog(&local_catalog);

    let mut wrong_definition = base_snapshot(&compiled);
    wrong_definition.definition = b"PRIVATE-OTHER-DEFINITION".to_vec();
    let report = assess_compatibility(&wrong_definition, &context).unwrap();
    assert_eq!(report.resume.status, CompatibilityStatus::Incompatible);
    assert_eq!(report.read_only.status, CompatibilityStatus::Compatible);
    assert_eq!(report.migration.status, CompatibilityStatus::Deferred);
    assert_eq!(report.network.status, CompatibilityStatus::Incompatible);
    assert_eq!(
        report.presentation.status,
        CompatibilityStatus::Incompatible
    );
    assert!(report.resume.blockers.iter().any(|blocker| matches!(
        blocker,
        CompatibilityBlocker::Inspection(SafeInspectionIssue::DefinitionMismatch { .. })
    )));
    let text = format!("{report}");
    assert!(!text.contains("PRIVATE-OTHER-DEFINITION"));

    let mut wrong_hz = base_snapshot(&compiled);
    wrong_hz.fixed_hz = 30;
    let report = assess_compatibility(&wrong_hz, &context).unwrap();
    assert_eq!(report.resume.status, CompatibilityStatus::Incompatible);
    assert_eq!(report.migration.status, CompatibilityStatus::Deferred);
    assert!(report.resume.blockers.iter().any(|blocker| matches!(
        blocker,
        CompatibilityBlocker::FixedRateMismatch {
            expected: 60,
            actual: 30
        }
    )));

    let mut with_module = base_snapshot(&compiled);
    with_module.modules.push(ModuleSnapshot {
        id: "core:inventory".to_string(),
        version: 2,
        payload: vec![1, 2, 3],
    });
    let mut module_expectations = InspectionExpectations::new();
    module_expectations
        .modules
        .push(ModuleExpectation::required("core:inventory", 2));
    let module_context = CompatibilityContext::new(&compiled, &module_expectations)
        .with_peer_wire_protocol(WIRE_PROTOCOL_VERSION)
        .with_peer_presentation_catalog(&local_catalog);
    let report = assess_compatibility(&with_module, &module_context).unwrap();
    assert_eq!(report.resume.status, CompatibilityStatus::Incompatible);
    assert_eq!(report.migration.status, CompatibilityStatus::Deferred);
    assert!(report
        .resume
        .blockers
        .iter()
        .any(|blocker| matches!(blocker, CompatibilityBlocker::ModulesPresent { count: 1 })));

    let mut unknown_rule = base_snapshot(&compiled);
    unknown_rule.rule_timers[0].rule = "lab:missing".to_string();
    let report = assess_compatibility(&unknown_rule, &context).unwrap();
    assert_eq!(report.resume.status, CompatibilityStatus::Incompatible);
    assert!(report
        .resume
        .blockers
        .iter()
        .any(|blocker| matches!(blocker, CompatibilityBlocker::UnknownTimerRule { .. })));

    let mut wrong_component = base_snapshot(&compiled);
    wrong_component.entities[0].components[0].version = 2;
    let report = assess_compatibility(&wrong_component, &context).unwrap();
    assert_eq!(report.resume.status, CompatibilityStatus::Incompatible);
    assert_eq!(report.read_only.status, CompatibilityStatus::Compatible);
    assert_eq!(report.migration.status, CompatibilityStatus::Deferred);
}

#[test]
fn privacy_payloads_and_field_values_are_not_rendered() {
    let compiled = compiled();
    let mut expected = base_snapshot(&compiled);
    expected.modules.push(ModuleSnapshot {
        id: "lab:secret".to_string(),
        version: 1,
        payload: b"SECRET-MODULE-BODY".to_vec(),
    });
    let mut actual = expected.clone();
    actual.modules[0].payload = b"SECRET-MODULE-CHANGED".to_vec();
    actual.entities[0].components[0].fields.push(FieldSnapshot {
        field_id: FieldId::new(9),
        value: FieldValue::Raw {
            tag: 9,
            payload: b"SECRET-RAW-FIELD".to_vec(),
        },
    });
    let comparison = compare_snapshots(&expected, &actual).unwrap();
    let comparison_text = format!("{comparison}");
    assert!(!comparison_text.contains("SECRET-MODULE"));
    assert!(!comparison_text.contains("SECRET-RAW-FIELD"));

    let mut out_of_range = base_snapshot(&compiled);
    out_of_range.entities[0].components[1].fields[1].value = FieldValue::I32(-987_654_321);
    let compatibility = assess_compatibility(
        &out_of_range,
        &CompatibilityContext::new(&compiled, &InspectionExpectations::new()),
    )
    .unwrap();
    let compatibility_text = format!("{compatibility}");
    assert!(!compatibility_text.contains("987654321"));
    assert!(!compatibility_text.contains("SECRET"));
    assert!(compatibility.resume.blockers.iter().any(|blocker| matches!(
        blocker,
        CompatibilityBlocker::Inspection(SafeInspectionIssue::FieldOutOfRange { .. })
    )));
}

#[test]
fn presentation_catalog_diff_is_deterministic_and_metadata_only() {
    let compiled = compiled();
    let local = FieldCatalog::from_views(compiled.definition(), compiled.views()).unwrap();
    let altered_views = LAB_VIEWS.replace("temperature_c", "temp_c");
    let altered = compile_with_views(&altered_views);
    let peer = FieldCatalog::from_views(altered.definition(), altered.views()).unwrap();

    let diff = compare_presentation_catalogs(&local, &peer);
    assert!(!diff.identical());
    assert_ne!(diff.expected_version, diff.actual_version);
    assert!(diff
        .differences
        .iter()
        .any(|difference| matches!(difference, PresentationCatalogDifference::Version { .. })));
    assert!(diff.differences.iter().any(|difference| matches!(
        difference,
        PresentationCatalogDifference::Missing { .. } | PresentationCatalogDifference::Extra { .. }
    )));
    let text = format!("{diff}");
    assert!(!text.contains("20000"));
    assert_eq!(diff, compare_presentation_catalogs(&local, &peer));
}
