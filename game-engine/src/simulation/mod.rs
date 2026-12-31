//! 纯逻辑模拟求值与运行时装配。

pub(crate) mod eval;
pub mod runtime;

pub use eval::precompiled::{PrecompiledRule, RuleBackend, RuleBackendProvider, RuleKernel};
pub use eval::{EvalError, FieldKey, HostRequestIntent, WriteIntent};
pub use runtime::{
    column_commits, column_writes, install, jit_rule_count, pause, prepare_backend, requests,
    resume, state, Budget, HostRequestOutput, HostRequestRecord, InstallError, RuleTrace,
    RuleTraceAction, RuleTraceCommand, RuleTraceConflict, RuleTraceRecord, RuntimeFault,
    RuntimeSet, RuntimeStage, SimulationState, SimulationTrace, TraceAction, TraceCommand,
    TraceConflict, TraceRecord, DEFAULT_MAX_COMMANDS, DEFAULT_MAX_EVALUATIONS,
    DEFAULT_MAX_SUBJECTS, DEFAULT_TRACE_CAPACITY, MAX_TRACE_RECORDS,
};
