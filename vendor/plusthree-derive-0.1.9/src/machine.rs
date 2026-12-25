//! `machine!`: parses the DSL, checks state references, and emits typed
//! builder calls plus typed state handles (design §5.3).

use proc_macro2::{Span, TokenStream};
use quote::{format_ident, quote, quote_spanned};
use syn::ext::IdentExt;
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::{Expr, Ident, LitStr, Pat, Path, Token, Type, Visibility, braced, bracketed};

// ---------------------------------------------------------------- syntax

struct Input {
    vis: Visibility,
    name: Ident,
    types: Vec<(Ident, Type)>,
    krate: Path,
    id: LitStr,
    init: Option<Expr>,
    root: Body,
}

#[derive(Default)]
struct Body {
    kind: Option<Ident>,
    history: Option<Ident>,
    target: Option<Target>,
    initial: Option<Initial>,
    id: Option<LitStr>,
    entry: Option<Expr>,
    exit: Option<Expr>,
    output: Option<Expr>,
    on: Vec<(OnKey, Value)>,
    always: Option<Value>,
    after: Vec<(Delay, Value)>,
    on_done: Option<Value>,
    on_error: Option<Value>,
    tags: Vec<LitStr>,
    delays: Vec<(Ident, Expr)>,
    invokes: Vec<Invoke>,
    states: Vec<(Ident, Body)>,
    /// Only on the root.
    machine_id: Option<LitStr>,
    init: Option<Expr>,
}

enum Initial {
    /// A child key.
    Key(Ident),
    /// `{ target: child, input: |a| .. }`: a child key with an input.
    Object { key: Ident, input: Expr },
    /// A function initial: a closure or a path with `::`.
    Func(Expr),
}

/// One `invoke` object.
struct Invoke {
    src: Expr,
    id: Option<LitStr>,
    registry_key: Option<LitStr>,
    on_done: Option<Handlers>,
    on_error: Option<Handlers>,
    on_snapshot: Option<Handlers>,
    timeout: Option<(Delay, Value)>,
}

/// The transitions of a child event: one value, or arms keyed by patterns
/// over the child's typed output, error or snapshot, tried in order.
enum Handlers {
    Value(Value),
    Arms(Vec<(Pat, Value)>),
}

/// The child events, with the builder's `ActorEvent` variant and the
/// accessor that reads their data.
const ACTOR_EVENTS: [(&str, &str, &str); 3] = [
    ("xstate.done.actor.", "Done", "actor_output"),
    ("xstate.error.actor.", "Error", "actor_error"),
    ("xstate.snapshot.actor.", "Snapshot", "actor_snapshot"),
];

/// What an `on` entry is keyed by.
enum OnKey {
    /// An event pattern such as `Ev::Add { n }`.
    Event(Pat),
    /// A wildcard descriptor such as `"user.*"`, optionally binding the user
    /// event (`ev @ "user.*"`).
    Wildcard {
        descriptor: LitStr,
        bind: Option<Ident>,
    },
    /// A child event such as `"xstate.done.actor.job"` (an index into
    /// `ACTOR_EVENTS` and the child id), optionally binding its data
    /// (`out @ "xstate.done.actor.job"`).
    Actor {
        event: usize,
        id: LitStr,
        bind: Option<Ident>,
    },
}

/// One transition, or a list of candidates tried in order.
struct Value(Vec<Trans>);

#[allow(clippy::large_enum_variant)] // parsed once at compile time
enum Trans {
    Target(Target),
    Func(Expr),
    Object {
        targets: Vec<Target>,
        guard: Option<Expr>,
        actions: Option<Expr>,
        reenter: Option<syn::LitBool>,
        input: Option<Expr>,
    },
}

#[derive(Clone)]
enum TargetKind {
    /// `a.b`: a sibling of the source, then its descendants.
    Sibling,
    /// `.a.b`: a child of the source.
    Child,
    /// `#id`: the state whose id is `id`.
    Id(String),
}

#[derive(Clone)]
struct Target {
    kind: TargetKind,
    segments: Vec<Ident>,
    span: Span,
}

enum Delay {
    Nanos(u64, Span),
    Expr(Expr),
    /// A delay function declared in `delays`.
    Named(Ident),
}

impl Parse for Input {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let vis: Visibility = input.parse()?;
        let name: Ident = input.parse()?;
        let content;
        braced!(content in input);
        let mut types = Vec::new();
        let mut krate: Path = syn::parse_quote!(::plusthree);
        while !content.is_empty() {
            let key = Ident::parse_any(&content)?;
            content.parse::<Token![:]>()?;
            if key == "crate" {
                krate = content.parse()?;
            } else {
                const KEYS: [&str; 8] = [
                    "context", "events", "effects", "emitted", "input", "output", "error",
                    "children",
                ];
                if !KEYS.contains(&key.to_string().as_str()) {
                    return Err(syn::Error::new(
                        key.span(),
                        format!(
                            "unknown machine type `{key}`; expected one of {}, or `crate`",
                            KEYS.join(", ")
                        ),
                    ));
                }
                if types.iter().any(|(k, _): &(Ident, Type)| *k == key) {
                    return Err(syn::Error::new(key.span(), format!("duplicate `{key}`")));
                }
                types.push((key, content.parse()?));
            }
            if !content.is_empty() {
                content.parse::<Token![,]>()?;
            }
        }
        for required in ["context", "events"] {
            if !types.iter().any(|(k, _)| k == required) {
                return Err(syn::Error::new(
                    name.span(),
                    format!("the machine needs `{required}: Type` between the braces"),
                ));
            }
        }
        let mut root = parse_fields(input, true)?;
        let id = root
            .machine_id
            .take()
            .ok_or_else(|| syn::Error::new(name.span(), "the machine needs an `id: \"...\"`"))?;
        let init = root.init.take();
        Ok(Input {
            vis,
            name,
            types,
            krate,
            id,
            init,
            root,
        })
    }
}

const STATE_KEYS: &str = "type, history, target, initial, id, entry, exit, output, on, always, after, delays, on_done, on_error, invoke, tags, states";

