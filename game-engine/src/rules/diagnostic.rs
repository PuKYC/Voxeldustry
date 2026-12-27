//! 规则装配的结构化诊断。
//!
//! 诊断只携带包相对路径与 JSON pointer，不包含宿主绝对路径。集合始终按
//! 包解析序、相对路径、JSON pointer、诊断码和消息排序，保证跨平台稳定。

use std::collections::BTreeMap;
use std::fmt;

/// 稳定的规则诊断码（R001–R010）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DiagnosticCode {
    UnknownFact,
    InvalidRange,
    BadPhase,
    OverrideConflict,
    MissingBinding,
    ReservedOp,
    Budget,
    PlanCycle,
    PlanInvalid,
    PlanMismatch,
}

impl DiagnosticCode {
    pub const ALL: [Self; 10] = [
        Self::UnknownFact,
        Self::InvalidRange,
        Self::BadPhase,
        Self::OverrideConflict,
        Self::MissingBinding,
        Self::ReservedOp,
        Self::Budget,
        Self::PlanCycle,
        Self::PlanInvalid,
        Self::PlanMismatch,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UnknownFact => "R001_UNKNOWN_FACT",
            Self::InvalidRange => "R002_INVALID_RANGE",
            Self::BadPhase => "R003_BAD_PHASE",
            Self::OverrideConflict => "R004_OVERRIDE_CONFLICT",
            Self::MissingBinding => "R005_MISSING_BINDING",
            Self::ReservedOp => "R006_RESERVED_OP",
            Self::Budget => "R007_BUDGET",
            Self::PlanCycle => "R008_PLAN_CYCLE",
            Self::PlanInvalid => "R009_PLAN_INVALID",
            Self::PlanMismatch => "R010_PLAN_MISMATCH",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|candidate| candidate.as_str() == code)
    }
}

impl fmt::Display for DiagnosticCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 将历史字符串消息里的 `R00x_NAME ...` 前缀拆成诊断码与正文。
pub fn split_code_prefix(message: &str) -> Option<(DiagnosticCode, &str)> {
    for code in DiagnosticCode::ALL {
        let name = code.as_str();
        if let Some(rest) = message.strip_prefix(name) {
            if rest.chars().next().is_none_or(|c| c.is_whitespace()) {
                return Some((code, rest.trim_start()));
            }
        }
    }
    None
}

/// 规则源位置。路径均为包内相对路径。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DiagnosticLocation {
    pub package: String,
    pub file: String,
    pub pointer: String,
    pub line: Option<u32>,
    /// 包解析序（内嵌 core 为 0，其余按装配拓扑序递增）。只用于排序。
    pub package_order: u32,
}

impl DiagnosticLocation {
    pub fn new(
        package: impl Into<String>,
        file: impl Into<String>,
        pointer: impl Into<String>,
    ) -> Self {
        Self {
            package: package.into(),
            file: file.into(),
            pointer: normalize_pointer(&pointer.into()),
            line: None,
            package_order: 0,
        }
    }

    pub fn with_line(mut self, line: u32) -> Self {
        self.line = Some(line);
        self
    }

    pub fn with_package_order(mut self, package_order: u32) -> Self {
        self.package_order = package_order;
        self
    }

    pub fn with_pointer(&self, pointer: impl Into<String>) -> Self {
        let mut location = self.clone();
        location.pointer = normalize_pointer(&pointer.into());
        location
    }

    pub fn source(&self) -> String {
        if self.package.is_empty() {
            self.file.clone()
        } else if self.file.is_empty() {
            self.package.clone()
        } else {
            format!("{}/{}", self.package, self.file)
        }
    }

    pub fn display_path(&self) -> String {
        let source = self.source();
        let pointer = if self.pointer.is_empty() {
            "/"
        } else {
            self.pointer.as_str()
        };
        if source.is_empty() {
            pointer.to_string()
        } else {
            format!("{source}:{pointer}")
        }
    }
}

impl fmt::Display for DiagnosticLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display_path())?;
        if let Some(line) = self.line {
            write!(f, " (line {line})")?;
        }
        Ok(())
    }
}

