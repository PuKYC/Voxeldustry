//! 无领域的模块注册计划：按选择、依赖闭包与注册表顺序生成安装序列。
//!
//! 宿主注册表只提供模块事实；本模块只做身份、版本、硬依赖、冲突、可用性与
//! 角色的预检，以及按注册表位置 tie-break 的确定性拓扑排序。它不持有
//! `World` 或安装回调，未选中的模块不会被纳入计划。

use std::collections::{BTreeSet, HashMap, HashSet};

/// 语义版本。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SemanticVersion {
    pub major: u16,
    pub minor: u16,
    pub patch: u16,
}

impl SemanticVersion {
    #[must_use]
    pub const fn new(major: u16, minor: u16, patch: u16) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }
}

/// 模块允许的运行角色。`None` 角色表示不按角色过滤（保留宿主旧行为）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ModuleRole {
    Authority,
    Replica,
    ReadOnly,
}

impl ModuleRole {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Authority => "authority",
            Self::Replica => "replica",
            Self::ReadOnly => "read_only",
        }
    }
}

/// 模块注册事实。宿主条目实现此接口即可直接交给 [`plan_modules`]。
pub trait ModuleSpec {
    fn id(&self) -> &'static str;
    fn contract_version(&self) -> u32;
    fn version(&self) -> SemanticVersion;
    fn requires(&self) -> &'static [&'static str];
    fn conflicts(&self) -> &'static [&'static str];
    fn available(&self) -> bool;
    fn roles(&self) -> &'static [ModuleRole];
}

/// 无需宿主包装的模块描述，供引擎内测试和未来无宿主消费者使用。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModuleDescriptor {
    pub id: &'static str,
    pub contract_version: u32,
    pub version: SemanticVersion,
    pub requires: &'static [&'static str],
    pub conflicts: &'static [&'static str],
    pub available: bool,
    pub roles: &'static [ModuleRole],
}

impl ModuleDescriptor {
    #[must_use]
    pub const fn new(
        id: &'static str,
        contract_version: u32,
        version: SemanticVersion,
        requires: &'static [&'static str],
        conflicts: &'static [&'static str],
        available: bool,
        roles: &'static [ModuleRole],
    ) -> Self {
        Self {
            id,
            contract_version,
            version,
            requires,
            conflicts,
            available,
            roles,
        }
    }
}

impl ModuleSpec for ModuleDescriptor {
    fn id(&self) -> &'static str {
        self.id
    }

    fn contract_version(&self) -> u32 {
        self.contract_version
    }

    fn version(&self) -> SemanticVersion {
        self.version
    }

    fn requires(&self) -> &'static [&'static str] {
        self.requires
    }

    fn conflicts(&self) -> &'static [&'static str] {
        self.conflicts
    }

    fn available(&self) -> bool {
        self.available
    }

    fn roles(&self) -> &'static [ModuleRole] {
        self.roles
    }
}

/// 模块计划错误。保留宿主可映射的稳定语义，不包含安装副作用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModulePlanError {
    Unknown {
        id: String,
    },
    MissingDependency {
        module: String,
        dependency: String,
    },
    Cycle {
        chain: String,
    },
    Conflict {
        module: String,
        conflicts_with: String,
    },
    Unavailable {
        module: String,
    },
    RoleDenied {
        module: String,
        role: ModuleRole,
    },
}

/// 解析选择并返回稳定的安装计划。
///
/// - 选择中的未知 id 直接拒绝；
/// - 自动补齐硬依赖；缺失依赖、环、冲突、不可用和角色不允许均拒绝；
/// - 同一层按注册表位置取最小者，profile 重复 id 只出现一次；
/// - 未选中的模块（及未触达的依赖）不会进入计划。
pub fn plan_modules<'a, M: ModuleSpec>(
    registry: &'a [M],
    selection: &[&str],
    role: Option<ModuleRole>,
) -> Result<Vec<&'a M>, ModulePlanError> {
    let index: HashMap<&str, usize> = registry
        .iter()
        .enumerate()
        .map(|(i, module)| (module.id(), i))
        .collect();

    let mut roots = Vec::with_capacity(selection.len());
    for &id in selection {
        let Some(&i) = index.get(id) else {
            return Err(ModulePlanError::Unknown { id: id.to_string() });
        };
        roots.push(i);
    }

    let mut state = vec![Visit::Unseen; registry.len()];
    let mut stack = Vec::new();
    for root in roots {
        visit(registry, &index, role, &mut state, &mut stack, root)?;
    }

    check_conflicts(registry, &index, &state)?;
    registry_order(registry, &index, &state)
}