/// The `key: value` fields of a state, up to the end of `input`.
fn parse_fields(input: ParseStream, root: bool) -> syn::Result<Body> {
    let mut b = Body::default();
    let mut seen: Vec<String> = Vec::new();
    while !input.is_empty() {
        let key = Ident::parse_any(input)?;
        let name = key.unraw().to_string();
        if seen.contains(&name) {
            return Err(syn::Error::new(key.span(), format!("duplicate `{name}`")));
        }
        seen.push(name.clone());
        input.parse::<Token![:]>()?;
        match name.as_str() {
            "type" => {
                let kind = Ident::parse_any(input)?;
                if !["parallel", "final", "history"].contains(&kind.to_string().as_str()) {
                    return Err(syn::Error::new(
                        kind.span(),
                        "expected `parallel`, `final` or `history`; states with children are compound, others atomic",
                    ));
                }
                b.kind = Some(kind);
            }
            "history" => {
                let kind: Ident = input.parse()?;
                if kind != "shallow" && kind != "deep" {
                    return Err(syn::Error::new(kind.span(), "expected `shallow` or `deep`"));
                }
                b.history = Some(kind);
            }
            "target" => b.target = Some(parse_target(input)?),
            "initial" if input.peek(syn::token::Brace) => {
                let content;
                braced!(content in input);
                let (mut key, mut init) = (None, None);
                while !content.is_empty() {
                    let k: Ident = content.parse()?;
                    content.parse::<Token![:]>()?;
                    match k.to_string().as_str() {
                        "target" => key = Some(content.parse::<Ident>()?),
                        "input" => init = Some(parse_handler(&content)?),
                        _ => {
                            return Err(syn::Error::new(
                                k.span(),
                                "an initial object has `target: <child>` and `input: |a| ..`",
                            ));
                        }
                    }
                    if !content.is_empty() {
                        content.parse::<Token![,]>()?;
                    }
                }
                let (Some(key), Some(input)) = (key, init) else {
                    return Err(syn::Error::new(
                        content.span(),
                        "an initial object needs `target: <child>` and `input: |a| ..`",
                    ));
                };
                b.initial = Some(Initial::Object { key, input });
            }
            "initial" => {
                b.initial = Some(if is_handler(input) {
                    Initial::Func(input.parse()?)
                } else {
                    Initial::Key(input.parse()?)
                })
            }
            "id" if root => b.machine_id = Some(input.parse()?),
            "id" => b.id = Some(input.parse()?),
            "init" if root => b.init = Some(input.parse()?),
            "entry" => b.entry = Some(parse_handler(input)?),
            "exit" => b.exit = Some(parse_handler(input)?),
            "output" => b.output = Some(parse_handler(input)?),
            "on" => {
                let content;
                braced!(content in input);
                while !content.is_empty() {
                    let key = on_key(Pat::parse_multi(&content)?)?;
                    content.parse::<Token![=>]>()?;
                    b.on.push((key, content.parse()?));
                    if !content.is_empty() {
                        content.parse::<Token![,]>()?;
                    }
                }
            }
            "always" => b.always = Some(input.parse()?),
            "invoke" if input.peek(syn::token::Bracket) => {
                let content;
                bracketed!(content in input);
                while !content.is_empty() {
                    b.invokes.push(parse_invoke(&content)?);
                    if !content.is_empty() {
                        content.parse::<Token![,]>()?;
                    }
                }
            }
            "invoke" => b.invokes.push(parse_invoke(input)?),
            "on_done" => b.on_done = Some(input.parse()?),
            "on_error" => b.on_error = Some(input.parse()?),
            "after" => {
                let content;
                braced!(content in input);
                while !content.is_empty() {
                    let delay = parse_delay(&content)?;
                    content.parse::<Token![=>]>()?;
                    b.after.push((delay, content.parse()?));
                    if !content.is_empty() {
                        content.parse::<Token![,]>()?;
                    }
                }
            }
            "delays" => {
                let content;
                braced!(content in input);
                while !content.is_empty() {
                    let name: Ident = content.parse()?;
                    content.parse::<Token![:]>()?;
                    b.delays.push((name, parse_handler(&content)?));
                    if !content.is_empty() {
                        content.parse::<Token![,]>()?;
                    }
                }
            }
            "tags" => {
                let content;
                bracketed!(content in input);
                b.tags = Punctuated::<LitStr, Token![,]>::parse_terminated(&content)?
                    .into_iter()
                    .collect();
            }
            "states" => {
                let content;
                braced!(content in input);
                while !content.is_empty() {
                    let key: Ident = content.parse()?;
                    content.parse::<Token![:]>()?;
                    let inner;
                    braced!(inner in content);
                    b.states.push((key, parse_fields(&inner, false)?));
                    if !content.is_empty() {
                        content.parse::<Token![,]>()?;
                    }
                }
            }
            _ => {
                let extra = if root { "init, " } else { "" };
                return Err(syn::Error::new(
                    key.span(),
                    format!("unknown key `{name}`; expected one of {extra}{STATE_KEYS}"),
                ));
            }
        }
        if !input.is_empty() {
            input.parse::<Token![,]>()?;
        }
    }
    Ok(b)
}

/// Whether the input starts with a closure or a path with `::`, which
/// name functions where a state key could also appear.
fn is_handler(input: ParseStream) -> bool {
    if input.peek(Token![|]) || input.peek(Token![||]) || input.peek(Token![move]) {
        return true;
    }
    let fork = input.fork();
    fork.parse::<Path>()
        .is_ok_and(|p| p.segments.len() > 1 || p.leading_colon.is_some())
}

/// A wildcard descriptor as v6 matches it: `*`, or a prefix of tokens
/// followed by `.*` (an infix `*` never matches).
fn is_wildcard(d: &str) -> bool {
    d == "*"
        || d.strip_suffix(".*")
            .is_some_and(|p| !p.is_empty() && p.split('.').all(|t| !t.is_empty() && t != "*"))
}

fn on_key(pat: Pat) -> syn::Result<OnKey> {
    let (lit, bind) = match &pat {
        Pat::Lit(l) => (&l.lit, None),
        Pat::Ident(i) => match i.subpat.as_ref().map(|(_, p)| &**p) {
            Some(Pat::Lit(l)) if i.by_ref.is_none() && i.mutability.is_none() => {
                (&l.lit, Some(i.ident.clone()))
            }
            _ => return Ok(OnKey::Event(pat)),
        },
        _ => return Ok(OnKey::Event(pat)),
    };
    match lit {
        syn::Lit::Str(descriptor) if is_wildcard(&descriptor.value()) => Ok(OnKey::Wildcard {
            descriptor: descriptor.clone(),
            bind,
        }),
        syn::Lit::Str(key) => {
            let v = key.value();
            for (event, (prefix, _, _)) in ACTOR_EVENTS.iter().enumerate() {
                if let Some(id) = v.strip_prefix(prefix)
                    && !id.is_empty()
                    && !id.contains('*')
                {
                    return Ok(OnKey::Actor {
                        event,
                        id: LitStr::new(id, key.span()),
                        bind,
                    });
                }
            }
            Err(syn::Error::new(lit.span(), STRING_KEY_HELP))
        }
        _ => Err(syn::Error::new(lit.span(), STRING_KEY_HELP)),
    }
}

const STRING_KEY_HELP: &str = "a string key is a wildcard descriptor (`\"*\"` or a prefix ending in `.*`, such as `\"user.*\"`) or a child event (`\"xstate.done.actor.<id>\"`, `\"xstate.error.actor.<id>\"` or `\"xstate.snapshot.actor.<id>\"`); write a single event as `Enum::Variant`";

