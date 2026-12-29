//! Decide whether a replicated pose may become the replay baseline. No history writes here.
use super::{
    tick_delta, AppliedAuthority, AuthoritativeSnapshot, InputBuffer, OwnerInputAck, Snapshot,
};
use crate::prediction::motion_replay_contract;

#[cfg(test)]
mod tests;

// A separately replicated ACK can advance only the pose it was sampled against.
// A stale or future side component does not invalidate a usable embedded watermark.
fn paired_advance(
    packet: &AuthoritativeSnapshot,
    advance: Option<&OwnerInputAck>,
    now: u32,
) -> Option<u32> {
    let ack = advance?;
    if ack.pose_tick != packet.tick || tick_delta(now, ack.input_tick) < 0 {
        return None;
    }
    if packet
        .input_tick
        .is_some_and(|base| tick_delta(ack.input_tick, base) <= 0)
    {
        return None;
    }
    Some(ack.input_tick)
}

fn follows_last(
    packet: &AuthoritativeSnapshot,
    advance: Option<u32>,
    last: &AppliedAuthority,
) -> bool {
    // Server ticks order poses, never client history. A duplicate pose requires a new side ACK.
    let elapsed = tick_delta(packet.tick, last.server_tick);
    if elapsed < 0 {
        return false;
    }
    if elapsed == 0 {
        return advance.is_some_and(|ack| last.input_tick.is_none_or(|t| tick_delta(ack, t) > 0));
    }
    // A newer pose may correct the same input, but cannot lose or regress a known watermark.
    match (last.input_tick, advance.or(packet.input_tick)) {
        (None, _) => true,
        (Some(_), None) => false,
        (Some(previous), Some(next)) => tick_delta(next, previous) >= 0,
    }
}

fn finite_pose(state: &Snapshot) -> bool {
    state.is_finite()
}

pub(super) fn accept_authority(
    packet: &AuthoritativeSnapshot,
    advance: Option<&OwnerInputAck>,
    last: Option<&AppliedAuthority>,
    inputs: &InputBuffer,
    now: u32,
) -> Option<AppliedAuthority> {
    let contract = motion_replay_contract(packet.motion)?;
    if contract.validate_pure_replay().is_err() || contract.history_capacity == 0 {
        return None;
    }
    let advance = paired_advance(packet, advance, now);
    let input_tick = advance.or(packet.input_tick);
    if input_tick.is_some_and(|ack| tick_delta(now, ack) < 0)
        || last.is_some_and(|previous| !follows_last(packet, advance, previous))
        || !finite_pose(&packet.state)
    {
        return None;
    }
    let initial_base = last.map_or_else(
        || {
            inputs
                .first_recorded_tick()
                .map_or(now, |tick| tick.wrapping_sub(1))
        },
        |p| p.initial_base,
    );
    Some(AppliedAuthority {
        server_tick: packet.tick,
        input_tick,
        motion: packet.motion,
        initial_base,
    })
}
