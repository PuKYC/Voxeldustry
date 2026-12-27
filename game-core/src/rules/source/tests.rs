use super::*;
use crate::package::PackageManifest;
use game_engine::rules::plan_new;

fn package(id: &str, text: &str, after: &[&str]) -> LoadedPackage {
    let path = "rules/test.jsonc".to_owned();
    LoadedPackage {
        source: id.into(),
        manifest: PackageManifest {
            id: id.into(),
            version: 1,
            engine_api: 2,
            load_after: after.iter().map(|s| s.to_string()).collect(),
            load_after_optional: vec![],
            conflicts: vec![],
            exclusive_groups: vec![],
            actions: vec![],
            input_bindings: vec![],
            params: vec![],
            presentation: vec![],
            data: vec![],
            rules: vec![path.clone()],
            scripts: vec![],
        },
        data: vec![],
        rules: vec![PackageData {
            path,
            text: text.into(),
        }],
        scripts: vec![],
    }
}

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
fn only_hard_dependencies_authorize_writes_and_world_wins_last() {
    let a = package("z", &patch("core:starvation", "\"interval_ticks\":30"), &[]);
    let mut b = package("a", &patch("core:starvation", "\"interval_ticks\":10"), &[]);
    b.manifest.load_after_optional.push("z".into());
    let error = from_packages(&[a.clone(), b.clone()], true).unwrap_err();
    assert!(error.contains("a/rules") && error.contains("z/rules"));
    b.manifest.load_after_optional.clear();
    b.manifest.load_after.push("z".into());
    let packages = [b, a];
    let program = from_packages(&packages, true).unwrap();
    assert_eq!(program.rules()[1].trigger, Trigger::Interval { ticks: 10 });
    let resolved = with_options(
        &packages,
        Options {
            survival: Some(false),
            interval_ticks: Some(5),
            damage_amount: Some(4),
        },
    )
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
fn extension_ownership_and_lifecycle_are_enforced() {
    let extension = STARVATION.replace("core:starvation", "extra:burn");
    let owner = package("extra", &extension, &[]);
    let change = patch("extra:burn", "\"damage_amount\":3");
    let bad = package("bad", &change, &[]);
    assert!(from_packages(&[owner.clone(), bad], true).is_err());
    let good = package("good", &change, &["extra"]);
    let program = from_packages(&[good, owner], true).unwrap();
    assert_eq!(program.rules()[2].actions, [Action::Damage { amount: 3 }]);
    for bad in [
        STARVATION.into(),
        DEATH.replace("core:death", "extra:death"),
        patch("core:death", "\"enabled\":false"),
        patch("core:death", "\"interval_ticks\":3"),
        patch("core:missing", "\"enabled\":false"),
    ] {
        assert!(from_packages(&[package("extra", &bad, &[])], true).is_err());
    }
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
fn module_subfingerprint_ignores_comments_whitespace_and_paths() {
    let extra = "extra:burn";
    let compact = format!(
        r#"{{"schema":1,"definitions":[{{"id":"{extra}","enabled":true,"phase":"pre_combat","priority":0,"when":{{"attribute":"core:hunger","lte":0}},"trigger":{{"type":"interval","ticks":60}},"actions":[{{"type":"core:damage","amount":1}}]}}],"overrides":[]}}"#
    );
    let commented = format!(
        r#"// leading
{{
  "schema": 1, // schema
  "definitions": [
    {{
      "id": "{extra}",
      "enabled": true,
      // 注释与空白不属于共同定义
      "phase": "pre_combat",
      "priority": 0,
      "when": {{ "attribute": "core:hunger", "lte": 0 }},
      "trigger": {{ "type": "interval", "ticks": 60 }},
      "actions": [{{ "type": "core:damage", "amount": 1 }}]
    }}
  ],
  "overrides": []
}}"#
    );
    let mut first = package("extra", &compact, &[]);
    let mut second = package("extra", &commented, &[]);
    first.rules[0].path = "/tmp/first/rules/test.jsonc".into();
    second.rules[0].path = "/var/game/mods/extra/rules/test.jsonc".into();
    second.source = "/var/game/mods/extra".into();
    let first = with_options(&[first], Options::survival(true))
        .unwrap()
        .program;
    let second = with_options(&[second], Options::survival(true))
        .unwrap()
        .program;
    assert_eq!(
        crate::rules::identity::module_program(&first).fingerprint,
        crate::rules::identity::module_program(&second).fingerprint
    );
}

#[test]
fn structured_diagnostic_reports_unknown_fact_location_and_candidates() {
    let text = r#"{
  "schema": 1,
  "definitions": [
    {
      "id": "extra:burn",
      "enabled": true,
      "phase": "pre_combat",
      "priority": 0,
      "when": { "attribute": "core:heath", "lte": 0 },
      "trigger": { "type": "interval", "ticks": 60 },
      "actions": [{ "type": "core:damage", "amount": 1 }]
    }
  ],
  "overrides": []
}"#;
    let errors = with_options_detailed(&[package("extra", text, &[])], Options::survival(true))
        .unwrap_err();
    let diagnostic = errors.first().expect("应有一条结构化诊断");
    assert_eq!(diagnostic.code, DiagnosticCode::UnknownFact);
    assert_eq!(diagnostic.code.as_str(), "R001_UNKNOWN_FACT");
    let location = diagnostic.location.as_ref().expect("诊断应带来源位置");
    assert_eq!(location.package, "extra");
    assert_eq!(location.file, "rules/test.jsonc");
    assert_eq!(location.pointer, "/definitions/0/when/attribute");
    assert!(location.line.is_some());
    assert_eq!(diagnostic.candidates, ["core:health", "core:hunger"]);
    assert_eq!(diagnostic.actual.as_deref(), Some("core:heath"));
    assert!(!diagnostic.to_string().contains("/home/"));
}

#[test]
fn collects_multiple_independent_rule_errors_in_location_order() {
    let text = r#"{
  "schema": 1,
  "definitions": [
    {
      "id": "extra:first",
      "enabled": true,
      "phase": "pre_combat",
      "priority": 0,
      "when": { "attribute": "core:heath", "lte": 0 },
      "trigger": { "type": "interval", "ticks": 60 },
      "actions": [{ "type": "core:damage", "amount": 1 }]
    },
    {
      "id": "extra:second",
      "enabled": true,
      "phase": "pre_combat",
      "priority": 0,
      "when": { "attribute": "core:hunger", "lte": 0 },
      "trigger": { "type": "interval", "ticks": 60 },
      "actions": [{ "type": "core:damage", "amount": -1 }]
    }
  ],
  "overrides": []
}"#;
    let errors = with_options_detailed(&[package("extra", text, &[])], Options::survival(true))
        .unwrap_err();
    let pointers: Vec<_> = errors
        .iter()
        .map(|diagnostic| {
            diagnostic
                .location
                .as_ref()
                .map(|location| location.pointer.as_str())
                .unwrap_or_default()
        })
        .collect();
    assert_eq!(
        pointers,
        [
            "/definitions/0/when/attribute",
            "/definitions/1/actions/0/amount",
        ]
    );
    assert_eq!(errors.diagnostics()[0].code, DiagnosticCode::UnknownFact);
    assert_eq!(errors.diagnostics()[1].code, DiagnosticCode::InvalidRange);
}

