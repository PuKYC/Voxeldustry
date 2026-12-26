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

#[test]
fn s01_guide_example_all_permutations() {
    let mut bleeding = damage("curse:bleeding");
    bleeding.when.attribute = Attribute::Health;
    bleeding.when.lte = 4;
    bleeding.trigger = Trigger::Interval { ticks: 30 };
    let mut famine = damage("winter:famine");
    famine.when.lte = 5;
    famine.actions = vec![Action::Damage { amount: 2 }];
    famine.trigger = Trigger::Interval { ticks: 120 };
    let mut rules = vec![famine, death(), bleeding, damage("core:starvation")];
    let p = Program::compile(rules.clone()).unwrap();
    let plan = plan_new(&p);
    let mut permutations = std::collections::BTreeSet::new();
    for i in 0..4 {
        rules.swap(0, i);
        for j in 1..4 {
            rules.swap(1, j);
            for k in 2..4 {
                rules.swap(2, k);
                permutations.insert(rules.iter().map(|r| r.id.clone()).collect::<Vec<_>>());
                let candidate = Program::compile(rules.clone()).unwrap();
                assert_eq!(candidate.fingerprint(), p.fingerprint());
                let graph = plan_new(&candidate);
                assert_eq!(graph, plan);
                assert_eq!(graph.canonical_bytes(), plan.canonical_bytes());
                rules.swap(2, k);
            }
            rules.swap(1, j);
        }
        rules.swap(0, i);
    }
    assert_eq!(permutations.len(), 24);
    assert_eq!(plan.batches().len(), 3);
    assert_eq!(plan.batches()[0].rules, ["curse:bleeding"]);
    assert_eq!(
        plan.batches()[1].rules,
        ["core:starvation", "winter:famine"]
    );
    assert_eq!(plan.batches()[2].rules, ["core:death"]);
    assert_eq!(plan.batch_for_rule(0), Some(2));
    use Node::*;
    assert_eq!(
        plan.edges(),
        &std::collections::BTreeSet::from([
            (ObservePre, Batch(0)),
            (ObservePre, Batch(1)),
            (Batch(0), CommitDamage),
            (Batch(1), CommitDamage),
            (CommitDamage, ApplyDamage),
            (ApplyDamage, ObserveHealth),
            (ObserveHealth, Batch(2)),
            (Batch(2), CommitDeath),
            (CommitDeath, Cleanup)
        ])
    );
    assert_eq!(plan.kernel(1), Some(Kernel::HungerInterval));
    assert_eq!(validate_saved(&plan.canonical_bytes(), &p).unwrap(), plan);
}

#[test]
fn s07_bucket_boundaries_cover_each_rule_once() {
    for (count, expected) in [(0, 0), (1, 1), (32, 1), (33, 2), (65, 3)] {
        let program =
            Program::compile((0..count).map(|i| damage(&format!("p:r{i:02}"))).collect()).unwrap();
        let plan = validate_saved(&plan_new(&program).canonical_bytes(), &program).unwrap();
        assert_eq!(plan.batches().len(), expected);
        let ids = plan
            .batches()
            .iter()
            .flat_map(|b| {
                b.rules.iter().map(|name| {
                    let id = program.rule_id(name).unwrap();
                    assert_eq!(plan.batch_for_rule(id), Some(b.id));
                    id
                })
            })
            .collect::<Vec<_>>();
        assert_eq!(ids, (0..count).collect::<Vec<_>>());
        assert_eq!(program.watchers(Attribute::Hunger), ids);
    }
}

#[test]
fn s03_new_limit_does_not_change_frozen_batches() {
    let p = Program::compile((0..65).map(|i| damage(&format!("p:r{i:02}"))).collect()).unwrap();
    let original = plan_new(&p);
    let saved = original.canonical_bytes();
    let upgraded = planner::plan_with_limit(&p, 8);
    assert_eq!((original.batches().len(), upgraded.batches().len()), (3, 9));
    let before = planner_calls_on_current_thread();
    let restored = validate_saved(&saved, &p).unwrap();
    assert_eq!(restored.canonical_bytes(), saved);
    assert_eq!(restored, original);
    assert_eq!(planner_calls_on_current_thread(), before);
}