fn normalize_pointer(pointer: &str) -> String {
    if pointer.is_empty() || pointer == "/" {
        String::new()
    } else if pointer.starts_with('/') {
        pointer.to_string()
    } else {
        format!("/{pointer}")
    }
}

/// 一条结构化构建/规则诊断。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildDiagnostic {
    pub code: DiagnosticCode,
    pub message: String,
    pub location: Option<DiagnosticLocation>,
    pub rule: Option<String>,
    pub field: Option<String>,
    pub operation: Option<String>,
    pub phase: Option<String>,
    pub allowed_phase: Option<String>,
    pub expected: Option<String>,
    pub actual: Option<String>,
    pub candidates: Vec<String>,
    /// 最终生效的覆盖来源（R002/R004）；通常为可读标签或位置。
    pub final_origin: Option<String>,
    /// 冲突/关联的包（R004 为两个包）。
    pub packages: Vec<String>,
    /// 额外来源位置（R004 为两个来源）。
    pub related: Vec<DiagnosticLocation>,
    /// 补充排查字段，稳定排序由 BTreeMap 保证。
    pub context: BTreeMap<String, String>,
}

impl BuildDiagnostic {
    pub fn new(code: DiagnosticCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            location: None,
            rule: None,
            field: None,
            operation: None,
            phase: None,
            allowed_phase: None,
            expected: None,
            actual: None,
            candidates: Vec::new(),
            final_origin: None,
            packages: Vec::new(),
            related: Vec::new(),
            context: BTreeMap::new(),
        }
    }

    pub fn with_location(mut self, location: DiagnosticLocation) -> Self {
        self.location = Some(location);
        self
    }

    pub fn with_optional_location(mut self, location: Option<DiagnosticLocation>) -> Self {
        self.location = location;
        self
    }

    pub fn with_rule(mut self, rule: impl Into<String>) -> Self {
        self.rule = Some(rule.into());
        self
    }

    pub fn with_field(mut self, field: impl Into<String>) -> Self {
        self.field = Some(field.into());
        self
    }

    pub fn with_operation(mut self, operation: impl Into<String>) -> Self {
        self.operation = Some(operation.into());
        self
    }

    pub fn with_phase(mut self, phase: impl Into<String>) -> Self {
        self.phase = Some(phase.into());
        self
    }

    pub fn with_allowed_phase(mut self, allowed_phase: impl Into<String>) -> Self {
        self.allowed_phase = Some(allowed_phase.into());
        self
    }

    pub fn with_expected(mut self, expected: impl Into<String>) -> Self {
        self.expected = Some(expected.into());
        self
    }

    pub fn with_actual(mut self, actual: impl Into<String>) -> Self {
        self.actual = Some(actual.into());
        self
    }

    pub fn with_candidates(
        mut self,
        candidates: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.candidates = candidates.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_final_origin(mut self, origin: impl Into<String>) -> Self {
        self.final_origin = Some(origin.into());
        self
    }

    pub fn with_packages(
        mut self,
        packages: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.packages = packages.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_related(
        mut self,
        related: impl IntoIterator<Item = DiagnosticLocation>,
    ) -> Self {
        self.related = related.into_iter().collect();
        self
    }

    pub fn with_context(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.context.insert(key.into(), value.into());
        self
    }

    fn order_key(&self) -> (u32, &str, &str, &str, &str, &str) {
        match &self.location {
            Some(location) => (
                location.package_order,
                location.file.as_str(),
                location.pointer.as_str(),
                self.code.as_str(),
                location.package.as_str(),
                self.message.as_str(),
            ),
            None => (
                u32::MAX,
                "",
                "",
                self.code.as_str(),
                "",
                self.message.as_str(),
            ),
        }
    }
}

impl fmt::Display for BuildDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code.as_str())?;
        if let Some(location) = &self.location {
            write!(f, " {location}")?;
        }
        if let Some(rule) = &self.rule {
            write!(f, " [rule {rule}]")?;
        }
        if !self.message.is_empty() {
            if self.location.is_some() || self.rule.is_some() {
                write!(f, ": {}", self.message)?;
            } else {
                write!(f, " {}", self.message)?;
            }
        }
        if let Some(field) = &self.field {
            write!(f, "; field={field}")?;
        }
        if let Some(operation) = &self.operation {
            write!(f, "; operation={operation}")?;
        }
        if let Some(phase) = &self.phase {
            write!(f, "; phase={phase}")?;
        }
        if let Some(allowed) = &self.allowed_phase {
            write!(f, "; allowed_phase={allowed}")?;
        }
        if let Some(expected) = &self.expected {
            write!(f, "; expected={expected}")?;
        }
        if let Some(actual) = &self.actual {
            write!(f, "; actual={actual}")?;
        }
        if !self.candidates.is_empty() {
            write!(f, "; candidates={}", self.candidates.join(", "))?;
        }
        if let Some(origin) = &self.final_origin {
            write!(f, "; final_origin={origin}")?;
        }
        if !self.packages.is_empty() {
            write!(f, "; packages={}", self.packages.join(", "))?;
        }
        for related in &self.related {
            write!(f, "; related={related}")?;
        }
        for (key, value) in &self.context {
            write!(f, "; {key}={value}")?;
        }
        Ok(())
    }
}