fn parse_invoke(input: ParseStream) -> syn::Result<Invoke> {
    let content;
    let brace = braced!(content in input);
    let mut src = None;
    let mut inv = Invoke {
        src: syn::parse_quote!(()),
        id: None,
        registry_key: None,
        on_done: None,
        on_error: None,
        on_snapshot: None,
        timeout: None,
    };
    let mut seen: Vec<String> = Vec::new();
    while !content.is_empty() {
        let key: Ident = content.parse()?;
        let name = key.to_string();
        if seen.contains(&name) {
            return Err(syn::Error::new(key.span(), format!("duplicate `{name}`")));
        }
        seen.push(name.clone());
        content.parse::<Token![:]>()?;
        match name.as_str() {
            "src" => src = Some(parse_handler(&content)?),
            "id" => inv.id = Some(content.parse()?),
            "registry_key" => inv.registry_key = Some(content.parse()?),
            "on_done" => inv.on_done = Some(content.parse()?),
            "on_error" => inv.on_error = Some(content.parse()?),
            "on_snapshot" => inv.on_snapshot = Some(content.parse()?),
            "timeout" => {
                let entry;
                braced!(entry in content);
                let delay = parse_delay(&entry)?;
                entry.parse::<Token![=>]>()?;
                let value = entry.parse()?;
                if entry.peek(Token![,]) {
                    entry.parse::<Token![,]>()?;
                }
                if !entry.is_empty() {
                    return Err(
                        entry.error("an invoke has one `timeout: { <delay> => <transition> }`")
                    );
                }
                inv.timeout = Some((delay, value));
            }
            _ => {
                return Err(syn::Error::new(
                    key.span(),
                    "unknown invoke key; expected `src`, `id`, `registry_key`, `on_done`, `on_error`, `on_snapshot` or `timeout`",
                ));
            }
        }
        if !content.is_empty() {
            content.parse::<Token![,]>()?;
        }
    }
    inv.src = src.ok_or_else(|| {
        syn::Error::new(
            brace.span.join(),
            "an invoke needs `src: |a| ..`, which returns the child source",
        )
    })?;
    Ok(inv)
}

impl Parse for Handlers {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        // `{ key: .. }` is a transition object; `{ Pat => .. }` are arms.
        let fork = input.fork();
        let arms = fork.peek(syn::token::Brace) && {
            let content;
            braced!(content in fork);
            !content.is_empty()
                && !(content.peek(Ident) && content.peek2(Token![:]) && !content.peek2(Token![::]))
        };
        if !arms {
            return Ok(Handlers::Value(input.parse()?));
        }
        let content;
        braced!(content in input);
        let mut arms = Vec::new();
        while !content.is_empty() {
            let pat = Pat::parse_multi(&content)?;
            content.parse::<Token![=>]>()?;
            arms.push((pat, content.parse()?));
            if !content.is_empty() {
                content.parse::<Token![,]>()?;
            }
        }
        Ok(Handlers::Arms(arms))
    }
}

/// The `__private` helper that calls a handler of `role`: closures get
/// their argument types from it; paths to functions may also take `(a)`
/// only (see `TransitionPath` in the facade).
fn handler_fn(f: &Expr, role: &str) -> Ident {
    match f {
        Expr::Path(_) => Ident::new(&format!("{role}_path"), Span::call_site()),
        _ => Ident::new(role, Span::call_site()),
    }
}