#[test]
fn old_split_and_member_order_survive_validation() {
    let p = Program::compile((0..65).map(|i| damage(&format!("p:r{i:02}"))).collect()).unwrap();
    let before = planner_calls_on_current_thread();
    let mut plan = plan_new(&p);
    let created = planner_calls_on_current_thread();
    assert_eq!(created, before + 1);
    assert_eq!(
        plan.batches
            .iter()
            .map(|b| b.rules.len())
            .collect::<Vec<_>>(),
        [32, 32, 1]
    );
    plan.planner_version = 42;
    let moved = plan.batches[0].rules.pop().unwrap();
    plan.batches[1].rules.push(moved);
    plan.batches[0].rules.reverse();
    let bytes = plan.canonical_bytes();
    let reopened = Program::from_canonical_bytes(&p.canonical_bytes()).unwrap();
    let restored = validate_saved(&bytes, &reopened).unwrap();
    assert_eq!(restored.batch_for_rule(31), Some(1));
    assert_eq!(restored.canonical_bytes(), bytes);
    assert!(validate_saved(&bytes[..bytes.len() - 1], &reopened).is_err());
    assert_eq!(planner_calls_on_current_thread(), created);
}

#[test]
fn s04_validate_semantics_even_with_correct_checksum() {
    let p = Program::compile(vec![
        death(),
        damage("p:a"),
        damage("p:b"),
        Rule {
            enabled: false,
            ..damage("p:c")
        },
    ])
    .unwrap();
    let plan = plan_new(&p);
    let before = planner_calls_on_current_thread();
    for (change, diagnostic) in [
        (
            (|s: &mut Plan| {
                s.batches[0].rules.pop();
            }) as fn(&mut Plan),
            "missing p:b",
        ),
        (
            |s| s.batches[0].rules.push("p:a".into()),
            "batch/0 p:a: duplicate rule",
        ),
        (
            |s| {
                s.edges.remove(&(Node::CommitDamage, Node::ApplyDamage));
            },
            "CommitDamage, ApplyDamage",
        ),
    ] {
        let mut bad = plan.clone();
        change(&mut bad);
        let message = validate_saved(&bad.canonical_bytes(), &p)
            .unwrap_err()
            .to_string();
        assert!(message.contains(diagnostic), "{message}");
    }
    let reject = |change: fn(&mut Plan)| {
        let mut bad = plan.clone();
        change(&mut bad);
        assert!(
            validate_saved(&bad.canonical_bytes(), &p).is_err(),
            "{bad:?}"
        );
    };
    reject(|s| s.batches[0].rules.clear());
    reject(|s| s.batches[0].rules[0] = "p:b".into());
    reject(|s| s.batches[0].rules[0] = "p:c".into());
    reject(|s| s.batches[0].rules[0] = "p:x".into());
    reject(|s| s.batches[1].id = 0);
    reject(|s| s.batches[0].phase = Phase::Reaction);
    reject(|s| {
        s.kernels.insert(0, Kernel::HealthInterval);
    });
    reject(|s| {
        s.edges.insert((Node::Batch(99), Node::Cleanup));
    });
    reject(|s| {
        s.edges.insert((Node::Batch(0), Node::Batch(0)));
    });
    reject(|s| {
        s.edges.insert((Node::Batch(0), Node::ObserveHealth));
    });
    let mut cycle = plan.clone();
    cycle.edges.insert((Node::Cleanup, Node::ObservePre));
    let message = validate_saved(&cycle.canonical_bytes(), &p)
        .unwrap_err()
        .to_string();
    for part in ["R008_PLAN_CYCLE", "Cleanup", "ObservePre", "CommitDamage"] {
        assert!(message.contains(part), "{message}");
    }
    let mut rules = p.rules().to_vec();
    rules.last_mut().unwrap().priority = 1;
    assert!(
        validate_saved(&plan.canonical_bytes(), &Program::compile(rules).unwrap())
            .unwrap_err()
            .to_string()
            .contains("R010")
    );
    assert_eq!(planner_calls_on_current_thread(), before);
}

#[test]
fn bounded_binary_roundtrips_and_rejects_corruption() {
    let mut r = damage("pkg:abc");
    r.when.lte = i32::MIN;
    r.priority = -1;
    r.actions.push(Action::Damage { amount: i32::MAX });
    for rules in [vec![], vec![death()], vec![r, death()]] {
        let p = Program::compile(rules).unwrap();
        let mut bytes = p.canonical_bytes();
        assert_eq!(Program::from_canonical_bytes(&bytes).unwrap(), p);
        for n in 0..bytes.len() {
            assert!(Program::from_canonical_bytes(&bytes[..n]).is_err());
        }
        bytes.push(0);
        assert!(Program::from_canonical_bytes(&bytes).is_err());
        let plan = plan_new(&p);
        let mut bytes = plan.canonical_bytes();
        assert_eq!(validate_saved(&bytes, &p).unwrap(), plan);
        for n in 0..bytes.len() {
            assert!(validate_saved(&bytes[..n], &p).is_err());
            bytes[n] ^= 1;
            assert!(validate_saved(&bytes, &p).is_err());
            bytes[n] ^= 1;
        }
    }
}