/// 按确定性顺序保存的诊断集合。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BuildErrors {
    diagnostics: Vec<BuildDiagnostic>,
}

impl BuildErrors {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_diagnostic(diagnostic: BuildDiagnostic) -> Self {
        Self {
            diagnostics: vec![diagnostic],
        }
    }

    pub fn from_diagnostics(diagnostics: impl IntoIterator<Item = BuildDiagnostic>) -> Self {
        let mut errors = Self::new();
        errors.extend(diagnostics);
        errors
    }

    /// 从历史字符串消息构造一条诊断；带 R00x 前缀时保留其码，否则归入 R009。
    pub fn from_legacy(message: impl Into<String>) -> Self {
        let message = message.into();
        let diagnostic = if let Some((code, rest)) = split_code_prefix(&message) {
            BuildDiagnostic::new(code, rest)
        } else {
            BuildDiagnostic::new(DiagnosticCode::PlanInvalid, message)
        };
        Self::from_diagnostic(diagnostic)
    }

    pub fn push(&mut self, diagnostic: BuildDiagnostic) {
        let key = diagnostic.order_key();
        let index = self
            .diagnostics
            .partition_point(|existing| existing.order_key() <= key);
        self.diagnostics.insert(index, diagnostic);
    }

    pub fn extend(&mut self, diagnostics: impl IntoIterator<Item = BuildDiagnostic>) {
        for diagnostic in diagnostics {
            self.push(diagnostic);
        }
    }

    pub fn append(&mut self, other: BuildErrors) {
        self.extend(other.diagnostics);
    }

    pub fn sort(&mut self) {
        self.diagnostics.sort_by(|a, b| a.order_key().cmp(&b.order_key()));
    }

    pub fn is_empty(&self) -> bool {
        self.diagnostics.is_empty()
    }

    pub fn len(&self) -> usize {
        self.diagnostics.len()
    }

    pub fn diagnostics(&self) -> &[BuildDiagnostic] {
        &self.diagnostics
    }

    pub fn iter(&self) -> impl Iterator<Item = &BuildDiagnostic> {
        self.diagnostics.iter()
    }

    pub fn first(&self) -> Option<&BuildDiagnostic> {
        self.diagnostics.first()
    }

    /// 首个诊断的稳定码；空集合返回通用的规则错误码。
    pub fn code(&self) -> &'static str {
        self.diagnostics
            .first()
            .map_or("rules.empty", |diagnostic| diagnostic.code.as_str())
    }

    pub fn into_vec(self) -> Vec<BuildDiagnostic> {
        self.diagnostics
    }
}

impl IntoIterator for BuildErrors {
    type Item = BuildDiagnostic;
    type IntoIter = std::vec::IntoIter<BuildDiagnostic>;

    fn into_iter(self) -> Self::IntoIter {
        self.diagnostics.into_iter()
    }
}

impl fmt::Display for BuildErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, diagnostic) in self.diagnostics.iter().enumerate() {
            if index > 0 {
                f.write_str("\n")?;
            }
            write!(f, "{diagnostic}")?;
        }
        Ok(())
    }
}

impl std::error::Error for BuildErrors {}
