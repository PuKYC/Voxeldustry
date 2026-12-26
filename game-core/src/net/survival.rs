//! Owner-only display snapshot. The mutable Hunger component never leaves the server.
use super::*;
use crate::rules::Hunger;

#[derive(Component, Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerHunger {
    pub current: i32,
    pub max: i32,
}

#[derive(Component)]
#[component(immutable)]
pub(super) struct Recipient(Entity);

impl VisibilityFilter for Recipient {
    type ClientComponent = AuthorizedClient;
    type Scope = SingleComponent<OwnerHunger>;

    fn is_visible(&self, client: Entity, authorized: Option<&AuthorizedClient>) -> bool {
        authorized.is_some() && self.0 == client
    }
}

type Candidates<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Option<&'static Hunger>,
        Option<&'static Recipient>,
        Option<&'static OwnerHunger>,
    ),
    Or<(With<NetworkPlayer>, With<Recipient>, With<OwnerHunger>)>,
>;

// Refresh immediately before replication, including frames without a fixed tick.
// Duplicate ownership is ambiguous and must revoke the snapshot on both avatars.
pub(super) fn project(
    mut commands: Commands,
    clients: Query<(), With<AuthorizedClient>>,
    owners: Query<(Entity, &NetworkPlayer)>,
    players: Candidates,
    mut unique: Local<EntityHashMap<Option<Entity>>>,
) {
    unique.clear();
    for (entity, player) in &owners {
        unique
            .entry(player.client)
            .and_modify(|id| *id = None)
            .or_insert(Some(entity));
    }
    for (entity, hunger, recipient, snapshot) in &players {
        let owner = owners
            .get(entity)
            .ok()
            .map(|(_, p)| p.client)
            .filter(|id| clients.contains(*id) && unique.get(id) == Some(&Some(entity)));
        if let (Some(owner), Some(hunger)) = (owner, hunger) {
            let next = OwnerHunger {
                current: hunger.current(),
                max: hunger.max(),
            };
            if recipient.map(|r| r.0) != Some(owner) {
                commands.entity(entity).insert((Recipient(owner), next));
            } else if snapshot != Some(&next) {
                commands.entity(entity).insert(next);
            }
        } else if recipient.is_some() || snapshot.is_some() {
            commands.entity(entity).remove::<(OwnerHunger, Recipient)>();
        }
    }
}
