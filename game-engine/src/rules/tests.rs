use super::*;

const JSON: &str = r#"{"id":"core:starvation","enabled":true,"phase":"pre_combat","priority":0,"when":{"attribute":"core:hunger","lte":0},"trigger":{"type":"interval","ticks":60},"actions":[{"type":"core:damage","amount":1}]}"#;

fn damage(id: &str) -> Rule {
    let mut rule: Rule = serde_json::from_str(JSON).unwrap();
    rule.id = id.into();
    rule
}

fn death() -> Rule {
    serde_json::from_str(r#"{"id":"core:death","enabled":true,"phase":"reaction","priority":0,"when":{"attribute":"core:health","lte":0},"trigger":{"type":"on_enter"},"actions":[{"type":"core:request_death"}]}"#).unwrap()
}

#[test]
fn strict_objects_and_scalar_types() {
    for (before, after) in [
        ("\"enabled\":true,", ""),
        ("true", "null"),
        ("true", "true,\"enabled\":false"),
        ("true", "true,\"x\":0"),
        ("\"pre_combat\"", "{\"pre_combat\":null}"),
        ("\"priority\":0", "\"priority\":32768"),
        ("\"lte\":0", "\"lte\":0,\"lte\":1"),
        ("core:hunger", "unknown"),
        (
            "{\"attribute\":\"core:hunger\",\"lte\":0}",
            "[\"core:hunger\",0]",
        ),
        ("60", "60.0"),
        ("60", "\"60\""),
        ("60", "-1"),
        ("60", "4294967296"),
        ("60", "60,\"ticks\":1"),
        ("60", "60,\"type\":\"interval\""),
        ("\"interval\"", "\"on_enter\""),
        ("\"interval\"", "1"),
        ("\"core:damage\"", "\"core:request_death\""),
        ("\"amount\":1", "\"amount\":1,\"amount\":2"),
        ("\"amount\":1", "\"amount\":null"),
        ("\"amount\":1", "\"amount\":1,\"extra\":1"),
    ] {
        let text = JSON.replace(before, after);
        assert!(serde_json::from_str::<Rule>(&text).is_err(), "{text}");
    }
    for rule in [death(), damage("pkg:name")] {
        assert_eq!(
            serde_json::from_str::<Rule>(&serde_json::to_string(&rule).unwrap()).unwrap(),
            rule
        );
    }
}

#[test]
fn compile_checks_disabled_definitions_and_reserved_operation() {
    let mut r = damage("p:r");
    r.enabled = false;
    for id in ["a", ":x", "x:", "x:1", "x:a:b", "x:A", "x:a-b", "☃:a"] {
        assert!(Program::compile(vec![damage(id)]).is_err());
    }
    assert!(Program::compile(vec![r.clone(), r.clone()]).is_err());
    for ticks in [0, MAX_TICKS + 1] {
        assert!(Program::compile(vec![Rule {
            trigger: Trigger::Interval { ticks },
            ..r.clone()
        }])
        .is_err());
    }
    for actions in [
        vec![],
        vec![Action::Damage { amount: 1 }; 9],
        vec![Action::Damage { amount: 0 }],
        vec![Action::RequestDeath],
    ] {
        assert!(Program::compile(vec![Rule {
            actions,
            ..r.clone()
        }])
        .is_err());
    }
    for bad in [
        Rule {
            phase: Phase::Reaction,
            ..r
        },
        Rule {
            id: "mod:kill".into(),
            ..death()
        },
        Rule {
            enabled: false,
            ..death()
        },
        Rule {
            trigger: Trigger::Interval { ticks: 1 },
            ..death()
        },
        Rule {
            actions: vec![Action::RequestDeath; 2],
            ..death()
        },
    ] {
        assert!(Program::compile(vec![bad]).is_err());
    }
}

#[test]
fn dense_names_and_sorted_dependencies() {
    let p = Program::compile(vec![
        death(),
        damage("b:z"),
        Rule {
            priority: i16::MIN,
            ..damage("a:a")
        },
        damage("b:a"),
        Rule {
            enabled: false,
            ..damage("c:z")
        },
    ])
    .unwrap();
    assert_eq!(p.rule_id("core:death"), Some(4));
    assert_eq!(p.watchers(Attribute::Health), [1, 2, 0, 4]);
    assert_eq!(p.watchers(Attribute::Hunger), [1, 2, 0]);
    assert!(Program::compile(
        (0..=MAX_WATCHERS)
            .map(|i| damage(&format!("p:r{i}")))
            .collect()
    )
    .is_err());
    assert!(Program::compile(vec![death(); MAX_RULES + 1])
        .unwrap_err()
        .to_string()
        .contains("R007"));
}
