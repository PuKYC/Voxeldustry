//! 外部 Rust 模块只使用公开入口，走真实新建、导出、恢复流程。
use bevy::prelude::*;
use crossbeam_channel::{bounded, unbounded};
use game_core::bevy_backend::{
    register_save_module, run_bevy_backend_compiled_survival_with_plugins, BevyControlMsg,
    BevyLifecycleMsg, SaveModule,
};
use game_core::spec::ClientBridge;

#[derive(Resource)]
struct Weather(u8);

impl SaveModule for Weather {
    const ID: &'static str = "lab:weather";
    const VERSION: u32 = 1;

    fn capture(world: &World) -> Result<Vec<u8>, String> {
        Ok(vec![world.resource::<Self>().0])
    }

    fn restore(world: &mut World, payload: &[u8]) -> Result<(), String> {
        let [value] = payload else {
            return Err("invalid weather".into());
        };
        world.resource_mut::<Self>().0 = *value;
        Ok(())
    }
}

fn round_trip(session: u64, save: Option<Vec<u8>>, initial: u8) -> Vec<u8> {
    let (control, rx) = unbounded();
    let (events, lifecycle) = unbounded();
    let (reply, result) = bounded(1);
    control.send(BevyControlMsg::CaptureSave(reply)).unwrap();
    control.send(BevyControlMsg::Shutdown).unwrap();
    let _ = run_bevy_backend_compiled_survival_with_plugins(
        rx,
        events,
        session,
        ClientBridge::new(session),
        save,
        move |app| {
            app.insert_resource(Weather(initial));
            register_save_module::<Weather>(app)?;
            assert!(register_save_module::<Weather>(app).is_err());
            Ok(())
        },
    );
    assert!(matches!(
        lifecycle.try_recv().unwrap().payload,
        BevyLifecycleMsg::Started
    ));
    result.try_recv().unwrap().unwrap()
}

#[test]
fn restored_module_replaces_plugin_defaults() {
    let saved = round_trip(1, None, 42);
    let restored = round_trip(2, Some(saved), 0);
    let global_len = u32::from_le_bytes(restored[8..12].try_into().unwrap()) as usize;
    let snapshot =
        game_engine::snapshot::GlobalSnapshot::decode(&restored[12..12 + global_len]).unwrap();
    let weather = snapshot
        .modules
        .iter()
        .find(|m| m.id == Weather::ID)
        .unwrap();
    assert_eq!(weather.version, Weather::VERSION);
    assert_eq!(weather.payload, [42]);
}
