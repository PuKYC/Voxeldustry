//! Validation, flattening, desugaring and interning: [`StateConfig`] ->
//! [`MachineDef`].
//!
//! The rewriting of sugar into transitions follows v6 `formatTransitions`,
//! `getDelayedTransitions` and `formatChoiceTransitions`
//! (`packages/core/src/StateNode.ts`, `stateUtils.ts`).

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::config::{InvokeConfig, TransitionConfig};
use crate::def::{
    DEFAULT_ENTRY_LIMIT, DIRECT_LIMIT, InvokeDef, TimerDef, TimerKind, TransitionDef, Trigger, span,
};
use crate::event::{is_wildcard, js_len, matches_descriptor};
use crate::plan::Scratch;
use crate::{
    BUILTIN_EVENTS, Body, BuildError, Delay, ErrorKind, EventId, InvokeId, Kind, MachineDef,
    Semantics, StateConfig, StateId, StateSet, TagId, Targets, TimerId, TransitionId, TriggerKey,
    WildcardId,
};

impl MachineDef {
    /// Validate and flatten a machine. `root` is the root state; its
    /// [`id`](StateConfig::id) is the machine id.
    pub fn build(root: StateConfig) -> Result<MachineDef, BuildError> {
        let mut b = Builder::default();
        b.def.id = root.id.clone().unwrap_or_default().into();
        let mut paths = Vec::new();
        let mut configs = Vec::new();
        b.flatten(&root, "", StateId::ROOT, 0, &mut paths, &mut configs)?;
        b.finish_states();
        for (i, cfg) in configs.iter().enumerate() {
            b.transitions_of(StateId(i as u32), cfg)
                .map_err(|kind| BuildError {
                    path: paths[i].clone(),
                    kind,
                })?;
        }
        b.build_index();
        Ok(b.finish())
    }
}

/// An event descriptor: an interned event or a wildcard.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Desc {
    Exact(EventId),
    Wild(WildcardId),
}

/// The transitions of one state, grouped as v6's `transitions` map.
#[derive(Default)]
struct StateTransitions {
    always: Vec<TransitionId>,
    /// Descriptor groups in first-insertion order.
    groups: Vec<(Desc, Vec<TransitionId>)>,
}

impl StateTransitions {
    fn group(&mut self, desc: Desc) -> &mut Vec<TransitionId> {
        let i = match self.groups.iter().position(|g| g.0 == desc) {
            Some(i) => i,
            None => {
                self.groups.push((desc, Vec::new()));
                self.groups.len() - 1
            }
        };
        &mut self.groups[i].1
    }
}

struct Builder {
    def: MachineDef,
    per_state: Vec<StateTransitions>,
    tag_ids: BTreeMap<String, TagId>,
    wildcard_ids: BTreeMap<String, WildcardId>,
}

impl Default for Builder {
    fn default() -> Self {
        let mut def = MachineDef {
            id: Box::default(),
            semantics: Semantics::default(),
            parent: Vec::new(),
            depth: Vec::new(),
            kind: Vec::new(),
            subtree_end: Vec::new(),
            key: Vec::new(),
            state_id: Vec::new(),
            ids: BTreeMap::new(),
            children: Vec::new(),
            child_ids: Vec::new(),
            entry: Vec::new(),
            exit: Vec::new(),
            output: Vec::new(),
            meta: Vec::new(),
            tags: Vec::new(),
            tag_ids: Vec::new(),
            tag_names: Vec::new(),
            initial: Vec::new(),
            history_default: Vec::new(),
            atomic: StateSet::new(),
            histories: Vec::new(),
            on_error: StateSet::new(),
            transitions: Vec::new(),
            state_transitions: Vec::new(),
            target_pool: Vec::new(),
            always: Vec::new(),
            index: Vec::new(),
            index_keys: Vec::new(),
            wild_groups: Vec::new(),
            wild_group_list: Vec::new(),
            candidate_pool: Vec::new(),
            listeners: Vec::new(),
            direct: Vec::new(),
            wild_listeners: StateSet::new(),
            events: Vec::new(),
            event_ids: BTreeMap::new(),
            wildcards: Vec::new(),
            timers: Vec::new(),
            state_timers: Vec::new(),
            invokes: Vec::new(),
            state_invokes: Vec::new(),
            default_entry: Vec::new(),
        };
        for (i, name) in BUILTIN_EVENTS.iter().enumerate() {
            def.events.push((*name).into());
            def.event_ids.insert((*name).into(), EventId(i as u32));
        }
        Builder {
            def,
            per_state: Vec::new(),
            tag_ids: BTreeMap::new(),
            wildcard_ids: BTreeMap::new(),
        }
    }
}

