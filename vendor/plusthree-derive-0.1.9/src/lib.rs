//! The macros of plusthree: `#[derive(Context, Event, Children,
//! VariantName)]` and `machine!`. Use them through the `plusthree` crate, which re-exports them
//! (also in `plusthree::prelude`).
//!
//! The generated code names only `::core` and the plusthree traits, so it
//! works in `no_std` crates. It refers to the traits as `::plusthree::Context`
//! and so on; `#[context(crate = "path")]` and `#[event(crate = "path")]`
//! point it at another path, such as `plusthree_core`.

mod case;
mod children;
mod context;
mod event;
mod machine;
mod variant;

use proc_macro::TokenStream;
use syn::{DeriveInput, parse_macro_input};

/// Derives `Context` for a struct and generates its patch type.
///
/// For `struct Ctx { count: u32 }` this generates `CtxPatch { count:
/// Option<u32> }` with the same generics and visibility, a by-value setter per
/// field (`p.count(1)`), and `Context::apply`, which applies the `Some`
/// fields and returns the old values as the inverse patch. Tuple structs get
/// setters named `_0`, `_1`, and so on.
///
/// The patch implements `Default`, `Clone`, `Debug`, `PartialEq` and `Eq`
/// whenever its field types do; no bounds are added to the generic
/// parameters. `Context` also needs the struct to be `Clone`.
///
/// Attributes:
/// - `#[context(show)]` on a field shows it in the Stately Inspector
///   (`Context::show_fields`); no field shows unless marked. Flags,
///   numbers, durations (in milliseconds), text, `Option`s of those and
///   `#[derive(VariantName)]` enums (by variant name) can be shown
///   (`ShowField`).
/// - `#[context(show_with = path)]` on a field shows `path(&field)`
///   instead, such as `Option::is_some` to show whether a token is set but
///   not the token.
/// - `#[context(crate = "path")]` on the struct names the crate that
///   exports `Context` (default `::plusthree`).
///
/// ```
/// use plusthree::Context;
///
/// #[derive(Context, Clone, Default)]
/// struct Ctx { count: u32, name: String }
///
/// let mut ctx = Ctx::default();
/// // Setters take the patch by value and return it, so they chain.
/// let undo = ctx.apply(CtxPatch::default().count(3));
/// assert_eq!((ctx.count, ctx.name.as_str()), (3, ""));
/// // `apply` returns the inverse patch.
/// ctx.apply(undo);
/// assert_eq!(ctx.count, 0);
/// ```
///
/// ```
/// use plusthree::Context;
/// use std::time::Duration;
///
/// #[derive(Context, Clone, Default)]
/// struct Session {
///     #[context(show)]
///     retries: u32,
///     #[context(show)]
///     wait: Duration,
///     #[context(show_with = Option::is_some)]
///     token: Option<String>,
///     /// Not shown.
///     user: String,
/// }
///
/// let s = Session { token: Some("secret".into()), ..Default::default() };
/// let mut shown = Vec::new();
/// // A value borrows from the context only during the call.
/// s.show_fields(&mut |name, value| shown.push(format!("{name}: {value:?}")));
/// assert_eq!(shown, ["retries: U64(0)", "wait: U64(0)", "token: Bool(true)"]);
/// ```
#[proc_macro_derive(Context, attributes(context))]
pub fn derive_context(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    context::expand(input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Derives `Event` and `EventKinds` for an enum.
///
/// Each variant gets a name, by default the variant name verbatim. For
/// `enum Ev { Inc, Add { n: u32 } }` this also generates the fieldless
/// `EvKind { Inc, Add }`, with `EvKind::ALL`, `const fn name()` and
/// `const fn index()`. `Event::index` is a match on the variant, and
/// `Event::NAMES[i]` is the name of the variant declared at position `i`.
/// `Event` needs the enum to be `Clone`.
///
/// Attributes:
/// - `#[event(rename = "user.login")]` on a variant sets its name.
/// - `#[event(rename_all = "...")]` on the enum renames every variant without
///   its own `rename`, using serde's rules: `lowercase`, `UPPERCASE`,
///   `PascalCase`, `camelCase`, `snake_case`, `SCREAMING_SNAKE_CASE`,
///   `kebab-case` or `SCREAMING-KEBAB-CASE`.
/// - `#[event(crate = "path")]` names the crate that exports `Event` and
///   `EventKinds` (default `::plusthree`).
///
/// ```
/// use plusthree::{Event, EventKinds};
///
/// #[derive(Event, Clone)]
/// #[event(rename_all = "snake_case")]
/// enum Ev {
///     KeyPressed { key: char },
///     #[event(rename = "user.login")]
///     Login,
/// }
///
/// assert_eq!(Ev::KeyPressed { key: 'a' }.name(), "key_pressed");
/// assert_eq!(Ev::Login.name(), "user.login");
/// assert_eq!(Ev::Login.kind(), EvKind::Login);
/// assert_eq!(EvKind::KeyPressed.name(), "key_pressed");
/// ```
#[proc_macro_derive(Event, attributes(event))]
pub fn derive_event(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    event::expand(input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Derives `Children` for an enum of the actor kinds a machine can invoke or
/// spawn (design §13.3). Each variant is one kind of child, and its fields
/// are the child's input.
///
/// For `enum Kids { #[child(output = u32)] Worker { n: u32 }, Pinger }` this
/// generates `KidsOutput { Worker(u32) }`, `KidsSnapshot {}` and
/// `KidsError {}` (a variant for each kind that declares that type, so
/// `onDone` handlers match on the child's typed output), and implements
/// `Children` with `src()` returning the variant's source name, by default
/// the variant name verbatim. The generated enums derive `Clone` and
/// `Debug`, so the declared types need both.
///
/// Attributes:
/// - `#[child(output = T, snapshot = T, error = T)]` on a variant declares
///   the types its child reports in `xstate.done.actor`,
///   `xstate.snapshot.actor` and `xstate.error.actor`.
/// - `#[child(src = "fetch")]` on a variant sets its source name.
/// - `#[children(rename_all = "...")]` on the enum renames every variant
///   without its own `src`, with `#[derive(Event)]`'s rules.
/// - `#[children(message = T)]` sets `Children::Message`, the events the
///   machine sends to other actors (default `()`).
/// - `#[children(crate = "path")]` names the crate that exports `Children`
///   (default `::plusthree`).
#[proc_macro_derive(Children, attributes(children, child))]
pub fn derive_children(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    children::expand(input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Derives `VariantName` for an enum: each value is named by its variant,
/// verbatim, never by its data. Use it on a machine's effect enum to name
/// its effects in the Stately Inspector, or on an enum a shown context
/// field holds.
///
/// Attributes: `#[variant_name(crate = "path")]` names the crate that
/// exports `VariantName` (default `::plusthree`).
///
/// ```
/// use plusthree::VariantName;
///
/// #[derive(VariantName)]
/// enum Fx {
///     Send { to: String, body: String },
///     Notify(String),
///     Beep,
/// }
///
/// let fx = Fx::Send { to: "ana@example.com".into(), body: "hi".into() };
/// assert_eq!(fx.variant_name(), "Send");
/// assert_eq!(Fx::Notify("new mail".into()).variant_name(), "Notify");
/// assert_eq!(Fx::Beep.variant_name(), "Beep");
/// ```
#[proc_macro_derive(VariantName, attributes(variant_name))]
pub fn derive_variant_name(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    variant::expand(input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Defines a statechart (design §5.3). Sugar over the typed builder
/// (`plusthree::StateBuilder`): it checks state references at compile
/// time and generates typed state handles.
///
/// ```
/// use plusthree::prelude::*;
///
/// #[derive(Context, Clone, Default)]
/// struct Ctx { count: u32 }
/// #[derive(Event, Clone)]
/// enum Ev { Inc, Add { n: u32 }, Reset }
/// #[derive(Debug)]
/// enum Fx { Beep(u32) }
///
/// plusthree::machine! {
///     Counter { context: Ctx, events: Ev, effects: Fx }
///     id: "counter",
///     initial: active,
///     states: {
///         active: {
///             on: {
///                 Ev::Inc => |a, _| Transition::stay().patch(|p| p.count(a.context.count + 1)),
///                 Ev::Add { n } => |a, enq| { enq.action(Fx::Beep(*n)); Transition::stay().patch(|p| p.count(a.context.count + n)) },
///                 Ev::Reset => idle,
///             },
///             after: { 5s => idle },
///         },
///         idle: { on: { Ev::Inc => active } },
///     }
/// }
///
/// # fn main() {
/// // Counter::machine() -> &'static Machine<Counter>, built once
/// // Counter::build() -> Result<Machine<Counter>, BuildError>, a fresh one
/// let m = Counter::machine();
/// let mut fx = Effects::new();
/// let mut snap = m.initial((), &mut fx).unwrap();
/// m.step(&mut snap, Ev::Add { n: 2 }, &mut fx);
/// assert_eq!(snap.context().count, 2);
/// m.step(&mut snap, Ev::Reset, &mut fx);
/// assert!(snap.matches(counter::states::IDLE));
/// # }
/// ```
///
/// The macro defines a type and a module, so invoke it at module level, not
/// inside a function body.
///
/// **Header.** `Name { context: C, events: E, .. }` declares a unit struct
/// `Name` implementing `Types`. `context` and `events` are required;
/// `effects`, `emitted`, `input`, `output` and `children` default to `()`
/// and `error` to `Infallible`. `crate: path` points the generated code at
/// another path to the `plusthree` crate.
///
/// **Machine keys.** `id: "..."` (required), `init: |input| ctx` (the
/// context factory; default `C::default()`), and any state key for the
/// root.
///
/// **State keys.** `type: parallel | final | history`, `history: shallow |
/// deep` and `target: <state>` (history default), `initial: <child>` or a
/// function initial (a closure or a path with `::` returning
/// `Transition::to(handle)`), or `{ target: <child>, input: |a| value }`
/// (required when a non-parallel state has `states`), `id: "..."`, `entry`, `exit`, `output` (a closure or a path
/// to a function), `on: { pattern => transition, .. }`, `always`, `after: {
/// 500ms => transition, .. }` (`ms`, `s`, `min`, `h`, a parenthesized
/// `Duration` expression, or the name of a delay function), `delays: {
/// name: |a| duration, .. }` (delay functions for this state and its
/// descendants), `on_done`, `on_error`, `tags: ["..."]`, `states: { key: {
/// .. }, .. }`.
///
/// **Event patterns.** A key such as `Ev::Add { n }`, `Ev::Set(x)` or
/// `Ev::A | Ev::B` selects the event kinds; its bindings (references into
/// the event) are in scope in the transition's handlers. A pattern that
/// does not match every value of its variant, such as `Ev::Set(0)`, also
/// guards the transition.
///
/// **Wildcards.** A string key is a v6 wildcard descriptor: `"*"` matches
/// every event, built-in ones included, and `"user.*"` matches `user` and
/// `user.<anything>`. Exact keys win over wildcards, and longer wildcards
/// over shorter ones. The handlers read the event from `a.event`, an
/// `Envelope`. With a binding, `ev @ "user.*"`, `ev` is the user event
/// (`&Ev`) and built-in events skip the transition.
///
/// **Transitions.** A target (`sibling`, `sibling.child`, `.child`,
/// `#state.id`); a transition function given as a closure `|a, enq| ..` or
/// a path with `::` (`self::handler`), returning `Transition`,
/// `Option<Transition>`, `()` or those in a `Result`; an object `{ target:
/// t | [t, ..], guard: g, actions: h, reenter: true, input: |a| value }`
/// (`input` is the state input of the targets it enters); or a list `[..]` of
/// those, tried in order. Inside handlers `Transition` names
/// `Transition<Name>`, so `Transition::stay().patch(|p| ..)` needs no
/// annotation, and `Patch` names the context's patch type, so an action
/// returns `Some(Patch::default().count(n))`.
///
/// **Handler signatures.** Closures take `|a, enq|` (guards, inputs and
/// delays `|a|`). A transition, action, entry or exit handler given as a
/// path may take `fn(&Args<Name>, &mut Enq<Name>)` or, when it enqueues
/// nothing, just `fn(&Args<Name>)`; any other signature is an error on the
/// path.
///
/// **Handler results.** A transition function returns `Transition`,
/// `Option<Transition>` (`None` without enqueued effects declines the
/// event), `()` (like `None`: targetless if it enqueued something, else it
/// declines; return `Transition::stay()` to take the event regardless) or
/// one of those in a
/// `Result<_, E>` whose `Err` raises `xstate.error.execution`. A closure
/// that only returns `Err` needs its type spelled out, since Rust cannot
/// pick among those: `|_, _| -> Result<(), E> { Err(e) }`. Entry, exit and
/// `actions` functions return `()`, `Option<Patch>` (the context's patch
/// type) or those in a `Result`.
///
/// **Handles.** `mod name::states` (the struct name in snake case) holds a
/// `StateRef<Name>` constant per state, named in SCREAMING_SNAKE_CASE;
/// children of a state are in a module named after it:
/// `player::states::on::modes::audio::MUTED`.
#[proc_macro]
pub fn machine(input: TokenStream) -> TokenStream {
    machine::machine(input)
}

/// Parses `crate = "path"`, shared by the derives.
fn parse_crate_path(meta: &syn::meta::ParseNestedMeta) -> syn::Result<syn::Path> {
    let lit: syn::LitStr = meta.value()?.parse()?;
    lit.parse().map_err(|_| {
        syn::Error::new(
            lit.span(),
            "expected a path to the crate that exports the plusthree traits, such as \"plusthree_core\"",
        )
    })
}

/// Doc attributes, so generated public items pass `#![deny(missing_docs)]`.
fn doc(text: String) -> proc_macro2::TokenStream {
    quote::quote!(#[doc = #text])
}
