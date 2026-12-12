//! Client-only sampling of replicated poses. The playback cursor uses *server* ticks;
//! a client joining a running game need not share its SimulationTick epoch.

use std::collections::VecDeque;

use bevy::prelude::*;
use game_engine::presentation::{
    interp::advance_render_transforms, PresentedTransform, RenderTransform,
};
use game_engine::rollback::RenderSampleSystems;

use crate::input::control::LocalPlayer;
use crate::net::AuthoritativeSnapshot;

/// Optional fixed playback delay; absence enables per-track adaptive buffering.
/// Measured in fixed ticks. Both peers must use the same fixed-step duration.
#[derive(Resource)]
pub struct RemoteInterpolationDelay(pub u32);

impl Default for RemoteInterpolationDelay {
    fn default() -> Self {
        Self(BASE_DELAY)
    }
}

/// One-shot marker: keep the owner's render endpoints until the next fixed step.
#[derive(Component)]
pub(crate) struct OwnerHandoff;

const HISTORY: usize = 64;
const BASE_DELAY: u32 = 2;
const MAX_AUTO_DELAY: u32 = 16;

/// Peak of a short window, not a lifetime high-water mark: react promptly to
/// late packets and drop back to the baseline once the delivery rate recovers.
#[derive(Default)]
struct Cadence {
    intervals: [u8; 8],
    next: usize,
    since_receive: u32,
}

impl Cadence {
    fn observe(&mut self, server_gap: u32) -> u32 {
        let interval = server_gap.max(std::mem::take(&mut self.since_receive));
        self.intervals[self.next] = interval.min(MAX_AUTO_DELAY) as u8;
        self.next = (self.next + 1) % self.intervals.len();
        BASE_DELAY.max(u32::from(*self.intervals.iter().max().unwrap()))
    }
}

/// Independent of local prediction. Expand each accepted wire delta onto a
/// monotonic timeline: even a history spanning half a u32 epoch stays ordered.
#[derive(Component)]
struct RemoteTrack {
    samples: VecDeque<(u64, RenderTransform)>,
    cursor: u64,
    cadence: Cadence,
    hold: u32,
    handoff_from: Option<RenderTransform>,
}

impl RemoteTrack {
    fn new(tick: u32, pose: RenderTransform, delay: Option<u32>) -> Self {
        let mut samples = VecDeque::with_capacity(HISTORY);
        samples.push_back((u64::from(tick), pose));
        Self {
            samples,
            cursor: u64::from(tick.saturating_sub(delay.unwrap_or(BASE_DELAY))),
            cadence: Cadence::default(),
            hold: 0,
            handoff_from: None,
        }
    }

    fn latest(&self) -> u64 {
        self.samples.back().unwrap().0
    }

    fn receive(&mut self, tick: u32, pose: RenderTransform, manual: Option<u32>) -> bool {
        let latest = self.latest();
        let gap = tick.wrapping_sub(latest as u32);
        if gap == 0 || gap > i32::MAX as u32 {
            return false;
        }
        let next = latest + u64::from(gap);
        if self.samples.len() == HISTORY {
            self.samples.pop_front();
        }
        self.samples.push_back((next, pose));
        let auto = self.cadence.observe(gap);
        let target = next.saturating_sub(u64::from(manual.unwrap_or(auto)));
        // If the adaptive target fell behind us, build the missing headroom
        // by waiting rather than rewinding. A finite hold drains on packet loss.
        self.hold = if manual.is_none() {
            self.cursor.saturating_sub(target) as u32
        } else {
            0
        };
        self.cursor = self.cursor.max(target);
        true
    }

    fn at(&self, tick: u64) -> RenderTransform {
        let hi = self.samples.partition_point(|(t, _)| *t < tick);
        if hi == 0 || hi == self.samples.len() {
            return self.samples[hi.saturating_sub(1)].1;
        }
        let (a, b) = (self.samples[hi - 1], self.samples[hi]);
        if tick == b.0 {
            return b.1;
        }
        let t = (tick - a.0) as f32 / (b.0 - a.0) as f32;
        let mut pose = RenderTransform::lerp(&a.1, &b.1, t);
        let delta = b.1.yaw - a.1.yaw;
        pose.yaw = a.1.yaw + t * delta.sin().atan2(delta.cos());
        pose
    }

    fn advance(&mut self) -> (RenderTransform, RenderTransform) {
        let prev = self
            .handoff_from
            .take()
            .unwrap_or_else(|| self.at(self.cursor));
        self.cadence.since_receive = self.cadence.since_receive.saturating_add(1);
        if self.hold == 0 {
            self.cursor = self.cursor.saturating_add(1).min(self.latest());
        } else {
            self.hold -= 1;
        }
        (prev, self.at(self.cursor))
    }
}