/// `"{a}.{b}"`, without the formatting machinery.
fn join(a: &str, b: &str) -> String {
    let mut s = String::with_capacity(a.len() + 1 + b.len());
    s.push_str(a);
    s.push('.');
    s.push_str(b);
    s
}

/// v6 `hasUnescapedDot`.
fn has_unescaped_dot(key: &str) -> bool {
    let mut chars = key.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                chars.next();
            }
            '.' => return true,
            _ => {}
        }
    }
    false
}

/// v6 `toStatePath`: split on unescaped dots. An escaped dot stays `\.` in
/// its segment; other escapes drop the backslash.
fn to_state_path(path: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seg = String::new();
    let mut chars = path.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('.') => seg.push_str("\\."),
                Some(n) => seg.push(n),
                None => {}
            },
            '.' => out.push(core::mem::take(&mut seg)),
            c => seg.push(c),
        }
    }
    out.push(seg);
    out
}

/// The child of `s` with key `key`, history states included.
fn child_by_key(def: &MachineDef, s: StateId, key: &str) -> Option<StateId> {
    let end = def.subtree_end(s);
    let mut c = StateId(s.0 + 1);
    while c < end {
        if def.key(c) == key {
            return Some(c);
        }
        c = def.subtree_end(c);
    }
    None
}

fn by_id(def: &MachineDef, target: &str) -> Result<StateId, ErrorKind> {
    def.state_by_id(&target[1..])
        .ok_or_else(|| ErrorKind::TargetNotFound(target.to_string()))
}

/// v6 `getStateNodeByPath`.
fn by_path(def: &MachineDef, from: StateId, path: &str) -> Result<StateId, ErrorKind> {
    if path.starts_with('#') {
        return by_id(def, path);
    }
    if !path.contains(['.', '\\']) {
        // One plain key, the common case.
        if path.is_empty() {
            return Ok(from);
        }
        return child_by_key(def, from, path)
            .ok_or_else(|| ErrorKind::TargetNotFound(path.to_string()));
    }
    let mut s = from;
    for key in to_state_path(path) {
        if key.is_empty() {
            break;
        }
        s = child_by_key(def, s, &key)
            .ok_or_else(|| ErrorKind::TargetNotFound(path.to_string()))?;
    }
    Ok(s)
}

/// v6 `resolveTarget` for one string target of a transition on `source`.
pub(crate) fn resolve_target(
    def: &MachineDef,
    source: StateId,
    target: &str,
) -> Result<StateId, ErrorKind> {
    if target.starts_with('#') {
        return by_id(def, target);
    }
    if let Some(rest) = target.strip_prefix('.') {
        // `key + target` resolved from the parent is `rest` resolved from
        // the source.
        return by_path(def, source, rest);
    }
    match def.parent(source) {
        Some(p) => by_path(def, p, target),
        None => Err(ErrorKind::RelativeTargetFromRoot(target.to_string())),
    }
}