fn check_conflicts<M: ModuleSpec>(
    registry: &[M],
    index: &HashMap<&str, usize>,
    state: &[Visit],
) -> Result<(), ModulePlanError> {
    for (i, module) in registry.iter().enumerate() {
        if state[i] != Visit::Included {
            continue;
        }
        for &conflict in module.conflicts() {
            let Some(&j) = index.get(conflict) else {
                continue;
            };
            if state[j] == Visit::Included {
                return Err(ModulePlanError::Conflict {
                    module: module.id().to_string(),
                    conflicts_with: conflict.to_string(),
                });
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Visit {
    Unseen,
    Active,
    Included,
}

fn visit<M: ModuleSpec>(
    registry: &[M],
    index: &HashMap<&str, usize>,
    role: Option<ModuleRole>,
    state: &mut [Visit],
    stack: &mut Vec<usize>,
    node: usize,
) -> Result<(), ModulePlanError> {
    match state[node] {
        Visit::Active => {
            let start = stack.iter().position(|&n| n == node).unwrap_or(0);
            let mut chain: Vec<&str> = stack[start..].iter().map(|&i| registry[i].id()).collect();
            chain.push(registry[node].id());
            return Err(ModulePlanError::Cycle {
                chain: chain.join(" -> "),
            });
        }
        Visit::Included => return Ok(()),
        Visit::Unseen => {}
    }

    let module = &registry[node];
    if !module.available() {
        return Err(ModulePlanError::Unavailable {
            module: module.id().to_string(),
        });
    }
    if let Some(role) = role {
        if !module.roles().contains(&role) {
            return Err(ModulePlanError::RoleDenied {
                module: module.id().to_string(),
                role,
            });
        }
    }

    state[node] = Visit::Active;
    stack.push(node);

    for &dependency in module.requires() {
        let Some(&dependency_index) = index.get(dependency) else {
            return Err(ModulePlanError::MissingDependency {
                module: module.id().to_string(),
                dependency: dependency.to_string(),
            });
        };
        visit(registry, index, role, state, stack, dependency_index)?;
    }

    stack.pop();
    state[node] = Visit::Included;
    Ok(())
}

fn registry_order<'a, M: ModuleSpec>(
    registry: &'a [M],
    index: &HashMap<&str, usize>,
    state: &[Visit],
) -> Result<Vec<&'a M>, ModulePlanError> {
    let mut indegree = vec![0usize; registry.len()];
    let mut dependents = vec![Vec::new(); registry.len()];
    for i in 0..registry.len() {
        if state[i] != Visit::Included {
            continue;
        }
        let mut seen = HashSet::new();
        for &dependency in registry[i].requires() {
            if !seen.insert(dependency) {
                continue;
            }
            let dependency_index = index[dependency];
            indegree[i] += 1;
            dependents[dependency_index].push(i);
        }
    }

    let mut ready: BTreeSet<usize> = (0..registry.len())
        .filter(|&i| state[i] == Visit::Included && indegree[i] == 0)
        .collect();
    let count = state.iter().filter(|&&s| s == Visit::Included).count();
    let mut ordered = Vec::with_capacity(count);
    while let Some(i) = ready.pop_first() {
        ordered.push(&registry[i]);
        for &dependent in &dependents[i] {
            indegree[dependent] -= 1;
            if indegree[dependent] == 0 {
                ready.insert(dependent);
            }
        }
    }

    if ordered.len() != count {
        let chain = (0..registry.len())
            .filter(|&i| state[i] == Visit::Included && indegree[i] > 0)
            .map(|i| registry[i].id())
            .collect::<Vec<_>>()
            .join(" -> ");
        return Err(ModulePlanError::Cycle { chain });
    }

    Ok(ordered)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: &[ModuleRole] = &[
        ModuleRole::Authority,
        ModuleRole::Replica,
        ModuleRole::ReadOnly,
    ];
    const V1: SemanticVersion = SemanticVersion::new(1, 0, 0);
    const NONE: &[&str] = &[];

    fn module(
        id: &'static str,
        requires: &'static [&'static str],
        conflicts: &'static [&'static str],
        available: bool,
        roles: &'static [ModuleRole],
    ) -> ModuleDescriptor {
        ModuleDescriptor::new(id, 1, V1, requires, conflicts, available, roles)
    }

    #[test]
    fn unknown_conflict_missing_cycle_unavailable_and_role_are_rejected() {
        let registry = [
            module("a", &[], &["b"], true, ALL),
            module("b", &[], &[], true, ALL),
            module("missing", &["ghost"], &[], true, ALL),
            module("cycle_a", &["cycle_b"], &[], true, ALL),
            module("cycle_b", &["cycle_a"], &[], true, ALL),
            module("off", &[], &[], false, ALL),
            module("restricted", &[], &[], true, &[ModuleRole::Authority]),
        ];

        assert_eq!(
            plan_modules(&registry, &["nope"], None).unwrap_err(),
            ModulePlanError::Unknown { id: "nope".into() }
        );
        assert_eq!(
            plan_modules(&registry, &["a", "b"], None).unwrap_err(),
            ModulePlanError::Conflict {
                module: "a".into(),
                conflicts_with: "b".into()
            }
        );
        assert_eq!(
            plan_modules(&registry, &["missing"], None).unwrap_err(),
            ModulePlanError::MissingDependency {
                module: "missing".into(),
                dependency: "ghost".into()
            }
        );
        assert_eq!(
            plan_modules(&registry, &["cycle_a"], None).unwrap_err(),
            ModulePlanError::Cycle {
                chain: "cycle_a -> cycle_b -> cycle_a".into()
            }
        );
        assert_eq!(
            plan_modules(&registry, &["off"], None).unwrap_err(),
            ModulePlanError::Unavailable {
                module: "off".into()
            }
        );
        assert_eq!(
            plan_modules(&registry, &["restricted"], Some(ModuleRole::ReadOnly)).unwrap_err(),
            ModulePlanError::RoleDenied {
                module: "restricted".into(),
                role: ModuleRole::ReadOnly
            }
        );
    }

    #[test]
    fn plan_keeps_registry_order_dependencies_versions_and_unselected_modules() {
        let registry = [
            module("z", &[], &[], true, ALL),
            module("a", &["b"], &[], true, ALL),
            module("b", &[], &[], true, ALL),
        ];
        let plan = plan_modules(&registry, &["a", "z", "a"], None).unwrap();
        let ids: Vec<_> = plan.iter().map(|m| m.id()).collect();
        assert_eq!(ids, ["z", "b", "a"]);
        assert_eq!(plan[0].contract_version(), 1);
        assert_eq!(plan[0].version(), V1);
        let only_b = plan_modules(&registry, &["b"], None).unwrap();
        assert_eq!(only_b.iter().map(|m| m.id()).collect::<Vec<_>>(), ["b"]);
        assert_eq!(only_b[0].requires(), NONE);
    }
}