type Received<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static AuthoritativeSnapshot,
        Option<&'static mut RemoteTrack>,
        Option<&'static mut Transform>,
        Option<&'static PresentedTransform>,
        Has<OwnerHandoff>,
    ),
    (
        Without<LocalPlayer>,
        Or<(Changed<AuthoritativeSnapshot>, Without<RemoteTrack>)>,
    ),
>;

fn ingest(
    mut commands: Commands,
    delay: Option<Res<RemoteInterpolationDelay>>,
    mut received: Received,
) {
    let delay = delay.map(|r| r.0);
    for (entity, snapshot, track, transform, presented, handoff) in &mut received {
        let pose = RenderTransform::from_translation(snapshot.state.translation)
            .with_yaw(snapshot.state.yaw);
        if let Some(mut track) = track {
            if !track.receive(snapshot.tick, pose, delay) {
                continue;
            }
        } else {
            let mut track = RemoteTrack::new(snapshot.tick, pose, delay);
            if handoff {
                track.handoff_from = presented.map(|p| p.curr);
                commands.entity(entity).remove::<OwnerHandoff>();
            }
            if track.handoff_from.is_none() {
                let mut presented = PresentedTransform::default();
                presented.set_sampled(pose, pose);
                commands.entity(entity).insert(presented);
            }
            commands.entity(entity).insert(track);
        }
        // Logic queries see the latest accepted position, not delayed playback.
        // No velocity is installed: replicas do not integrate between packets.
        if let Some(mut transform) = transform {
            if transform.translation != snapshot.state.translation {
                transform.translation = snapshot.state.translation;
            }
        } else {
            commands
                .entity(entity)
                .insert(Transform::from_translation(snapshot.state.translation));
        }
    }
}

type Releasing<'w, 's> = Query<
    'w,
    's,
    (Entity, Has<LocalPlayer>),
    (
        With<RemoteTrack>,
        Or<(With<LocalPlayer>, Without<AuthoritativeSnapshot>)>,
    ),
>;

fn release(mut commands: Commands, stopped: Releasing) {
    for (entity, now_local) in &stopped {
        let mut entity = commands.entity(entity);
        entity.remove::<RemoteTrack>();
        if !now_local {
            entity.remove::<(PresentedTransform, Transform)>();
        }
    }
}

type Tracked<'w, 's> = Query<
    'w,
    's,
    (&'static mut RemoteTrack, &'static mut PresentedTransform),
    (Without<LocalPlayer>, With<AuthoritativeSnapshot>),
>;

fn sample(mut tracks: Tracked) {
    for (mut track, mut presented) in &mut tracks {
        let (prev, curr) = track.advance();
        if presented.prev != prev || presented.curr != curr {
            presented.set_sampled(prev, curr);
        }
    }
}

/// Install only in a network client. Uses the same presentation payload and
/// render-clock header as single-player independently of the latest authoritative logic position.
pub struct RemotePresentationPlugin;

