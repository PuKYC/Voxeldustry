//! 声明、规则与视图编译：把内存 JSONC 编译为不含 `World` 句柄的冻结模拟输入。
//!
//! 覆盖 §4、§5.1-§5.4：API4 清单预检后严格匹配声明、规则与视图文件，冻结类型化
//! 组件、原型、规则计划与字段视图；唯一高层入口
//! [`Api4Preflight::compile_simulation`] 将它们组装为不可拆换的
//! [`CompiledSimulation`]。本模块不创建 World、网络或表现系统。
//!
//! 可信 `core` 包可在 API4 清单授权下把核心保留类型号 `3..=999` 的组件切换为
//! JSONC 动态存储，但宿主必须已通过 [`HostAuthorization::native_registry`] 精确
//! 注册同组件 ID、类型号、版本、完整字段与持久恢复能力；编译结果不保留原生绑定。

mod assembly;
pub mod authoring;
mod compiler;
mod model;
mod native;
mod parse;
pub mod rules;
#[cfg(test)]
mod tests;
pub mod views;

pub use assembly::CompiledSimulation;
pub use authoring::{
    authoring_document, field_completions, operator_signatures, AuthoringDocument, FieldCompletion,
    OperatorSignature, ParameterSignature, RULE_SCHEMA_VERSION, SECOND_PASS_LIMITATION,
};
pub use compiler::compile;
pub(crate) use compiler::compile_with_dependencies;
pub use model::{
    Access, Audience, ComponentDefinition, FieldDefinition, FieldId, FieldValue, FrozenDefinition,
    NativeBinding, PrototypeComponent, PrototypeDefinition, Residence, StableTypeId, ValueType,
};
pub use native::{
    NativeComponentSpec, NativeFieldSpec, NativeFieldType, NativeHostRegistry,
    NativeRegistrationError, NativeWorldBindings,
};
pub(crate) use parse::parse_jsonc;
pub use rules::{
    compile_rules, ActionPlan, CompiledRules, ConditionPlan, ConstValue, FieldAddress,
    QueryComponent, QueryPlan, RuleCapabilities, RuleOp, RulePhase, RulePlan, TriggerPlan,
    ValueExpr,
};

use std::fmt;

/// 宿主内置稳定身份组件 ID。
pub const ENGINE_IDENTITY: &str = "engine:identity";
/// 宿主内置稳定身份原生绑定名。
pub const STABLE_ENTITY_ID_BINDING: &str = "engine:stable_entity_id";
/// 宿主内置稳定身份组件的核心保留类型 ID。
///
/// 现有生产注册中核心 ID `1` 属于存档标记 `Persist`；测试与示例另用 `3`、`7`、
/// `9`、`11`、`21`、`22` 等。`2` 位于核心保留区 `1..=999` 且未被占用，固定留给
/// `engine:identity`，发布后只增不改。
pub const ENGINE_IDENTITY_TYPE_ID: StableTypeId = StableTypeId::new(2);

/// 宿主显式授予的原生能力集合；默认全部拒绝。
///
/// 旧稳定身份绑定保留原有布尔开关；其他原生组件必须由 Rust 通过
/// [`Self::register_native_component`] 以安全泛型访问器显式注册，数据包只能绑定
/// 已授权名称并 `expose` 其字段子集。
#[derive(Clone, Debug, Default)]
pub struct HostAuthorization {
    stable_entity_id: bool,
    natives: NativeHostRegistry,
}

impl HostAuthorization {
    /// 空授权：不允许任何原生绑定。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 授权宿主基础包声明只读 `StableEntityId` 绑定。
    #[must_use]
    pub fn with_stable_entity_id() -> Self {
        Self {
            stable_entity_id: true,
            natives: NativeHostRegistry::default(),
        }
    }

    /// 是否已授权 `engine:stable_entity_id`。
    #[must_use]
    pub const fn authorizes_stable_entity_id(&self) -> bool {
        self.stable_entity_id
    }

    /// 注册具名只读原生组件；访问器由 Rust 在安全泛型 `T: Component` 上提供。
    pub fn register_native_component<T: bevy::ecs::component::Component>(
        &mut self,
        spec: NativeComponentSpec,
        read: fn(&T, FieldId) -> Option<FieldValue>,
    ) -> Result<(), NativeRegistrationError> {
        self.natives.register::<T>(spec, read)
    }

    /// 链式注册具名只读原生组件。
    pub fn with_native_component<T: bevy::ecs::component::Component>(
        mut self,
        spec: NativeComponentSpec,
        read: fn(&T, FieldId) -> Option<FieldValue>,
    ) -> Result<Self, NativeRegistrationError> {
        self.register_native_component::<T>(spec, read)?;
        Ok(self)
    }

    /// 宿主原生注册表只读视图；编译器据此校验声明，安装阶段经
    /// `CompiledSimulation::native_registry` 取得受限注册表。
    #[must_use]
    pub fn native_registry(&self) -> &NativeHostRegistry {
        &self.natives
    }
}

/// 一份带包命名空间与相对文件名的内存 JSONC 声明。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeclarationFile {
    /// 声明所属包；文件内声明的 ID 必须使用同一命名空间。
    pub package: String,
    /// 包内相对路径，只用于诊断，不参与冻结身份。
    pub file: String,
    /// 原始 JSONC 文本。
    pub source: String,
}

impl DeclarationFile {
    /// 构造内存声明输入。
    pub fn new(
        package: impl Into<String>,
        file: impl Into<String>,
        source: impl Into<String>,
    ) -> Self {
        Self {
            package: package.into(),
            file: file.into(),
            source: source.into(),
        }
    }
}

/// 带文件和字段路径的声明编译错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    pub package: String,
    pub file: String,
    /// 包内 JSON 字段路径，例如 `components[0].fields.target_mc.id`。
    pub field: String,
    pub message: String,
}

impl Diagnostic {
    pub(crate) fn at(
        file: &DeclarationFile,
        field: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            package: file.package.clone(),
            file: file.file.clone(),
            field: field.into(),
            message: message.into(),
        }
    }

    /// 包与文件组成的稳定源标识。
    #[must_use]
    pub fn source(&self) -> String {
        if self.package.is_empty() {
            self.file.clone()
        } else {
            format!("{}/{}", self.package, self.file)
        }
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}: {}", self.source(), self.field, self.message)
    }
}

impl std::error::Error for Diagnostic {}
