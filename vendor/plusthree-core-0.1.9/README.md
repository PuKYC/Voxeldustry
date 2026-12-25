# plusthree-core

The statechart kernel of [plusthree](https://crates.io/crates/plusthree): `Machine`, `Snapshot`, `step`, selection, microsteps, logical timers and effects, with XState v6 semantics.

`no_std` + `alloc`. Everything here is re-exported at the root of `plusthree`.

This is an implementation crate of plusthree, released in lockstep with it. Depend on [`plusthree`](https://crates.io/crates/plusthree) instead; its version is the one that carries semver guarantees.

License: MIT.
