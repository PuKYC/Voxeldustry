//! 通用规则引擎：类型化定义、编译、稳定分组与触发器。
//! 具体内容 schema、死亡/生存校验、规范化编解码由宿主提供。
mod compiler;
mod diagnostic;
mod trigger;
pub use compiler::{planner_calls_on_current_thread, Compiled, Definition};
pub use diagnostic::{
    split_code_prefix, BuildDiagnostic, BuildErrors, DiagnosticCode, DiagnosticLocation,
};
pub use trigger::{advance, Active, Comparison, Trigger};

pub const MAX_RULES: usize = 4096;
pub const MAX_ACTIONS: usize = 8;
pub const MAX_WATCHERS: usize = 512;
pub const MAX_TICKS: u32 = 3_600_000;

/// 在本程序的 `rules()` 中的下标，按完整名字升序分配，包含禁用项。
pub type RuleId = usize;

/// 规则装配错误，内部始终携带结构化诊断集合。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    errors: BuildErrors,
}

impl Error {
    pub(crate) fn from_diagnostic(diagnostic: BuildDiagnostic) -> Self {
        Self {
            errors: BuildErrors::from_diagnostic(diagnostic),
        }
    }

    /// 全部结构化诊断，已按稳定顺序排列。
    pub fn diagnostics(&self) -> &[BuildDiagnostic] {
        self.errors.diagnostics()
    }

    /// 首个诊断的稳定码（R001–R010 等）。
    pub fn code(&self) -> &'static str {
        self.errors.code()
    }

    pub fn into_errors(self) -> BuildErrors {
        self.errors
    }
}

impl From<BuildErrors> for Error {
    fn from(errors: BuildErrors) -> Self {
        Self { errors }
    }
}

impl From<BuildDiagnostic> for Error {
    fn from(diagnostic: BuildDiagnostic) -> Self {
        Self::from_diagnostic(diagnostic)
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.errors.fmt(f)
    }
}

impl std::error::Error for Error {}
