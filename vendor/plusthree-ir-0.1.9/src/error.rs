//! Validation errors.

use alloc::string::String;
use core::fmt;

/// Why a machine definition was rejected, and where.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildError {
    /// The dotted key path of the offending state from the root, such as
    /// `"checkout.payment"`. Empty for the root.
    pub path: String,
    /// What is wrong.
    pub kind: ErrorKind,
}

/// The kinds of [`BuildError`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ErrorKind {
    /// Two children share a key.
    DuplicateKey(String),
    /// A key contains an unescaped `.`; escape it as `\.` or nest the states.
    KeyContainsDot(String),
    /// Two states share an id.
    DuplicateId(String),
    /// A compound state has no initial transition.
    MissingInitial,
    /// An atomic, final, history or choice state has children.
    ChildrenNotAllowed,
    /// An initial transition was given on a state that is not compound.
    InitialNotAllowed,
    /// An initial transition sets a guard, patch or `reenter`, which v6 does
    /// not allow there.
    InvalidInitial,
    /// An initial target is not a descendant of its state.
    InitialNotDescendant(String),
    /// A target does not resolve to a state.
    TargetNotFound(String),
    /// A root transition uses a sibling-relative target; prefix it with `.`.
    RelativeTargetFromRoot(String),
    /// A multi-target set is not a legal configuration: targets must be
    /// distinct, unrelated, and have a parallel state as their common ancestor.
    IllegalTargetSet,
    /// A history state has no default target.
    HistoryWithoutTarget,
    /// The root is a history state.
    HistoryAtRoot,
    /// A choice state declares something other than its choice function.
    ChoiceWithConfig,
    /// An event descriptor is empty. Use an eventless (`always`) transition.
    EmptyEventDescriptor,
    /// A state has `timeout` but no `onTimeout` transition.
    TimeoutWithoutOnTimeout,
    /// An invoke has `timeout` but no `onTimeout` transition.
    InvokeTimeoutWithoutOnTimeout,
    /// A transition function also declares static targets, `reenter` or a
    /// patch, which a function result replaces.
    FunctionWithStaticFields,
    /// A typed builder's wildcard trigger is not a wildcard descriptor
    /// (`"*"` or ending in `".*"`).
    NotAWildcard(String),
    /// An `after` transition names a delay that no state up to the root
    /// declares.
    UnknownDelay(String),
    /// The tree is deeper than 255 levels.
    TooDeep,
    /// The machine has more states, transitions, timers or invokes than fit
    /// in a `u32` id.
    TooLarge,
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.path.is_empty() {
            f.write_str("at the root: ")?;
        } else {
            write!(f, "at state `{}`: ", self.path)?;
        }
        self.kind.fmt(f)
    }
}

impl fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateKey(k) => write!(f, "duplicate child key `{k}`"),
            Self::KeyContainsDot(k) => {
                write!(
                    f,
                    "key `{k}` contains an unescaped `.`; nest the states or escape it as `\\.`"
                )
            }
            Self::DuplicateId(id) => write!(f, "duplicate state id `{id}`"),
            Self::MissingInitial => f.write_str("compound state has no initial state"),
            Self::ChildrenNotAllowed => {
                f.write_str("only compound and parallel states can have children")
            }
            Self::InitialNotAllowed => {
                f.write_str("only compound states have an initial transition")
            }
            Self::InvalidInitial => {
                f.write_str("an initial transition cannot have a guard, a patch or `reenter`")
            }
            Self::InitialNotDescendant(t) => {
                write!(f, "initial target `{t}` is not a descendant of this state")
            }
            Self::TargetNotFound(t) => write!(f, "target `{t}` does not exist"),
            Self::RelativeTargetFromRoot(t) => {
                write!(
                    f,
                    "target `{t}` is not valid from the root; did you mean `.{t}`?"
                )
            }
            Self::IllegalTargetSet => f.write_str("target set is not a legal configuration"),
            Self::HistoryWithoutTarget => f.write_str("history state has no default target"),
            Self::HistoryAtRoot => f.write_str("the root cannot be a history state"),
            Self::ChoiceWithConfig => f.write_str(
                "a choice state can only declare its choice function, an id, tags and meta",
            ),
            Self::EmptyEventDescriptor => {
                f.write_str("empty event descriptor; use an eventless (`always`) transition")
            }
            Self::TimeoutWithoutOnTimeout => {
                f.write_str("`timeout` without an `onTimeout` transition")
            }
            Self::InvokeTimeoutWithoutOnTimeout => {
                f.write_str("invoke `timeout` without an `onTimeout` transition")
            }
            Self::FunctionWithStaticFields => f.write_str(
                "a transition function cannot also declare targets, `reenter` or a patch",
            ),
            Self::NotAWildcard(d) => write!(
                f,
                "`{d}` is not a wildcard descriptor; expected `*` or a prefix ending in `.*`"
            ),
            Self::UnknownDelay(d) => write!(f, "no delay named `{d}` is declared"),
            Self::TooDeep => f.write_str("the state tree is deeper than 255 levels"),
            Self::TooLarge => f.write_str("the machine has too many states or transitions"),
        }
    }
}

impl core::error::Error for BuildError {}
