use super::*;
use crate::{actor, input::InputBindingPlan, spec::CoreSpec};
use game_engine::{
    actor::{ActorInstance, ActorRuntime},
    input::PlayerInput,
};
use serde_json::{json, Value};

fn prepare(bindings: Value) -> (ResolvedActions, App) {
    let dir = TempDir::new("input");
    let manifest = json!({
        "id":"demo", "version":1, "engine_api":3,
        "actions":["menu", "leap", "cast", "repeat"],
        "input_bindings":bindings
    });
    write_file(&dir.path().join("mod.json"), &manifest.to_string());
    let package = load_package(dir.path()).unwrap();
    let mut mods = Mods::<CoreSpec>::new()
        .push(package.to_mod())
        .prepare()
        .unwrap();
    let packages = mods.take_data_only::<PackageMod<CoreSpec>>();
    (mods.actions, packages)
}

#[test]
fn rejected_actor_requests_never_fall_back_to_ui() {
    let runtime = actor::runtime();
    for bad in [
        json!({"action":"cast","trigger":"pressed","event":"unknown"}),
        json!({"action":"cast","trigger":"pressed","event":"actor.die"}),
        json!({"action":"cast","trigger":"pressed","ability":"unknown"}),
        json!({"action":"cast","trigger":"pressed","ability":"attack","capability":"unknown"}),
        json!({"action":"cast","trigger":"pressed","ability":"attack","event":"jump"}),
        json!({"action":"cast","trigger":"pressed"}),
        json!({"action":"jump","trigger":"pressed","event":"jump"}),
    ] {
        let (actions, packages) = prepare(json!([bad]));
        assert!(
            InputBindingPlan::compile(&actions, packages.world(), &runtime).is_err(),
            "{bad}"
        );
    }
    let binding = json!({"action":"cast","trigger":"pressed","ability":"attack"});
    let (actions, packages) = prepare(json!([binding, binding]));
    assert!(InputBindingPlan::compile(&actions, packages.world(), &runtime).is_err());
}

#[test]
fn compiled_edges_use_assigned_bits_and_caps_are_only_hints() {
    let (actions, packages) = prepare(json!([
        {"action":"repeat","trigger":"held","ability":"interact"},
        {"action":"leap","trigger":"pressed","event":"jump"},
        {"action":"cast","trigger":"released","ability":"attack","capability":"attack"}
    ]));
    let runtime = actor::runtime();
    let plan = InputBindingPlan::compile(&actions, packages.world(), &runtime).unwrap();
    let ui_only = InputBindingPlan::compile(&actions, &World::new(), &runtime).unwrap();
    assert_ne!(plan.fingerprint(), ui_only.fingerprint());
    let bit = |name| 1u64 << actions.lookup(name).unwrap().channel_bit;
    let player = actor::archetype_for_player(&runtime);
    let mut app = App::new();
    app.insert_resource(runtime)
        .insert_resource(plan.clone())
        .add_plugins(actor::CoreActorPlugin);
    let world = app.world_mut();
    let entity = world.spawn_empty().id();
    actor::attach_actor(world, entity, player).unwrap();
    let actor = world.get::<ActorInstance>(entity).unwrap();
    let runtime = world.resource::<ActorRuntime>();
    let mask = bit("cast") | bit("menu") | bit("leap") | bit("repeat");
    assert_eq!(plan.present(actor) & mask, bit("cast"));
    assert_eq!(plan.available(actor) & mask, bit("cast"));
    let mut events = Vec::new();
    let input = PlayerInput {
        pressed: mask,
        ..PlayerInput::NONE
    };
    ui_only.emit(&input, actor, runtime, |e| events.push(e));
    assert!(events.is_empty());
    plan.emit(&input, actor, runtime, |e| events.push(e));
    assert_eq!(events, [runtime.custom_event("jump", 0).unwrap()]);
    events.clear();
    let input = PlayerInput {
        held: bit("repeat"),
        released: bit("cast"),
        ..PlayerInput::NONE
    };
    plan.emit(&input, actor, runtime, |e| events.push(e));
    assert_eq!(
        events,
        [
            runtime.request_ability("attack").unwrap(),
            runtime.request_ability("interact").unwrap(),
        ]
    );
}