impl Builder {
    /// Pass 1: number states in pre-order and fill the state tables.
    fn flatten<'a>(
        &mut self,
        cfg: &'a StateConfig,
        key: &str,
        parent: StateId,
        depth: usize,
        paths: &mut Vec<String>,
        configs: &mut Vec<&'a StateConfig>,
    ) -> Result<(), BuildError> {
        let def = &mut self.def;
        let s = StateId(
            u32::try_from(def.kind.len())
                .ok()
                .filter(|&n| n < u32::MAX)
                .ok_or(BuildError {
                    path: String::new(),
                    kind: ErrorKind::TooLarge,
                })?,
        );
        let path = if s == StateId::ROOT {
            String::new()
        } else if paths[parent.index()].is_empty() {
            key.to_string()
        } else {
            join(&paths[parent.index()], key)
        };
        let err = |kind| BuildError {
            path: path.clone(),
            kind,
        };
        let err = &err;
        if depth > u8::MAX as usize {
            return Err(err(ErrorKind::TooDeep));
        }
        if s != StateId::ROOT && has_unescaped_dot(key) {
            return Err(err(ErrorKind::KeyContainsDot(key.to_string())));
        }
        validate_state(cfg, s == StateId::ROOT).map_err(err)?;

        let id: Box<str> = if s == StateId::ROOT {
            def.id.clone()
        } else if let Some(id) = &cfg.id {
            id.as_str().into()
        } else if def.id.is_empty() {
            path.as_str().into()
        } else {
            join(&def.id, &path).into()
        };
        if def.ids.insert(id.clone(), s).is_some() {
            return Err(err(ErrorKind::DuplicateId(id.into())));
        }
        def.parent.push(parent);
        def.depth.push(depth as u8);
        def.kind.push(cfg.kind);
        def.subtree_end.push(s);
        def.key.push(key.into());
        def.state_id.push(id);
        def.entry.push(cfg.entry);
        def.exit.push(cfg.exit);
        let has_output = cfg.kind == Kind::Final || s == StateId::ROOT;
        def.output.push(cfg.output.filter(|_| has_output));
        def.meta.push(cfg.meta);
        let start = def.tag_ids.len() as u32;
        for tag in &cfg.tags {
            let next = TagId(def.tag_names.len() as u32);
            let t = *self.tag_ids.entry(tag.clone()).or_insert_with(|| {
                def.tag_names.push(tag.as_str().into());
                next
            });
            def.tag_ids.push(t);
        }
        def.tags.push((start, def.tag_ids.len() as u32));
        // Duplicate child keys: sort once, and find the first duplicate in
        // written order only when there is one.
        let mut keys: Vec<&str> = cfg.states.iter().map(|(k, _)| k.as_str()).collect();
        keys.sort_unstable();
        let dup = if keys.windows(2).any(|w| w[0] == w[1]) {
            (0..cfg.states.len())
                .find(|&i| cfg.states[..i].iter().any(|(k, _)| *k == cfg.states[i].0))
        } else {
            None
        };
        drop(keys);
        let dup_err = dup.map(|i| err(ErrorKind::DuplicateKey(cfg.states[i].0.clone())));
        paths.push(path);
        configs.push(cfg);

        for (i, (k, child)) in cfg.states.iter().enumerate() {
            if dup == Some(i) {
                return Err(dup_err.expect("set with dup"));
            }
            self.flatten(child, k, s, depth + 1, paths, configs)?;
        }
        self.def.subtree_end[s.index()] = StateId(self.def.kind.len() as u32);
        Ok(())
    }

    /// Derived state tables: children, atomic set, history list.
    fn finish_states(&mut self) {
        let def = &mut self.def;
        let n = def.kind.len();
        def.atomic = StateSet::with_capacity(n);
        for i in 0..n {
            let s = StateId(i as u32);
            let start = def.child_ids.len() as u32;
            let end = def.subtree_end(s);
            let mut c = StateId(s.0 + 1);
            while c < end {
                if !def.is_history(c) {
                    def.child_ids.push(c);
                }
                c = def.subtree_end(c);
            }
            def.children.push((start, def.child_ids.len() as u32));
            if def.is_atomic(s) {
                def.atomic.insert(s);
            }
            if def.is_history(s) {
                def.histories.push(s);
            }
        }
        def.initial = alloc::vec![None; n];
        def.history_default = alloc::vec![None; n];
    }

    fn intern_event(&mut self, name: &str) -> EventId {
        let next = EventId(self.def.events.len() as u32);
        if let Some(&e) = self.def.event_ids.get(name) {
            return e;
        }
        self.def.events.push(name.into());
        self.def.event_ids.insert(name.into(), next);
        next
    }

    fn desc(&mut self, descriptor: &str) -> Result<Desc, ErrorKind> {
        if descriptor.is_empty() {
            return Err(ErrorKind::EmptyEventDescriptor);
        }
        if !is_wildcard(descriptor) {
            return Ok(Desc::Exact(self.intern_event(descriptor)));
        }
        let next = WildcardId(self.def.wildcards.len() as u32);
        let w = *self
            .wildcard_ids
            .entry(descriptor.to_string())
            .or_insert(next);
        if w == next {
            self.def.wildcards.push(descriptor.into());
        }
        Ok(Desc::Wild(w))
    }

    fn push_targets(&mut self, targets: &[StateId]) -> Targets {
        let start = self.def.target_pool.len() as u32;
        self.def.target_pool.extend_from_slice(targets);
        Targets {
            start,
            len: targets.len() as u32,
        }
    }

    /// Format one transition (v6 `formatTransition`) and append it.
    fn push(
        &mut self,
        source: StateId,
        trigger: Trigger,
        tc: &TransitionConfig,
        cancel_timer: Option<TimerId>,
    ) -> Result<TransitionId, ErrorKind> {
        let body = match tc.func {
            Some(f) => {
                if !tc.targets.is_empty() || tc.reenter || tc.patch.is_some() {
                    return Err(ErrorKind::FunctionWithStaticFields);
                }
                Body::Function(f)
            }
            None => {
                let targets = tc
                    .targets
                    .iter()
                    .map(|t| resolve_target(&self.def, source, t))
                    .collect::<Result<Vec<_>, _>>()?;
                self.check_target_set(&targets)?;
                Body::Static {
                    targets: self.push_targets(&targets),
                    reenter: tc.reenter,
                    patch: tc.patch,
                }
            }
        };
        Ok(self.push_def(TransitionDef {
            source,
            trigger,
            guard: tc.guard,
            body,
            input: tc.input,
            meta: tc.meta,
            cancel_timer,
            plan: None,
        }))
    }

    fn push_def(&mut self, t: TransitionDef) -> TransitionId {
        self.def.transitions.push(t);
        TransitionId(self.def.transitions.len() as u32 - 1)
    }

    /// v6 `assertLegalTargetSet`: every pair is distinct, unrelated, and has a
    /// parallel least common ancestor.
    fn check_target_set(&self, targets: &[StateId]) -> Result<(), ErrorKind> {
        let def = &self.def;
        for (i, &a) in targets.iter().enumerate() {
            for &b in &targets[i + 1..] {
                let (lo, hi) = (a.min(b), a.max(b));
                // Inclusive LCA: the deepest ancestor-or-self of `lo` containing `hi`.
                let mut lca = lo;
                while hi >= def.subtree_end(lca) {
                    lca = def.parent(lca).expect("the root contains every state");
                }
                if a == b || lca == lo || def.kind(lca) != Kind::Parallel {
                    return Err(ErrorKind::IllegalTargetSet);
                }
            }
        }
        Ok(())
    }

    /// Pass 2: format the transitions, timers and invokes of state `s`.
    fn transitions_of(&mut self, s: StateId, cfg: &StateConfig) -> Result<(), ErrorKind> {
        let first = self.def.transitions.len() as u32;
        let mut st = StateTransitions::default();

        if let Some(ic) = &cfg.initial {
            let targets = ic
                .targets
                .iter()
                .map(|t| {
                    let target = if t.starts_with('#') {
                        by_id(&self.def, t)?
                    } else {
                        child_by_key(&self.def, s, t)
                            .ok_or_else(|| ErrorKind::TargetNotFound(t.clone()))?
                    };
                    if !self.def.is_descendant(target, s) {
                        return Err(ErrorKind::InitialNotDescendant(t.clone()));
                    }
                    Ok(target)
                })
                .collect::<Result<Vec<_>, _>>()?;
            if ic.func.is_none() && targets.is_empty() {
                return Err(ErrorKind::MissingInitial);
            }
            self.check_target_set(&targets)?;
            let body = match ic.func {
                Some(f) if targets.is_empty() => Body::Function(f),
                Some(_) => return Err(ErrorKind::FunctionWithStaticFields),
                None => Body::Static {
                    targets: self.push_targets(&targets),
                    reenter: false,
                    patch: None,
                },
            };
            let t = self.push_def(TransitionDef {
                source: s,
                trigger: Trigger::Initial,
                guard: None,
                body,
                input: ic.input,
                meta: ic.meta,
                cancel_timer: None,
                plan: None,
            });
            self.def.initial[s.index()] = Some(t);
        }

        if matches!(cfg.kind, Kind::History(_)) {
            let parent = self
                .def
                .parent(s)
                .expect("validated: history is not the root");
            let targets = cfg
                .history_target
                .iter()
                .map(|t| by_path(&self.def, parent, t))
                .collect::<Result<Vec<_>, _>>()?;
            self.check_target_set(&targets)?;
            let targets = self.push_targets(&targets);
            let t = self.push_def(TransitionDef {
                source: s,
                trigger: Trigger::HistoryDefault,
                guard: None,
                body: Body::Static {
                    targets,
                    reenter: false,
                    patch: None,
                },
                input: None,
                meta: None,
                cancel_timer: None,
                plan: None,
            });
            self.def.history_default[s.index()] = Some(t);
        }

        // Eventless transitions; a choice state's function is its only one.
        if let Some(choice) = cfg.choice {
            let t = self.push(s, Trigger::Always, &TransitionConfig::func(choice), None)?;
            st.always.push(t);
        }
        for tc in &cfg.always {
            let t = self.push(s, Trigger::Always, tc, None)?;
            st.always.push(t);
        }

        // `on`.
        for (descriptor, tc) in &cfg.on {
            let desc = self.desc(descriptor)?;
            let trigger = match desc {
                Desc::Exact(e) => Trigger::Event(TriggerKey::event(e)),
                Desc::Wild(w) => Trigger::Wildcard(w),
            };
            let t = self.push(s, trigger, tc, None)?;
            st.group(desc).push(t);
        }

        // `onDone`: `xstate.done.state` matching this state's id.
        for tc in &cfg.on_done {
            let key = TriggerKey::with_arg(EventId::DONE_STATE, s.0);
            let t = self.push(s, Trigger::Event(key), tc, None)?;
            st.group(Desc::Exact(EventId::DONE_STATE)).push(t);
        }

        // `onError`: `xstate.error.*`. v6 sets (replaces) this group.
        if !cfg.on_error.is_empty() {
            self.def.on_error.insert(s);
            let desc = self.desc("xstate.error.*")?;
            let Desc::Wild(w) = desc else { unreachable!() };
            st.group(desc).clear();
            for tc in &cfg.on_error {
                let t = self.push(s, Trigger::Wildcard(w), tc, None)?;
                st.group(desc).push(t);
            }
        }

        // Invokes, then their timers and the state's timers.
        let invoke_start = self.def.invokes.len() as u32;
        for (i, inv) in cfg.invokes.iter().enumerate() {
            let id = InvokeId(self.def.invokes.len() as u32);
            let actor_id = match &inv.id {
                Some(id) => id.as_str().into(),
                None => format!("{}:{i}", self.def.id_of(s)).into(),
            };
            self.def.invokes.push(InvokeDef {
                id,
                state: s,
                actor_id,
                src: inv.src,
                input: inv.input,
                registry_key: inv.registry_key.as_deref().map(Into::into),
                timeout: None,
                sync_snapshot: !inv.on_snapshot.is_empty(),
            });
        }
        let invoke_ids = (invoke_start..self.def.invokes.len() as u32).map(InvokeId);

        // Timers in v6 `getDelayedTransitions` order: `after` entries, the
        // state timeout, then invoke timeouts.
        let timer_start = self.def.timers.len() as u32;
        let mut delayed: Vec<(TimerId, TriggerKey, &[TransitionConfig])> = Vec::new();
        for (delay, ts) in &cfg.after {
            let id = TimerId(self.def.timers.len() as u32);
            let event = TriggerKey::with_arg(EventId::AFTER, id.0);
            self.push_timer(id, s, TimerKind::After, *delay, event);
            delayed.push((id, event, ts));
        }
        if let Some(delay) = cfg.timeout {
            if cfg.on_timeout.is_empty() {
                return Err(ErrorKind::TimeoutWithoutOnTimeout);
            }
            let id = TimerId(self.def.timers.len() as u32);
            let event = TriggerKey::with_arg(EventId::TIMEOUT_STATE, id.0);
            self.push_timer(id, s, TimerKind::State, delay, event);
            delayed.push((id, event, &cfg.on_timeout));
        }
        for (inv, iid) in cfg.invokes.iter().zip(invoke_ids.clone()) {
            if let Some(delay) = inv.timeout {
                if inv.on_timeout.is_empty() {
                    return Err(ErrorKind::InvokeTimeoutWithoutOnTimeout);
                }
                let id = TimerId(self.def.timers.len() as u32);
                let event = TriggerKey::with_arg(EventId::TIMEOUT_ACTOR, iid.0);
                self.push_timer(id, s, TimerKind::Invoke(iid), delay, event);
                self.def.invokes[iid.index()].timeout = Some(id);
                delayed.push((id, event, &inv.on_timeout));
            }
        }

        // Invoke completion groups.
        for (inv, iid) in cfg.invokes.iter().zip(invoke_ids) {
            self.invoke_transitions(s, inv, iid, &mut st)?;
        }

        // Delayed transitions join their event's group.
        for (_, event, ts) in delayed {
            for tc in ts {
                let t = self.push(s, Trigger::Event(event), tc, None)?;
                st.group(Desc::Exact(event.event)).push(t);
            }
        }

        let def = &mut self.def;
        def.state_transitions
            .push((first, def.transitions.len() as u32));
        def.state_timers
            .push((timer_start, def.timers.len() as u32));
        def.state_invokes
            .push((invoke_start, def.invokes.len() as u32));
        self.per_state.push(st);
        Ok(())
    }

    fn push_timer(
        &mut self,
        id: TimerId,
        state: StateId,
        kind: TimerKind,
        delay: Delay,
        event: TriggerKey,
    ) {
        self.def.timers.push(TimerDef {
            id,
            state,
            kind,
            delay,
            event,
        });
    }

    /// v6 `formatTransitions` for one invoke: `onDone`, the timeout-cancelling
    /// transition, `onError` and `onSnapshot`.
    fn invoke_transitions(
        &mut self,
        s: StateId,
        inv: &InvokeConfig,
        iid: InvokeId,
        st: &mut StateTransitions,
    ) -> Result<(), ErrorKind> {
        let timeout = self.def.invokes[iid.index()].timeout;
        let done = Trigger::Event(TriggerKey::with_arg(EventId::DONE_ACTOR, iid.0));
        for tc in &inv.on_done {
            let t = self.push(s, done, tc, timeout)?;
            st.group(Desc::Exact(EventId::DONE_ACTOR)).push(t);
        }
        if timeout.is_some() {
            // v6 `createCancelInvokeTimeoutTransition`: a targetless
            // transition that only cancels the timeout.
            let t = self.push(s, done, &TransitionConfig::targetless(), timeout)?;
            st.group(Desc::Exact(EventId::DONE_ACTOR)).push(t);
        }
        let error = Trigger::Event(TriggerKey::with_arg(EventId::ERROR_ACTOR, iid.0));
        for tc in &inv.on_error {
            let t = self.push(s, error, tc, timeout)?;
            st.group(Desc::Exact(EventId::ERROR_ACTOR)).push(t);
        }
        let snapshot = Trigger::Event(TriggerKey::with_arg(EventId::SNAPSHOT_ACTOR, iid.0));
        for tc in &inv.on_snapshot {
            let t = self.push(s, snapshot, tc, None)?;
            st.group(Desc::Exact(EventId::SNAPSHOT_ACTOR)).push(t);
        }
        Ok(())
    }

    fn push_pool(&mut self, ids: impl IntoIterator<Item = TransitionId>) -> (u32, u32) {
        let start = self.def.candidate_pool.len() as u32;
        self.def.candidate_pool.extend(ids);
        (start, self.def.candidate_pool.len() as u32)
    }

    /// The per-state candidate index in v6 `getCandidates` order, with
    /// wildcards folded into every interned event they match.
    fn build_index(&mut self) {
        let per_state = core::mem::take(&mut self.per_state);
        let n_events = self.def.events.len() as u32;
        for (i, st) in per_state.iter().enumerate() {
            let s = StateId(i as u32);
            let always = self.push_pool(st.always.iter().copied());
            self.def.always.push(always);

            let keys_start = self.def.index_keys.len() as u32;
            let wild_start = self.def.wild_group_list.len() as u32;
            // Final states are inert: no event candidates.
            if self.def.kind(s) != Kind::Final {
                let mut wild: Vec<(WildcardId, &[TransitionId])> = st
                    .groups
                    .iter()
                    .filter_map(|(d, ts)| match d {
                        Desc::Wild(w) => Some((*w, ts.as_slice())),
                        Desc::Exact(_) => None,
                    })
                    .collect();
                // Longest first; the sort is stable, so ties keep insertion order.
                wild.sort_by_key(|(w, _)| core::cmp::Reverse(js_len(self.def.wildcard(*w))));
                for &(w, ts) in &wild {
                    let r = self.push_pool(ts.iter().copied());
                    self.def.wild_group_list.push((w, r));
                }
                let exact_events: Vec<EventId> = if wild.is_empty() {
                    let mut es: Vec<EventId> = st
                        .groups
                        .iter()
                        .filter_map(|(d, _)| match d {
                            Desc::Exact(e) => Some(*e),
                            Desc::Wild(_) => None,
                        })
                        .collect();
                    es.sort();
                    es
                } else {
                    (0..n_events).map(EventId).collect()
                };
                for e in exact_events {
                    self.index_event(st, &wild, e);
                }
            }
            let def = &mut self.def;
            def.index.push((keys_start, def.index_keys.len() as u32));
            def.wild_groups
                .push((wild_start, def.wild_group_list.len() as u32));
        }
    }

    fn index_event(
        &mut self,
        st: &StateTransitions,
        wild: &[(WildcardId, &[TransitionId])],
        e: EventId,
    ) {
        let name = self.def.event_name(e);
        let wild_ids: Vec<TransitionId> = wild
            .iter()
            .filter(|(w, _)| matches_descriptor(name, self.def.wildcard(*w)))
            .flat_map(|(_, ts)| ts.iter().copied())
            .collect();
        let exact: &[TransitionId] = st
            .groups
            .iter()
            .find(|(d, _)| *d == Desc::Exact(e))
            .map_or(&[], |(_, ts)| ts);
        let arg_of = |def: &MachineDef, t: TransitionId| match def.transition(t).trigger {
            Trigger::Event(k) => k.arg,
            _ => TriggerKey::ANY,
        };
        let mut args: Vec<u32> = exact
            .iter()
            .map(|&t| arg_of(&self.def, t))
            .filter(|&a| a != TriggerKey::ANY)
            .collect();
        args.sort();
        args.dedup();
        args.push(TriggerKey::ANY);
        for a in args {
            let list: Vec<TransitionId> = exact
                .iter()
                .copied()
                .filter(|&t| {
                    let ta = arg_of(&self.def, t);
                    ta == TriggerKey::ANY || ta == a
                })
                .chain(wild_ids.iter().copied())
                .collect();
            if !list.is_empty() {
                let r = self.push_pool(list);
                self.def.index_keys.push((TriggerKey::with_arg(e, a), r));
            }
        }
    }

    /// Default-entry table and static plans.
    fn finish(mut self) -> MachineDef {
        let n = self.def.state_count();
        let mut scratch = Scratch::new(&self.def);
        if n <= DEFAULT_ENTRY_LIMIT {
            self.def.default_entry = alloc::vec![None; n];
            let mut stack = Vec::new();
            // Deepest first, so each expansion reuses its descendants'.
            for i in (0..n).rev() {
                let de = self
                    .def
                    .compute_default_entry(StateId(i as u32), &mut stack);
                self.def.default_entry[i] = de;
            }
            let def = &mut self.def;
            def.listeners = alloc::vec![StateSet::with_capacity(n); def.events.len()];
            def.wild_listeners = StateSet::with_capacity(n);
            let events = def.events.len();
            if n * events <= DIRECT_LIMIT {
                def.direct = alloc::vec![(0, 0); n * events];
            }
            for i in 0..n {
                let s = StateId(i as u32);
                for &(k, r) in span(&def.index_keys, def.index[i]) {
                    def.listeners[k.event.0 as usize].insert(s);
                    if k.arg == TriggerKey::ANY && !def.direct.is_empty() {
                        def.direct[i * events + k.event.0 as usize] = r;
                    }
                }
                if def.wild_groups[i].0 < def.wild_groups[i].1 {
                    def.wild_listeners.insert(s);
                }
            }
        }
        for i in 0..self.def.transitions.len() {
            let t = &self.def.transitions[i];
            let plan = match (t.trigger, t.body) {
                (Trigger::Initial | Trigger::HistoryDefault, _) | (_, Body::Function(_)) => None,
                (
                    _,
                    Body::Static {
                        targets, reenter, ..
                    },
                ) => {
                    let targets = self.def.targets(targets).to_vec();
                    self.def
                        .compute_plan(t.source, &targets, reenter, &mut scratch)
                }
            };
            self.def.transitions[i].plan = plan;
        }
        self.def
    }
}

