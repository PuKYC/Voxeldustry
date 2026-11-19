//! AOI → Replicon. Replicon starts visible; initialize *negative* visibility before
//! the first send, including when the observer connects after entities already exist.

use crate::aoi::AoIManager;
use bevy::{
    ecs::entity::{EntityHashMap, EntityHashSet},
    prelude::*,
};
use bevy_replicon::{
    prelude::{Replicated, ServerSystems},
    server::visibility::{
        client_visibility::ClientVisibility, filters_mask::FilterBit, registry::FilterRegistry,
    },
    shared::replication::{registry::ReplicationRegistry, visibility::ScopeLifetime},
};

/// Server-owned binding on the player's avatar. Never replicated or read from client input.
#[derive(Component, Clone, Copy, Debug)]
pub struct NetworkPlayer {
    pub client: Entity,
}

#[derive(Resource, Clone, Copy, Debug)]
pub struct AoiVisibilityBit(pub FilterBit);
impl AoiVisibilityBit {
    pub fn bit(self) -> FilterBit {
        self.0
    }
}
impl FromWorld for AoiVisibilityBit {
    fn from_world(world: &mut World) -> Self {
        Self(
            world.resource_scope(|world, mut filters: Mut<FilterRegistry>| {
                world.resource_scope(|world, mut registry: Mut<ReplicationRegistry>| {
                    filters.register_scope::<Entity>(
                        world,
                        &mut registry,
                        ScopeLifetime::WhileVisible,
                    )
                })
            }),
        )
    }
}

pub struct AoiReplicationBridgePlugin;
impl Plugin for AoiReplicationBridgePlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<AoiVisibilityBit>()
            .add_systems(PostUpdate, apply_aoi.before(ServerSystems::Send));
    }
}

/// Read the current AOI membership rather than relying on Enter events from before
/// a connection existed. Only new clients scan the full replication candidate set.
fn apply_aoi(
    bit: Res<AoiVisibilityBit>,
    aoi: Option<Res<AoIManager>>,
    players: Query<(Entity, &NetworkPlayer)>,
    all: Query<Entity, With<Replicated>>,
    spawned: Query<Entity, Added<Replicated>>,
    mut clients: Query<(Entity, &mut ClientVisibility)>,
    mut previous: Local<EntityHashMap<EntityHashSet>>,
) {
    previous.retain(|e, _| clients.contains(*e));
    let mut bindings = EntityHashMap::default();
    for (avatar, owner) in &players {
        bindings
            .entry(owner.client)
            .and_modify(|e| *e = None)
            .or_insert(Some(avatar));
    }
    for (client, mut visibility) in &mut clients {
        // Unbound connections may themselves be the observer (spectator camera).
        let observer = bindings.get(&client).copied().unwrap_or(Some(client));
        let mut visible = EntityHashSet::default();
        if let Some(observer) = observer {
            if observer != client && all.contains(observer) {
                visible.insert(observer);
            }
            if let Some(targets) = aoi.as_ref().and_then(|m| m.get_visible_targets(observer)) {
                visible.extend(targets.iter().copied().filter(|e| all.contains(*e)));
            }
        }
        if let Some(old) = previous.get(&client).filter(|_| !visibility.is_added()) {
            for entity in &spawned {
                visibility.set(entity, bit.bit(), visible.contains(&entity));
            }
            for &gone in old.difference(&visible) {
                if all.contains(gone) {
                    visibility.set(gone, bit.bit(), false);
                }
            }
            for &new in visible.difference(old) {
                visibility.set(new, bit.bit(), true);
            }
        } else {
            for entity in &all {
                visibility.set(entity, bit.bit(), visible.contains(&entity));
            }
        }
        previous.insert(client, visible);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::StableEntityId;
    use bevy::state::app::StatesPlugin;
    use bevy_replicon::{
        prelude::*,
        test_app::{ServerTestAppExt, TestClientEntity},
    };

    #[test]
    fn hidden_before_first_send_and_after_losing_ownership() {
        let mut server = App::new();
        let mut client = App::new();
        for app in [&mut server, &mut client] {
            app.add_plugins((
                MinimalPlugins,
                StatesPlugin,
                RepliconPlugins.set(ServerPlugin::new(PostUpdate)),
            ));
            app.replicate::<StableEntityId>();
        }
        server.add_plugins(AoiReplicationBridgePlugin);
        for app in [&mut server, &mut client] {
            app.finish();
            app.cleanup();
        }
        let avatar = server
            .world_mut()
            .spawn((Replicated, StableEntityId(1)))
            .id();
        server.connect_client(&mut client);
        server.update();
        server.exchange_with_client(&mut client);
        client.update();
        let ids = |app: &mut App| {
            let world = app.world_mut();
            world
                .query::<&StableEntityId>()
                .iter(world)
                .copied()
                .collect::<Vec<_>>()
        };
        assert!(ids(&mut client).is_empty());
        let connection = **client.world().resource::<TestClientEntity>();
        server
            .world_mut()
            .entity_mut(avatar)
            .insert(NetworkPlayer { client: connection });
        server.world_mut().spawn((Replicated, StableEntityId(2)));
        server.update();
        server.exchange_with_client(&mut client);
        client.update();
        assert_eq!(ids(&mut client), [StableEntityId(1)]);
        server
            .world_mut()
            .entity_mut(avatar)
            .remove::<NetworkPlayer>();
        server.update();
        server.exchange_with_client(&mut client);
        client.update();
        assert!(ids(&mut client).is_empty());
    }
}
