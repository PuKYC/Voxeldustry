use super::*;
use crate::rules::plan_new;
use bevy::prelude::World;

fn patch(target: &str, fields: &str) -> String {
    format!(
        r#"{{"schema":1,"definitions":[],"overrides":[{{"target":"{target}","set":{{{fields}}}}}]}}"#
    )
}

#[test]
fn builtin_keeps_disabled_and_checks_strict_json() {
    let disabled = builtin(false).unwrap();
    assert_eq!(disabled.rules().len(), 2);
    assert_eq!(disabled.rules()[0].id, "core:death");
    assert!(disabled.rules()[0].enabled);
    assert!(!disabled.rules()[1].enabled);
    assert_eq!(disabled.rules()[1].trigger, Trigger::Interval { ticks: 60 });
    assert!(builtin(true).unwrap().rules()[1].enabled);
    let commented = format!("// header\n{DEATH}");
    assert!(file::parse("core", "rules/d.json", &commented).is_err());
    assert!(file::parse("core", "rules/d.jsonc", &commented).is_ok());
    for bad in [
        DEATH.replace("\"schema\": 1", "\"schema\": 2"),
        DEATH.replace("\"schema\": 1", "\"schema\": 1,\"schema\": 1"),
        DEATH.replace("\"priority\": 0", "\"priority\": 0,\"priority\": 1"),
        DEATH.replace("\"on_enter\"", "\"on_enter\",\"ticks\":1"),
        DEATH.replace("\"overrides\": []", "\"extra\": []"),
        "[1,[],[]]".into(),
        format!("{DEATH} {{}}"),
        patch("core:starvation", "\"enabled\":null"),
        patch("core:starvation", "\"enabled\":true,\"enabled\":false"),
        patch("core:starvation", "\"interval_ticks\":60.0"),
        patch("core:starvation", "\"interval_ticks\":0"),
        patch("core:starvation", "\"damage_amount\":-1"),
        patch("core:starvation", "\"priority\":4"),
    ] {
        let error = file::parse("core", "rules/bad.jsonc", &bad).err().unwrap();
        assert!(error.contains("rules/bad.jsonc"), "{error}");
    }
}

#[test]
fn creation_options_override_builtin_and_world_wins_last() {
    let resolved = with_options(Options {
        survival: Some(false),
        interval_ticks: Some(5),
        damage_amount: Some(4),
    })
    .unwrap();
    let rule = &resolved.program.rules()[1];
    assert!(!rule.enabled);
    assert_eq!(rule.trigger, Trigger::Interval { ticks: 5 });
    assert_eq!(rule.actions, [Action::Damage { amount: 4 }]);
    assert_eq!(
        resolved.origins[&(rule.id.clone(), "interval_ticks")],
        "建档配置"
    );
}

#[test]
fn fingerprint_tracks_final_values_and_action_order() {
    let hash = |p: &Program| fingerprint(p, &plan_new(p), true);
    let base = builtin(true).unwrap();
    assert_ne!(hash(&base), fingerprint(&base, &plan_new(&base), false));
    let mut rules = base.rules().to_vec();
    rules.reverse();
    assert_eq!(hash(&base), hash(&Program::compile(rules).unwrap()));
    let mut rules = builtin(false).unwrap().rules().to_vec();
    rules[1].actions.push(Action::Damage { amount: 2 });
    let first = hash(&Program::compile(rules.clone()).unwrap());
    rules[1].actions.reverse();
    let second = hash(&Program::compile(rules).unwrap());
    assert_ne!(first, second);
    assert_ne!(world_identity(first, 1, 1), world_identity(first, 2, 1));
    assert_ne!(world_identity(first, 1, 1), world_identity(first, 1, 2));
}

#[test]
fn r005_missing_binding_reports_plugin_declarer_and_rule_location() {
    let errors = with_options_for_profile(Options::survival(true), Some(&["death"])).unwrap_err();
    let diagnostic = errors
        .diagnostics()
        .iter()
        .find(|diagnostic| {
            diagnostic.code == DiagnosticCode::MissingBinding
                && diagnostic.rule.as_deref() == Some("core:starvation")
        })
        .expect("应报告 R005 缺失绑定");
    assert_eq!(diagnostic.code.as_str(), "R005_MISSING_BINDING");
    assert_eq!(
        diagnostic.context.get("missing_plugin").map(String::as_str),
        Some("gameplay")
    );
    assert_eq!(
        diagnostic.context.get("declarer").map(String::as_str),
        Some("core")
    );
    assert_eq!(diagnostic.operation.as_deref(), Some("core:hunger"));
    let missing = diagnostic
        .context
        .get("missing_bindings")
        .expect("缺失项列表");
    assert!(missing.contains("core:hunger") && missing.contains("phases/runtime"));
    let location = diagnostic.location.as_ref().expect("规则来源位置");
    assert_eq!(location.package, "core");
    assert_eq!(location.file, "rules/starvation.jsonc");
    assert_eq!(location.pointer, "/definitions/0");
    assert!(
        with_options_for_profile(Options::survival(true), Some(&["gameplay", "death"])).is_ok()
    );
}

#[test]
fn creation_option_diagnostics_are_structured_r002() {
    let mut options = Options::default();
    let errors = options
        .set_integer_detailed("interval_ticks", 0)
        .unwrap_err();
    let diagnostic = errors.first().expect("应有一条诊断");
    assert_eq!(diagnostic.code, DiagnosticCode::InvalidRange);
    assert_eq!(diagnostic.code.as_str(), "R002_INVALID_RANGE");
    assert_eq!(diagnostic.field.as_deref(), Some("interval_ticks"));
    assert_eq!(diagnostic.expected.as_deref(), Some("1..=3600000"));
    assert_eq!(diagnostic.actual.as_deref(), Some("0"));
    assert_eq!(diagnostic.final_origin.as_deref(), Some("建档配置"));
    let location = diagnostic.location.as_ref().expect("配置位置");
    assert_eq!(location.pointer, "/set/interval_ticks");
}

#[test]
fn checksum_uses_stable_ids_and_active_timers() {
    use crate::rules::runtime::{Active, State};
    use crate::rules::Hunger;
    use game_engine::identity::StableEntityId;
    let make = |ids: [u64; 2], due| {
        let mut world = World::new();
        let mut state = State::default();
        for id in ids {
            let entity = world
                .spawn((StableEntityId(id), Hunger::new(id as i32, 10).unwrap()))
                .id();
            if id == 1 {
                state.set(entity, 1, Some(Active::Due(due)));
            }
        }
        world.insert_resource(state);
        rules_checksum_v1(&mut world)
    };
    assert_eq!(make([1, 2], 10), make([2, 1], 10));
    assert_ne!(make([1, 2], 10), make([1, 2], 11));
}