/// Structural checks that need only the state's own config.
fn validate_state(cfg: &StateConfig, is_root: bool) -> Result<(), ErrorKind> {
    match cfg.kind {
        Kind::Compound => {
            if cfg.initial.is_none() {
                return Err(ErrorKind::MissingInitial);
            }
        }
        Kind::Parallel => {}
        Kind::Atomic | Kind::Final | Kind::History(_) | Kind::Choice => {
            if !cfg.states.is_empty() {
                return Err(ErrorKind::ChildrenNotAllowed);
            }
        }
    }
    if cfg.kind != Kind::Compound && cfg.initial.is_some() {
        return Err(ErrorKind::InitialNotAllowed);
    }
    if let Some(ic) = &cfg.initial
        && (ic.guard.is_some() || ic.patch.is_some() || ic.reenter)
    {
        return Err(ErrorKind::InvalidInitial);
    }
    if let Kind::History(_) = cfg.kind {
        if is_root {
            return Err(ErrorKind::HistoryAtRoot);
        }
        if cfg.history_target.is_empty() || cfg.history_target.iter().any(|t| t.trim().is_empty()) {
            return Err(ErrorKind::HistoryWithoutTarget);
        }
    }
    if cfg.kind == Kind::Choice
        && (!cfg.invokes.is_empty()
            || !cfg.after.is_empty()
            || !cfg.on.is_empty()
            || cfg.entry.is_some()
            || cfg.exit.is_some()
            || !cfg.always.is_empty()
            || !cfg.on_done.is_empty()
            || cfg.timeout.is_some()
            || !cfg.on_timeout.is_empty()
            || cfg.output.is_some())
    {
        return Err(ErrorKind::ChoiceWithConfig);
    }
    Ok(())
}