impl Plugin for RemotePresentationPlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(
            PreUpdate,
            (ingest, release).after(crate::net::BindLocalPlayerSet),
        )
        .add_systems(
            FixedPostUpdate,
            sample
                .after(advance_render_transforms)
                .after(RenderSampleSystems),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prediction::Snapshot;

    fn snapshot(tick: u32, x: f32) -> AuthoritativeSnapshot {
        AuthoritativeSnapshot {
            tick,
            input_tick: None,
            motion: crate::net::AvatarMotion::Planar,
            state: Snapshot {
                translation: Vec3::X * x,
                velocity: Vec3::ZERO,
                yaw: 0.0,
            },
        }
    }

    fn pose(x: f32) -> RenderTransform {
        RenderTransform::from_translation(Vec3::X * x)
    }

    #[test]
    fn wrap_preserves_sparse_bracket_handoff_and_short_yaw_arc() {
        let mut track = RemoteTrack::new(u32::MAX - 2, pose(0.).with_yaw(3.), Some(3));
        track.handoff_from = Some(pose(-1.));
        assert!(track.receive(1, pose(4.).with_yaw(-3.), Some(3)));
        for stale in [u32::MAX, 0, 1, 1 + (1 << 31)] {
            assert!(!track.receive(stale, pose(99.), Some(3)));
        }
        let (prev, mid) = track.advance();
        assert_eq!(prev, pose(-1.));
        assert_eq!(mid.position[0], 2.);
        assert!((mid.yaw - std::f32::consts::PI).abs() < 1e-5);
        assert_eq!(track.advance().1.position[0], 3.);
        assert_eq!(track.advance().1, pose(4.).with_yaw(-3.));
        assert_eq!(track.advance().1, pose(4.).with_yaw(-3.));
    }

    #[test]
    fn adaptive_delay_tracks_sparse_ticks_and_arrival_jitter_then_recovers() {
        let mut track = RemoteTrack::new(100, pose(0.), None);
        track.receive(106, pose(6.), None);
        // Sparse server updates play the whole six-tick segment.
        for x in 1..=6 {
            assert_eq!(track.advance().1.position[0], x as f32);
        }
        for _ in 0..32 {
            assert_eq!(track.advance().1, pose(6.));
        }
        // An in-order packet after a long stall builds bounded headroom
        // without rewinding. A duplicate midway does not reset arrival age.
        assert!(!track.receive(106, pose(99.), None));
        assert!(track.receive(107, pose(7.), None));
        assert_eq!(track.hold, MAX_AUTO_DELAY - 1);
        for _ in 0..track.hold {
            assert_eq!(track.advance().1, pose(6.));
        }
        assert_eq!(track.advance().1, pose(7.));
        for t in 108..=130 {
            track.receive(t, pose((t - 100) as f32), None);
            track.advance();
        }
        assert_eq!(track.cursor, 130 - u64::from(BASE_DELAY) + 1);
    }

    #[test]
    fn manual_extremes_and_repeated_large_valid_gaps_are_safe() {
        let mut track = RemoteTrack::new(7, pose(0.), Some(u32::MAX));
        let mut tick = 7_u32;
        for i in 1..=2 * HISTORY {
            tick = tick.wrapping_add(i32::MAX as u32);
            assert!(track.receive(tick, pose(i as f32), Some(u32::MAX)));
            assert_eq!(track.latest(), 7 + i as u64 * i32::MAX as u64);
            assert_eq!(
                track.cursor,
                track.latest().saturating_sub(u64::from(u32::MAX))
            );
            assert!(track.advance().1.position[0].is_finite());
        }
        assert_eq!(track.samples.len(), HISTORY);
        assert!(track.receive(tick.wrapping_add(1), pose(200.), Some(0)));
        assert_eq!(track.advance(), (pose(200.), pose(200.)));
    }

    #[test]
    fn handoff_to_local_keeps_pose_but_releases_remote_history() {
        let mut app = App::new();
        app.add_plugins(RemotePresentationPlugin);
        let id = app.world_mut().spawn(snapshot(100, 3.0)).id();
        app.world_mut().run_schedule(PreUpdate);
        app.world_mut()
            .entity_mut(id)
            .insert((LocalPlayer, snapshot(101, 9.0)));
        app.world_mut().run_schedule(PreUpdate);
        assert!(app.world().get::<RemoteTrack>(id).is_none());
        assert_eq!(
            app.world()
                .get::<PresentedTransform>(id)
                .unwrap()
                .curr
                .position[0],
            3.0
        );
        app.world_mut().entity_mut(id).remove::<LocalPlayer>();
        app.world_mut().run_schedule(PreUpdate);
        assert_eq!(
            app.world()
                .get::<PresentedTransform>(id)
                .unwrap()
                .prev
                .position[0],
            9.0
        );
        app.world_mut()
            .entity_mut(id)
            .remove::<AuthoritativeSnapshot>();
        app.world_mut().run_schedule(PreUpdate);
        assert!(app.world().get::<RemoteTrack>(id).is_none());
        assert!(app.world().get::<PresentedTransform>(id).is_none());
    }

    #[test]
    fn remote_pose_uses_server_epoch_sparse_samples_and_no_extrapolation() {
        let mut app = App::new();
        app.add_plugins(RemotePresentationPlugin);
        app.insert_resource(RemoteInterpolationDelay(2));
        let remote = app.world_mut().spawn(snapshot(900, 10.0)).id();
        let local = app
            .world_mut()
            .spawn((snapshot(900, 42.0), LocalPlayer))
            .id();
        app.world_mut().run_schedule(PreUpdate);
        let x = |app: &App| {
            let p = app.world().get::<PresentedTransform>(remote).unwrap();
            (p.prev.position[0], p.curr.position[0])
        };
        assert_eq!(x(&app), (10.0, 10.0));
        assert!(app.world().get::<PresentedTransform>(local).is_none());
        app.world_mut()
            .entity_mut(remote)
            .insert(snapshot(904, 18.0));
        app.world_mut().run_schedule(PreUpdate);
        app.world_mut().run_schedule(FixedPostUpdate);
        assert_eq!(x(&app), (14.0, 16.0));
        app.world_mut()
            .entity_mut(remote)
            .insert(snapshot(903, 99.0));
        app.world_mut().run_schedule(PreUpdate);
        app.world_mut().run_schedule(FixedPostUpdate);
        assert_eq!(x(&app), (16.0, 18.0));
        assert_eq!(
            app.world().get::<Transform>(remote).unwrap().translation.x,
            18.0
        );
        app.world_mut().run_schedule(FixedPostUpdate);
        assert_eq!(x(&app), (18.0, 18.0));
    }
}