/// For a handler that is a path to a function, the builder call that names
/// the implementation in `slot` after the function, for export (the macro
/// wraps every handler in a closure, which would make it anonymous).
fn path_label(f: &Expr, slot: &str) -> TokenStream {
    match f {
        Expr::Path(p) => match p.path.segments.last() {
            Some(seg) => {
                let name = seg.ident.unraw().to_string();
                quote!(.__label(#slot, #name))
            }
            None => quote!(),
        },
        _ => quote!(),
    }
}

fn parse_handler(input: ParseStream) -> syn::Result<Expr> {
    let e: Expr = input.parse()?;
    match e {
        Expr::Closure(_) | Expr::Path(_) => Ok(e),
        _ => Err(syn::Error::new(
            e.span(),
            "expected a closure or a path to a function",
        )),
    }
}

fn parse_target(input: ParseStream) -> syn::Result<Target> {
    if input.peek(LitStr) {
        return Err(input.error(
            "write the target state's name without quotes, such as `b`, `.child` or `#m.b`",
        ));
    }
    let kind = if input.peek(Token![.]) {
        input.parse::<Token![.]>()?;
        TargetKind::Child
    } else if input.peek(Token![#]) {
        input.parse::<Token![#]>()?;
        let mut end;
        let first;
        let mut id = if input.peek(LitStr) {
            let l = input.parse::<LitStr>()?;
            end = l.span();
            first = end;
            l.value()
        } else {
            let i = Ident::parse_any(input)?;
            end = i.span();
            first = end;
            i.to_string()
        };
        while input.peek(Token![.]) {
            input.parse::<Token![.]>()?;
            id.push('.');
            let i = Ident::parse_any(input)?;
            end = i.span();
            id.push_str(&i.to_string());
        }
        return Ok(Target {
            kind: TargetKind::Id(id),
            segments: Vec::new(),
            span: first.join(end).unwrap_or(first),
        });
    } else {
        TargetKind::Sibling
    };
    let mut segments = vec![input.parse::<Ident>()?];
    while input.peek(Token![.]) {
        input.parse::<Token![.]>()?;
        segments.push(input.parse()?);
    }
    let span = segments
        .iter()
        .skip(1)
        .fold(segments[0].span(), |s, i| s.join(i.span()).unwrap_or(s));
    Ok(Target {
        kind,
        segments,
        span,
    })
}

fn parse_trans(input: ParseStream) -> syn::Result<Trans> {
    if input.peek(syn::token::Brace) {
        let content;
        braced!(content in input);
        let mut targets = Vec::new();
        let (mut guard, mut actions, mut reenter, mut input) = (None, None, None, None);
        while !content.is_empty() {
            let key: Ident = content.parse()?;
            content.parse::<Token![:]>()?;
            match key.to_string().as_str() {
                "target" if content.peek(syn::token::Bracket) => {
                    let list;
                    bracketed!(list in content);
                    while !list.is_empty() {
                        targets.push(parse_target(&list)?);
                        if !list.is_empty() {
                            list.parse::<Token![,]>()?;
                        }
                    }
                }
                "target" => targets.push(parse_target(&content)?),
                "guard" => guard = Some(parse_handler(&content)?),
                "actions" => actions = Some(parse_handler(&content)?),
                "reenter" => reenter = Some(content.parse()?),
                "input" => input = Some(parse_handler(&content)?),
                _ => {
                    return Err(syn::Error::new(
                        key.span(),
                        "unknown transition key; expected `target`, `guard`, `actions`, `reenter` or `input`",
                    ));
                }
            }
            if !content.is_empty() {
                content.parse::<Token![,]>()?;
            }
        }
        return Ok(Trans::Object {
            targets,
            guard,
            actions,
            reenter,
            input,
        });
    }
    // A path with `::` is a function; an identifier or dotted path is a state.
    if is_handler(input) {
        return Ok(Trans::Func(input.parse()?));
    }
    if input.peek(Ident) || input.peek(Token![.]) || input.peek(Token![#]) || input.peek(LitStr) {
        return Ok(Trans::Target(parse_target(input)?));
    }
    Err(input.error(
        "expected a target state, a closure, a path to a function (`self::name`), `{ target: .. }` or a list of those",
    ))
}

impl Parse for Value {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        if input.peek(syn::token::Bracket) {
            let content;
            bracketed!(content in input);
            let mut v = Vec::new();
            while !content.is_empty() {
                v.push(parse_trans(&content)?);
                if !content.is_empty() {
                    content.parse::<Token![,]>()?;
                }
            }
            Ok(Value(v))
        } else {
            Ok(Value(vec![parse_trans(input)?]))
        }
    }
}

fn parse_delay(input: ParseStream) -> syn::Result<Delay> {
    if input.peek(syn::token::Paren) {
        let content;
        syn::parenthesized!(content in input);
        return Ok(Delay::Expr(content.parse()?));
    }
    if input.peek(Ident) {
        return Ok(Delay::Named(input.parse()?));
    }
    let lit: syn::Lit = input.parse()?;
    let (digits, suffix) = match &lit {
        syn::Lit::Int(i) => (i.base10_digits().to_string(), i.suffix().to_string()),
        syn::Lit::Float(f) => (f.base10_digits().to_string(), f.suffix().to_string()),
        _ => return Err(syn::Error::new(lit.span(), DELAY_HELP)),
    };
    let unit: f64 = match suffix.as_str() {
        "ms" => 1e6,
        "s" => 1e9,
        "min" => 60e9,
        "h" => 3600e9,
        _ => return Err(syn::Error::new(lit.span(), DELAY_HELP)),
    };
    let value: f64 = digits
        .parse()
        .map_err(|_| syn::Error::new(lit.span(), DELAY_HELP))?;
    let nanos = value * unit;
    if !(0.0..=u64::MAX as f64).contains(&nanos) || nanos.fract() != 0.0 {
        return Err(syn::Error::new(
            lit.span(),
            "delay out of range or finer than a nanosecond",
        ));
    }
    Ok(Delay::Nanos(nanos as u64, lit.span()))
}

const DELAY_HELP: &str = "expected a delay such as `500ms`, `5s`, `1.5s`, `2min` or `1h`, a parenthesized `Duration` expression, or the name of a delay declared in `delays`";

// ---------------------------------------------------------------- the tree

struct Node<'a> {
    key: String,
    parent: Option<usize>,
    children: Vec<usize>,
    /// The state id (`#id` targets).
    id: String,
    /// Path from the root, as `StateId` constants are named.
    keys: Vec<&'a Ident>,
    body: &'a Body,
}

fn flatten<'a>(
    body: &'a Body,
    key: Option<&'a Ident>,
    parent: Option<usize>,
    machine_id: &str,
    nodes: &mut Vec<Node<'a>>,
) {
    let me = nodes.len();
    let mut keys = parent.map(|p| nodes[p].keys.clone()).unwrap_or_default();
    keys.extend(key);
    let id = match (&body.id, parent) {
        (Some(id), _) => id.value(),
        (None, None) => machine_id.to_string(),
        (None, Some(_)) => {
            let path: Vec<_> = keys.iter().map(|k| k.unraw().to_string()).collect();
            format!("{machine_id}.{}", path.join("."))
        }
    };
    nodes.push(Node {
        key: key.map(|k| k.unraw().to_string()).unwrap_or_default(),
        parent,
        children: Vec::new(),
        id,
        keys,
        body,
    });
    for (k, child) in &body.states {
        let c = nodes.len();
        nodes[me].children.push(c);
        flatten(child, Some(k), Some(me), machine_id, nodes);
    }
}

struct Checker<'a, 'b> {
    nodes: &'b [Node<'a>],
    errors: Option<syn::Error>,
}

impl Checker<'_, '_> {
    fn error(&mut self, span: Span, msg: impl std::fmt::Display) {
        let e = syn::Error::new(span, msg);
        match &mut self.errors {
            Some(errs) => errs.combine(e),
            None => self.errors = Some(e),
        }
    }

    fn child(&self, s: usize, key: &str) -> Option<usize> {
        self.nodes[s]
            .children
            .iter()
            .copied()
            .find(|&c| self.nodes[c].key == key)
    }

    fn describe(&self, s: usize) -> String {
        if self.nodes[s].parent.is_none() {
            "the root".to_string()
        } else {
            format!(
                "`{}`",
                self.nodes[s]
                    .keys
                    .iter()
                    .map(|k| k.unraw().to_string())
                    .collect::<Vec<_>>()
                    .join(".")
            )
        }
    }

    fn child_list(&self, s: usize) -> String {
        let names: Vec<_> = self.nodes[s]
            .children
            .iter()
            .map(|&c| format!("`{}`", self.nodes[c].key))
            .collect();
        if names.is_empty() {
            "it has no children".to_string()
        } else {
            format!("expected one of {}", names.join(", "))
        }
    }

    /// v6 `resolveTarget` from `source`; `relative_to_parent` resolves
    /// sibling paths from the parent (transitions and history defaults).
    fn resolve(&mut self, source: usize, t: &Target) -> Option<usize> {
        let mut s = match &t.kind {
            TargetKind::Id(id) => {
                let found = self.nodes.iter().position(|n| n.id == *id);
                if found.is_none() {
                    self.error(t.span, format!("no state has the id `{id}`"));
                }
                return found;
            }
            TargetKind::Child => source,
            TargetKind::Sibling => match self.nodes[source].parent {
                Some(p) => p,
                None => {
                    self.error(
                        t.span,
                        "a root transition cannot target a sibling; write `.child` to target a child of the root",
                    );
                    return None;
                }
            },
        };
        for seg in &t.segments {
            let key = seg.unraw().to_string();
            match self.child(s, &key) {
                Some(c) => s = c,
                None => {
                    let mut msg = format!(
                        "no state `{key}` in {}; {}",
                        self.describe(s),
                        self.child_list(s)
                    );
                    let elsewhere: Vec<_> = self
                        .nodes
                        .iter()
                        .filter(|n| n.key == key)
                        .map(|n| format!("`#{}`", n.id))
                        .collect();
                    if !elsewhere.is_empty() {
                        msg += &format!(
                            "; to target a state outside this scope, use its id: {}",
                            elsewhere.join(" or ")
                        );
                    }
                    self.error(seg.span(), msg);
                    return None;
                }
            }
        }
        Some(s)
    }

    fn check_value(&mut self, s: usize, v: &Value) {
        for t in &v.0 {
            match t {
                Trans::Target(t) => {
                    self.resolve(s, t);
                }
                Trans::Object { targets, .. } => {
                    for t in targets {
                        self.resolve(s, t);
                    }
                }
                Trans::Func(_) => {}
            }
        }
    }

    /// A named delay must be declared by `s` or an ancestor.
    fn check_delay(&mut self, s: usize, name: &Ident) {
        let mut visible = Vec::new();
        let mut at = Some(s);
        while let Some(n) = at {
            for (k, _) in &self.nodes[n].body.delays {
                if k == name {
                    return;
                }
                visible.push(format!("`{k}`"));
            }
            at = self.nodes[n].parent;
        }
        let hint = if visible.is_empty() {
            "declare it in `delays: { name: |a| .. }` on this state or an ancestor".to_string()
        } else {
            format!("expected one of {}", visible.join(", "))
        };
        self.error(
            name.span(),
            format!(
                "no delay named `{name}`; {hint}, or wrap a constant or expression in parentheses: `({name}) => ..`"
            ),
        );
    }

    fn check(&mut self, s: usize, key_span: Span) {
        let n = &self.nodes[s];
        let b = n.body;
        let kind = b.kind.as_ref().map(|k| k.to_string());
        let has_children = !b.states.is_empty();
        match kind.as_deref() {
            Some("history") => {
                if has_children {
                    self.error(key_span, "a history state cannot have children");
                }
                match &b.target {
                    None => self.error(key_span, "a history state needs a default `target`"),
                    Some(t) => {
                        if matches!(t.kind, TargetKind::Child) {
                            self.error(t.span, "a history default is resolved from the parent; write it as a sibling path");
                        } else if n.parent.is_none() {
                            self.error(key_span, "the root cannot be a history state");
                        } else {
                            self.resolve(s, t);
                        }
                    }
                }
            }
            Some("final") if has_children => {
                self.error(key_span, "a final state cannot have children")
            }
            Some("parallel") if b.initial.is_some() => self.error(
                initial_span(b.initial.as_ref().unwrap()),
                "a parallel state has no `initial`: all its children are active",
            ),
            None if has_children && b.initial.is_none() => self.error(
                key_span,
                format!(
                    "{} has children, so it needs `initial: <child>`; {}",
                    self.describe(s),
                    self.child_list(s)
                ),
            ),
            _ => {}
        }
        if let Some(h) = &b.history
            && kind.as_deref() != Some("history")
        {
            self.error(h.span(), "`history` goes with `type: history`");
        }
        if let Some(t) = &b.target
            && kind.as_deref() != Some("history")
        {
            self.error(
                t.span,
                "a state-level `target` is the default of a history state; add `type: history`",
            );
        }
        if let Some(init) = &b.initial {
            if !has_children {
                self.error(initial_span(init), "`initial` needs `states`");
            } else if let Initial::Key(init) | Initial::Object { key: init, .. } = init
                && self.child(s, &init.unraw().to_string()).is_none()
            {
                let msg = format!("no child `{init}`; {}", self.child_list(s));
                self.error(init.span(), msg);
            }
        }
        let mut seen: Vec<String> = Vec::new();
        for (k, _) in &b.delays {
            let key = k.unraw().to_string();
            if seen.contains(&key) {
                self.error(k.span(), format!("duplicate delay `{key}`"));
            }
            seen.push(key);
        }
        for (d, _) in &b.after {
            if let Delay::Named(name) = d {
                self.check_delay(s, name);
            }
        }
        for inv in &b.invokes {
            for h in [&inv.on_done, &inv.on_error, &inv.on_snapshot]
                .into_iter()
                .flatten()
            {
                match h {
                    Handlers::Value(v) => self.check_value(s, v),
                    Handlers::Arms(arms) => {
                        for (_, v) in arms {
                            self.check_value(s, v);
                        }
                    }
                }
            }
            if let Some((d, v)) = &inv.timeout {
                if let Delay::Named(name) = d {
                    self.check_delay(s, name);
                }
                self.check_value(s, v);
            }
        }
        let mut seen: Vec<String> = Vec::new();
        for (k, _) in &b.states {
            let key = k.unraw().to_string();
            if seen.contains(&key) {
                self.error(k.span(), format!("duplicate state `{key}`"));
            }
            seen.push(key);
        }
        for (_, v) in &b.on {
            self.check_value(s, v);
        }
        for v in [&b.always, &b.on_done, &b.on_error].into_iter().flatten() {
            self.check_value(s, v);
        }
        for (_, v) in &b.after {
            self.check_value(s, v);
        }
        let children = self.nodes[s].children.clone();
        for (c, (k, _)) in children.into_iter().zip(&b.states) {
            self.check(c, k.span());
        }
    }
}

// ---------------------------------------------------------------- codegen

struct Gen<'a> {
    krate: &'a Path,
    machine: &'a Ident,
    events: &'a Type,
    /// Type-checks every event pattern against the events type, including
    /// those that become no `match` (static targets).
    pattern_checks: std::cell::RefCell<Vec<TokenStream>>,
}