#[test]
fn r004_override_conflict_reports_both_packages_and_sources() {
    let a = package(
        "a",
        &patch("core:starvation", "\"interval_ticks\":30"),
        &[],
    );
    let z = package(
        "z",
        &patch("core:starvation", "\"interval_ticks\":10"),
        &[],
    );
    let first = with_options_detailed(&[a.clone(), z.clone()], Options::survival(true))
        .unwrap_err();
    let second = with_options_detailed(&[z, a], Options::survival(true)).unwrap_err();
    assert_eq!(first, second, "诊断顺序不能依赖输入包顺序");
    let diagnostic = first
        .diagnostics()
        .iter()
        .find(|diagnostic| diagnostic.code == DiagnosticCode::OverrideConflict)
        .expect("应报告 R004 覆盖冲突");
    assert_eq!(diagnostic.code.as_str(), "R004_OVERRIDE_CONFLICT");
    assert_eq!(diagnostic.rule.as_deref(), Some("core:starvation"));
    assert_eq!(diagnostic.field.as_deref(), Some("interval_ticks"));
    assert_eq!(diagnostic.packages, ["a", "z"]);
    assert_eq!(diagnostic.related.len(), 2);
    assert_eq!(diagnostic.related[0].package, "a");
    assert_eq!(diagnostic.related[1].package, "z");
    assert!(diagnostic
        .related
        .iter()
        .all(|location| location.file == "rules/test.jsonc"
            && location.pointer.ends_with("/set/interval_ticks")));
    let location = diagnostic.location.as_ref().expect("冲突位置");
    assert_eq!(location.package, "z");
    assert_eq!(location.pointer, "/overrides/0/set/interval_ticks");
    let origin = diagnostic.final_origin.as_deref().expect("最终覆盖来源");
    assert!(origin.contains("a/rules/test.jsonc"));
    assert_eq!(diagnostic.actual.as_deref(), Some("a -> z"));
}

#[test]
fn r005_missing_binding_reports_plugin_declarer_and_rule_location() {
    let errors = with_options_for_profile(
        &[],
        Options::survival(true),
        Some(&["death"]),
    )
    .unwrap_err();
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
    assert!(with_options_for_profile(
        &[],
        Options::survival(true),
        Some(&["gameplay", "death"])
    )
    .is_ok());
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
