//! 纯逻辑模拟求值与运行时装配。

pub mod eval;
pub mod runtime;

pub use eval::precompiled::{
    install_with_eval_policy, EvalPolicy, PrecompiledRule, RuleBackend, RuleBackendProvider,
    RuleKernel,
};
#[cfg(any(test, feature = "validation"))]
pub use runtime::{column_commits, column_writes};
pub use runtime::{
    install, jit_rule_count, pause, prepare_backend, requests, resume, state, Budget,
    HostRequestOutput, HostRequestRecord, InstallError, RuleTrace, RuleTraceAction,
    RuleTraceCommand, RuleTraceConflict, RuleTraceRecord, RuntimeFault, RuntimeSet, RuntimeStage,
    SimulationState, SimulationTrace, TraceAction, TraceCommand, TraceConflict, TraceRecord,
    DEFAULT_MAX_COMMANDS, DEFAULT_MAX_EVALUATIONS, DEFAULT_MAX_SUBJECTS, DEFAULT_TRACE_CAPACITY,
    MAX_TRACE_RECORDS,
};