impl Gen<'_> {
    fn target_str(t: &Target) -> String {
        let path: Vec<_> = t.segments.iter().map(|s| s.unraw().to_string()).collect();
        match &t.kind {
            TargetKind::Sibling => path.join("."),
            TargetKind::Child => format!(".{}", path.join(".")),
            TargetKind::Id(id) => format!("#{id}"),
        }
    }

    /// Wraps a call to user code: the event pattern's bindings are in scope,
    /// and `Transition` names the machine's transition type.
    fn wrap(
        &self,
        pat: Option<(&Pat, &TokenStream)>,
        call: TokenStream,
        otherwise: TokenStream,
    ) -> TokenStream {
        let krate = self.krate;
        let m = self.machine;
        let body = match pat {
            Some((pat, scrutinee)) => quote! {
                match #scrutinee {
                    #[allow(unused_variables)]
                    ::core::option::Option::Some(#pat) => #call,
                    _ => #otherwise,
                }
            },
            None => call,
        };
        quote! {{
            #[allow(dead_code)]
            type Transition = #krate::Transition<#m>;
            #[allow(dead_code)]
            type Patch = #krate::Patch<#m>;
            #body
        }}
    }

    /// `pat`: the handler runs only when `Some(pat)` matches the scrutinee
    /// (an `Option<&_>` read from `__a`: the user event, or a child's data).
    /// The flag says whether the trigger alone does not guarantee that, so
    /// static transitions need a guard.
    fn trans(&self, pat: Option<(&Pat, bool, &TokenStream)>, t: &Trans) -> TokenStream {
        let refutable = pat.is_some_and(|(_, r, _)| r);
        let pat = pat.map(|(p, _, sc)| (p, sc));
        let krate = self.krate;
        let m = self.machine;
        let a = Ident::new("__a", Span::mixed_site());
        let enq = Ident::new("__enq", Span::mixed_site());
        let tb = Ident::new("__t", Span::mixed_site());
        // A refutable pattern on a static transition becomes a guard.
        let pattern_guard = |guard: Option<&Expr>| -> TokenStream {
            match (pat.filter(|_| refutable), guard) {
                (_, Some(g)) => {
                    let call = quote_spanned!(g.span()=> #krate::__private::call_guard::<#m, _, _>(#g, #a));
                    let w = self.wrap(pat, call, quote!(::core::result::Result::Ok(false)));
                    let l = path_label(g, "guard");
                    quote!(.guard(move |#a| #w) #l)
                }
                (Some((p, sc)), None) => quote! {
                    .guard(move |#a| match #sc {
                        #[allow(unused_variables)]
                        ::core::option::Option::Some(#p) => true,
                        _ => false,
                    })
                },
                (None, None) => quote!(),
            }
        };
        match t {
            Trans::Target(target) => {
                let s = LitStr::new(&Self::target_str(target), target.span);
                let g = pattern_guard(None);
                quote_spanned!(target.span=> #tb.to(#s) #g)
            }
            Trans::Func(f) => {
                let call = {
                    let call = handler_fn(f, "call_transition");
                    quote_spanned!(f.span()=> #krate::__private::#call::<#m, _, _>(#f, #a, #enq))
                };
                let w = self.wrap(
                    pat,
                    call,
                    quote!(::core::result::Result::Ok(::core::option::Option::None)),
                );
                let l = path_label(f, "func");
                quote!(#tb.func(move |#a, #enq| #w) #l)
            }
            Trans::Object {
                targets,
                guard,
                actions,
                reenter,
                input,
            } => {
                let targets = targets.iter().map(|t| {
                    let s = LitStr::new(&Self::target_str(t), t.span);
                    quote_spanned!(t.span=> .to(#s))
                });
                let reenter = reenter.iter().map(|r| quote!(.reenter(#r)));
                let g = pattern_guard(guard.as_ref());
                let actions = actions.iter().map(|f| {
                    let call = { let call = handler_fn(f, "call_action"); quote_spanned!(f.span()=> #krate::__private::#call::<#m, _, _>(#f, #a, #enq)) };
                    let w = self.wrap(pat, call, quote!(::core::result::Result::Ok(::core::option::Option::None)));
                    let l = path_label(f, "action");
                    quote!(.action(move |#a, #enq| #w) #l)
                });
                // The pattern matched when the transition is taken: its
                // guard checked it.
                let inputs = input.iter().map(|f| {
                    let call = quote_spanned!(f.span()=> #krate::__private::call_input::<#m, _, _>(#f, #a));
                    let w = self.wrap(pat, call, quote!(::core::unreachable!()));
                    let l = path_label(f, "input");
                    quote!(.input(move |#a| #w) #l)
                });
                quote!(#tb #(#targets)* #(#reenter)* #g #(#actions)* #(#inputs)*)
            }
        }
    }

    fn value(
        &self,
        method: &str,
        pre: TokenStream,
        pat: Option<(&Pat, bool, &TokenStream)>,
        v: &Value,
    ) -> TokenStream {
        let method = Ident::new(method, Span::call_site());
        let tb = Ident::new("__t", Span::mixed_site());
        let calls = v.0.iter().map(|t| {
            let body = self.trans(pat, t);
            quote!(.#method(#pre |#tb| #body))
        });
        quote!(#(#calls)*)
    }

    fn kind_of(&self, p: &Path) -> syn::Result<TokenStream> {
        let krate = self.krate;
        let events = self.events;
        if p.segments.len() < 2 {
            return Err(syn::Error::new(
                p.span(),
                "write the event as `Enum::Variant` so it is not mistaken for a binding",
            ));
        }
        let variant = &p.segments.last().unwrap().ident;
        Ok(quote_spanned! {variant.span()=>
            {
                type __Kind = <#events as #krate::EventKinds>::Kind;
                __Kind::#variant
            }
        })
    }

    fn kinds(&self, pat: &Pat, out: &mut Vec<TokenStream>) -> syn::Result<()> {
        match pat {
            Pat::Or(or) => {
                for c in &or.cases {
                    self.kinds(c, out)?;
                }
                Ok(())
            }
            Pat::Path(p) => {
                out.push(self.kind_of(&p.path)?);
                Ok(())
            }
            Pat::Struct(p) => {
                out.push(self.kind_of(&p.path)?);
                Ok(())
            }
            Pat::TupleStruct(p) => {
                out.push(self.kind_of(&p.path)?);
                Ok(())
            }
            Pat::Paren(p) => self.kinds(&p.pat, out),
            Pat::Ident(i) if i.subpat.is_none() => Err(syn::Error::new(
                i.span(),
                "write the event as `Enum::Variant`; a bare name is a binding",
            )),
            _ => Err(syn::Error::new(
                pat.span(),
                "expected an event pattern such as `Ev::Inc`, `Ev::Add { n }` or `Ev::A | Ev::B`",
            )),
        }
    }

    fn state(&self, b: &Body) -> syn::Result<TokenStream> {
        let krate = self.krate;
        let mut out = TokenStream::new();
        if let Some(k) = &b.kind {
            out.extend(match k.to_string().as_str() {
                "parallel" => quote_spanned!(k.span()=> .parallel()),
                "final" => quote_spanned!(k.span()=> .final_state()),
                _ => {
                    let deep = b.history.as_ref().is_some_and(|h| h == "deep");
                    let hk = if deep { quote!(Deep) } else { quote!(Shallow) };
                    let t = b.target.as_ref().map(Self::target_str).unwrap_or_default();
                    quote_spanned!(k.span()=> .history(#krate::ir::HistoryKind::#hk, #t))
                }
            });
        }
        for (name, f) in &b.delays {
            let s = LitStr::new(&name.unraw().to_string(), name.span());
            out.extend(quote_spanned!(name.span()=> .delay(#s, #f)));
        }
        match &b.initial {
            Some(Initial::Key(i)) => {
                let s = LitStr::new(&i.unraw().to_string(), i.span());
                out.extend(quote_spanned!(i.span()=> .initial(#s)));
            }
            Some(Initial::Object { key, input }) => {
                let s = LitStr::new(&key.unraw().to_string(), key.span());
                let tb = Ident::new("__t", Span::mixed_site());
                out.extend(
                    quote_spanned!(key.span()=> .initial_with(|#tb| #tb.to(#s).input(#input))),
                );
            }
            Some(Initial::Func(f)) => {
                let m = self.machine;
                let a = Ident::new("__a", Span::mixed_site());
                let enq = Ident::new("__enq", Span::mixed_site());
                let call = {
                    let call = handler_fn(f, "call_transition");
                    quote_spanned!(f.span()=> #krate::__private::#call::<#m, _, _>(#f, #a, #enq))
                };
                let w = self.wrap(None, call, quote!());
                let l = path_label(f, "initial");
                out.extend(quote!(.initial_fn(move |#a, #enq| #w) #l));
            }
            None => {}
        }
        if let Some(id) = &b.id {
            out.extend(quote!(.id(#id)));
        }
        for (name, f) in [
            ("entry", &b.entry),
            ("exit", &b.exit),
            ("output", &b.output),
        ] {
            if let Some(f) = f {
                let method = Ident::new(name, f.span());
                let l = path_label(f, name);
                let f = match f {
                    // A path to an entry or exit function may take `(a)`.
                    Expr::Path(_) if name != "output" => {
                        let m = self.machine;
                        let a = Ident::new("__a", Span::mixed_site());
                        let enq = Ident::new("__enq", Span::mixed_site());
                        let call = quote_spanned!(f.span()=> #krate::__private::call_action_path::<#m, _, _>(#f, #a, #enq));
                        quote!(move |#a, #enq| #call)
                    }
                    _ => self.wrap(None, quote!(#f), quote!()),
                };
                out.extend(quote!(.#method(#f) #l));
            }
        }
        for t in &b.tags {
            out.extend(quote!(.tag(#t)));
        }
        for (key, v) in &b.on {
            let pat = match key {
                OnKey::Event(pat) => pat,
                OnKey::Wildcard { descriptor, bind } => {
                    // A binding gets the user event; built-in events skip it.
                    let pat: Option<Pat> = bind.as_ref().map(|b| syn::parse_quote!(#b));
                    let sc = self.event_scrutinee();
                    let pat = pat.as_ref().map(|p| (p, true, &sc));
                    out.extend(self.value("on_wildcard_with", quote!(#descriptor,), pat, v));
                    continue;
                }
                OnKey::Actor { event, id, bind } => {
                    // A binding gets the child's data.
                    let (_, variant, accessor) = ACTOR_EVENTS[*event];
                    let variant = Ident::new(variant, id.span());
                    let pat: Option<Pat> = bind.as_ref().map(|b| syn::parse_quote!(#b));
                    let sc = Self::actor_scrutinee(accessor);
                    let pat = pat.as_ref().map(|p| (p, true, &sc));
                    let pre = quote!(#krate::ActorEvent::#variant, #id,);
                    out.extend(self.value("on_actor_with", pre, pat, v));
                    continue;
                }
            };
            let events = self.events;
            let e = Ident::new("__e", Span::mixed_site());
            self.pattern_checks.borrow_mut().push(quote! {
                let _ = |#e: &#events| {
                    #[allow(unreachable_patterns)]
                    match #e {
                        #[allow(unused_variables)]
                        #pat => {}
                        _ => {}
                    }
                };
            });
            let mut kinds = Vec::new();
            self.kinds(pat, &mut kinds)?;
            let sc = self.event_scrutinee();
            for k in kinds {
                let p = Some((pat, !irrefutable(pat), &sc));
                out.extend(self.value("on_with", quote!(#k,), p, v));
            }
        }
        if let Some(v) = &b.always {
            out.extend(self.value("always_with", quote!(), None, v));
        }
        for (d, v) in &b.after {
            out.extend(self.value("after_with", Self::delay(d), None, v));
        }
        if let Some(v) = &b.on_done {
            out.extend(self.value("on_done_with", quote!(), None, v));
        }
        if let Some(v) = &b.on_error {
            out.extend(self.value("on_error_with", quote!(), None, v));
        }
        for inv in &b.invokes {
            out.extend(self.invoke(inv));
        }
        for (k, child) in &b.states {
            let s = LitStr::new(&k.unraw().to_string(), k.span());
            let inner = self.state(child)?;
            let var = Ident::new("__s", Span::mixed_site());
            out.extend(quote_spanned!(k.span()=> .state(#s, |#var| #var #inner)));
        }
        Ok(out)
    }
}

impl Gen<'_> {
    fn event_scrutinee(&self) -> TokenStream {
        let a = Ident::new("__a", Span::mixed_site());
        quote!(#a.event.event())
    }

    fn actor_scrutinee(accessor: &str) -> TokenStream {
        let a = Ident::new("__a", Span::mixed_site());
        let accessor = Ident::new(accessor, Span::call_site());
        quote!(#a.#accessor())
    }

    fn delay(d: &Delay) -> TokenStream {
        match d {
            Delay::Nanos(n, span) => {
                quote_spanned!(*span=> ::core::time::Duration::from_nanos(#n),)
            }
            Delay::Expr(e) => quote_spanned!(e.span()=> #e,),
            Delay::Named(name) => {
                let s = LitStr::new(&name.unraw().to_string(), name.span());
                quote_spanned!(name.span()=> #s,)
            }
        }
    }

    fn invoke(&self, inv: &Invoke) -> TokenStream {
        let mut out = TokenStream::new();
        if let Some(id) = &inv.id {
            out.extend(quote!(.id(#id)));
        }
        if let Some(key) = &inv.registry_key {
            out.extend(quote!(.registry_key(#key)));
        }
        for (method, accessor, h) in [
            ("on_done_with", "actor_output", &inv.on_done),
            ("on_error_with", "actor_error", &inv.on_error),
            ("on_snapshot_with", "actor_snapshot", &inv.on_snapshot),
        ] {
            match h {
                None => {}
                Some(Handlers::Value(v)) => out.extend(self.value(method, quote!(), None, v)),
                Some(Handlers::Arms(arms)) => {
                    let sc = Self::actor_scrutinee(accessor);
                    for (pat, v) in arms {
                        // `_` also takes a completion without output.
                        let p = (!matches!(pat, Pat::Wild(_))).then_some((pat, true, &sc));
                        out.extend(self.value(method, quote!(), p, v));
                    }
                }
            }
        }
        if let Some((d, v)) = &inv.timeout {
            out.extend(self.value("timeout_with", Self::delay(d), None, v));
        }
        let src = &inv.src;
        let i = Ident::new("__i", Span::mixed_site());
        quote_spanned!(src.span()=> .invoke(#src, |#i| #i #out))
    }
}

fn initial_span(i: &Initial) -> Span {
    match i {
        Initial::Key(k) | Initial::Object { key: k, .. } => k.span(),
        Initial::Func(f) => f.span(),
    }
}

/// Whether a pattern matches every value of its variant. The event's own
/// variant is already selected by its kind, so only what is nested below it
/// can refuse a value.
fn irrefutable(p: &Pat) -> bool {
    match p {
        Pat::Path(_) => true,
        Pat::Struct(s) => s.fields.iter().all(|f| matches_all(&f.pat)),
        Pat::TupleStruct(t) => t.elems.iter().all(matches_all),
        Pat::Paren(p) => irrefutable(&p.pat),
        Pat::Reference(r) => irrefutable(&r.pat),
        Pat::Or(o) => o.cases.iter().all(irrefutable),
        _ => matches_all(p),
    }
}

/// Whether a pattern below the event's variant matches every value. A nested
/// path, tuple-struct or struct pattern names one variant of a type that may
/// have others, such as `Ok(x)`, so it counts as refutable and the generated
/// `match` decides.
fn matches_all(p: &Pat) -> bool {
    match p {
        Pat::Wild(_) | Pat::Rest(_) => true,
        Pat::Ident(i) => i.subpat.is_none(),
        Pat::Tuple(t) => t.elems.iter().all(matches_all),
        Pat::Paren(p) => matches_all(&p.pat),
        Pat::Reference(r) => matches_all(&r.pat),
        Pat::Or(o) => o.cases.iter().any(matches_all),
        _ => false,
    }
}

fn screaming(key: &str) -> String {
    let mut out = String::new();
    let mut prev_lower = false;
    for c in key.chars() {
        if c.is_uppercase() && prev_lower {
            out.push('_');
        }
        prev_lower = c.is_lowercase() || c.is_ascii_digit();
        out.extend(c.to_uppercase());
    }
    out
}

fn snake(name: &str) -> String {
    screaming(name).to_lowercase()
}

fn expand(input: Input) -> syn::Result<TokenStream> {
    let Input {
        vis,
        name,
        types,
        krate,
        id,
        init,
        root,
    } = input;
    let mut nodes = Vec::new();
    flatten(&root, None, None, &id.value(), &mut nodes);
    let mut checker = Checker {
        nodes: &nodes,
        errors: None,
    };
    checker.check(0, name.span());
    if let Some(e) = checker.errors {
        return Err(e);
    }

    let ty = |key: &str, default: TokenStream| {
        types
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, t)| quote!(#t))
            .unwrap_or(default)
    };
    let context = ty("context", quote!());
    let events_ty = &types.iter().find(|(k, _)| k == "events").unwrap().1;
    let events = quote!(#events_ty);
    let effects = ty("effects", quote!(()));
    let emitted = ty("emitted", quote!(()));
    let input_ty = ty("input", quote!(()));
    let output = ty("output", quote!(()));
    let error = ty("error", quote!(::core::convert::Infallible));
    let children = ty("children", quote!(()));

    let g = Gen {
        krate: &krate,
        machine: &name,
        events: events_ty,
        pattern_checks: Default::default(),
    };
    let body = g.state(&root)?;
    let pattern_checks = g.pattern_checks.into_inner();
    let builder = match &init {
        Some(f) => quote!(#krate::Machine::<#name>::builder_with(#id, #f)),
        None => quote!(#krate::Machine::<#name>::builder(#id)),
    };

    // Typed handles: nested modules mirror the tree; StateIds are the
    // pre-order index, as the IR numbers states.
    fn handles(
        nodes: &[Node],
        s: usize,
        depth: usize,
        krate: &Path,
        machine: &Ident,
        checks: &mut Vec<TokenStream>,
    ) -> syn::Result<TokenStream> {
        let mut items = TokenStream::new();
        let mut consts: Vec<String> = Vec::new();
        let supers = (0..depth).map(|_| quote!(super::));
        let supers = quote!(#(#supers)*);
        for &c in &nodes[s].children {
            let n = &nodes[c];
            let key = n.keys.last().unwrap();
            let cname = screaming(&key.unraw().to_string());
            if consts.contains(&cname) {
                return Err(syn::Error::new(
                    key.span(),
                    format!(
                        "state handles collide: two children of this state are named `{cname}`"
                    ),
                ));
            }
            consts.push(cname.clone());
            let cident = Ident::new(&cname, key.span());
            let index = c as u32;
            let path = &n.id;
            let doc = format!(
                "The state `{}` (`#{path}`).",
                n.keys
                    .iter()
                    .map(|k| k.unraw().to_string())
                    .collect::<Vec<_>>()
                    .join(".")
            );
            items.extend(quote! {
                #[doc = #doc]
                pub const #cident: #krate::StateRef<#supers #machine> =
                    #krate::StateRef::new(#krate::ir::StateId(#index));
            });
            checks.push(quote!((#index, #path)));
            if !n.children.is_empty() {
                let m = format_ident!("{}", snake(&key.unraw().to_string()), span = key.span());
                let inner = handles(nodes, c, depth + 1, krate, machine, checks)?;
                let doc = format!("The children of `{}`.", key.unraw());
                items.extend(quote! {
                    #[doc = #doc]
                    pub mod #m { #inner }
                });
            }
        }
        Ok(items)
    }
    let mut checks = Vec::new();
    let states = handles(&nodes, 0, 2, &krate, &name, &mut checks)?;
    let module = format_ident!("{}", snake(&name.to_string()), span = name.span());
    let name_str = name.to_string();
    let doc_machine = format!("The `{}` machine. Generated by `machine!`.", id.value());
    let doc_module = format!("Typed state handles of [`{name_str}`]. Generated by `machine!`.");

    Ok(quote! {
        #[doc = #doc_machine]
        #[derive(
            ::core::clone::Clone,
            ::core::marker::Copy,
            ::core::fmt::Debug,
            ::core::cmp::PartialEq,
            ::core::cmp::Eq,
            ::core::hash::Hash,
        )]
        #vis struct #name;

        impl #krate::Types for #name {
            type Context = #context;
            type Event = #events;
            type Effect = #effects;
            type Emitted = #emitted;
            type Input = #input_ty;
            type Output = #output;
            type Error = #error;
            type Children = #children;
        }

        impl #name {
            /// The machine, built on first use and shared afterwards.
            ///
            /// # Panics
            ///
            /// If the definition is invalid in a way `machine!` cannot check
            /// at compile time; [`Self::build`] returns the error instead.
            #vis fn machine() -> &'static #krate::Machine<#name> {
                static MACHINE: #krate::__private::OnceBox<#krate::Machine<#name>> =
                    #krate::__private::OnceBox::new();
                MACHINE.get_or_init(|| {
                    #krate::__private::Box::new(match Self::build() {
                        ::core::result::Result::Ok(m) => m,
                        ::core::result::Result::Err(e) => #krate::__private::build_failed(#name_str, e),
                    })
                })
            }

            /// Build a new instance of the machine.
            #vis fn build() -> ::core::result::Result<#krate::Machine<#name>, #krate::ir::BuildError> {
                #(#pattern_checks)*
                let __s = #builder;
                let m = __s #body .build()?;
                let checks: &[(u32, &str)] = &[#(#checks),*];
                for &(id, path) in checks {
                    ::core::assert_eq!(
                        m.def().id_of(#krate::ir::StateId(id)), path,
                        "machine! numbered a state differently from the IR",
                    );
                }
                ::core::result::Result::Ok(m)
            }
        }

        #[doc = #doc_module]
        #vis mod #module {
            /// One constant per state; nested states are in modules named
            /// after their parent.
            pub mod states {
                #states
            }
        }
    })
}

pub fn machine(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    match syn::parse::<Input>(input).and_then(expand) {
        Ok(t) => t.into(),
        Err(e) => e.into_compile_error().into(),
    }
}
