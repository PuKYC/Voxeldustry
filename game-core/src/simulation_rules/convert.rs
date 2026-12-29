//! 把旧 `rules` 模块已解析/打补丁的生存定义转换为可信 API4 输入（RFC §7.4 / M4）。
//!
//! 转换只发生在装配阶段：读取 [`PreparedRules`] 中已经冻结形态的宿主程序，生成
//! 可信 `core` 声明与 schema 2 规则，再交给 `compile_simulation` 重新冻结。这里
//! 不运行旧规则执行器，也不读取、迁移或重写任何旧存档。
//!
//! `core:starvation` 与 `core:death` 的阈值、周期、动作参数、优先级与启停均从
//! 最终程序读取；已禁用的饥饿规则不进入新版规则表。死亡请求仍只授权给
//! `core:death`，任何其它规则（包括外部包的额外伤害规则）都会得到显式诊断并拒绝，
//! 而不是被静默忽略或冒充保留能力。

use game_engine::definition::{DeclarationFile, Diagnostic};
use serde_json::{json, Value};

use crate::rules::{Action, Attribute, Phase, PreparedRules, Rule, Trigger};

use super::host::{
    CORE_RULES_PATH, DEATH_RULE_ID, GAMEPLAY_DAMAGE_OP, GAMEPLAY_DEATH_OP, STARVATION_RULE_ID,
};
use super::native::core_declaration_file;

/// 转换后交给 `compile_simulation` 的可信 API4 声明与规则输入。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConvertedSurvival {
    /// 可信 `core` 原生组件声明。
    pub declarations: Vec<DeclarationFile>,
    /// 由已解析/打补丁旧生存定义生成的可信 `core` schema 2 规则。
    pub rules: Vec<DeclarationFile>,
}

/// 将旧生存程序转换为可信 API4 声明与规则文本。
///
/// 适配范围仅限 `core:starvation` 与 `core:death`：
/// - 两者都必须出现在旧最终程序中；`core:death` 必须保持合法且启用。
/// - `core:starvation` 允许启用或禁用；禁用时省略规则以保持“不执行”的语义。
/// - 任意外部包规则或无法保持语义的形态都会返回带规则 ID 的诊断。
pub fn convert_prepared(prepared: &PreparedRules) -> Result<ConvertedSurvival, Diagnostic> {
    let mut starvation = None;
    let mut death = None;

    for (index, rule) in prepared.program().rules().iter().enumerate() {
        match rule.id.as_str() {
            STARVATION_RULE_ID => starvation = Some((index, rule)),
            DEATH_RULE_ID => death = Some((index, rule)),
            other => {
                return Err(diagnostic(
                    format!("definitions[{index}]"),
                    format!(
                        "规则 {other} 无法可靠转换为可信 core 生存 API4 规则，拒绝静默忽略；\
                         外部包不能冒充保留的生存能力"
                    ),
                ));
            }
        }
    }

    let (death_index, death_rule) = death.ok_or_else(|| {
        diagnostic(
            "definitions",
            "旧生存程序缺少 core:death，无法保留死亡专属授权",
        )
    })?;
    let death_json = convert_death(death_rule, death_index)?;

    let mut definitions = Vec::new();
    if let Some((index, starvation_rule)) = starvation {
        if let Some(starvation_json) = convert_starvation(starvation_rule, index)? {
            definitions.push(starvation_json);
        }
    }
    definitions.push(death_json);

    let document = json!({
        "schema": 2,
        "definitions": definitions,
        "overrides": [],
    });
    let rules_text = serde_json::to_string_pretty(&document)
        .map_err(|error| diagnostic("rules", format!("生成可信 API4 规则失败：{error}")))?;

    Ok(ConvertedSurvival {
        declarations: vec![core_declaration_file()],
        rules: vec![DeclarationFile::new("core", CORE_RULES_PATH, rules_text)],
    })
}

fn convert_death(rule: &Rule, index: usize) -> Result<Value, Diagnostic> {
    let path = format!("definitions[{index}]");
    if !rule.enabled {
        return Err(rule_error(
            &path,
            rule,
            "core:death 必须保持启用，不能移交给其它规则",
        ));
    }
    if rule.phase != Phase::Reaction {
        return Err(rule_error(&path, rule, "core:death 只支持 reaction 阶段"));
    }
    if rule.when.attribute != Attribute::Health {
        return Err(rule_error(&path, rule, "core:death 必须读取 core:health"));
    }
    if rule.trigger != Trigger::OnEnter {
        return Err(rule_error(&path, rule, "core:death 必须使用 on_enter 触发"));
    }
    if rule.actions.as_slice() != [Action::RequestDeath] {
        return Err(rule_error(
            &path,
            rule,
            "core:death 必须且只能执行一次 core:request_death",
        ));
    }

    Ok(json!({
        "id": DEATH_RULE_ID,
        "phase": "engine:reaction",
        "priority": rule.priority,
        "query": { "all": component_names(rule) },
        "when": {
            "all": [{
                "op": "core:lte",
                "left": { "field": "core:health.current" },
                "right": rule.when.lte,
            }]
        },
        "trigger": { "kind": "on_enter" },
        "actions": [{ "op": GAMEPLAY_DEATH_OP }],
    }))
}

fn convert_starvation(rule: &Rule, index: usize) -> Result<Option<Value>, Diagnostic> {
    let path = format!("definitions[{index}]");
    if rule.phase != Phase::PreCombat {
        return Err(rule_error(
            &path,
            rule,
            "core:starvation 只支持 pre_combat（映射到 engine:simulate）",
        ));
    }
    let field = match rule.when.attribute {
        Attribute::Health => "core:health.current",
        Attribute::Hunger => "core:hunger.current",
    };

    let mut actions = Vec::with_capacity(rule.actions.len());
    for (action_index, action) in rule.actions.iter().enumerate() {
        match action {
            Action::Damage { amount } => {
                if *amount <= 0 {
                    return Err(rule_error(
                        &path,
                        rule,
                        format!("actions/{action_index}.amount {amount} 必须为正整数"),
                    ));
                }
                actions.push(json!({
                    "op": GAMEPLAY_DAMAGE_OP,
                    "amount": amount,
                }));
            }
            Action::RequestDeath => {
                return Err(rule_error(
                    &path,
                    rule,
                    "core:request_death 仅由 core:death 独占授权，core:starvation 不得调用",
                ));
            }
        }
    }
    if actions.is_empty() {
        return Err(rule_error(&path, rule, "core:starvation 至少需要一个动作"));
    }

    let trigger = match rule.trigger {
        Trigger::Interval { ticks } => json!({ "kind": "interval", "ticks": ticks }),
        Trigger::OnEnter => json!({ "kind": "on_enter" }),
    };

    // 保留旧规则字段但禁用时，通过不发射规则表达停用；新版 schema 2 没有 enabled 字段。
    if !rule.enabled {
        return Ok(None);
    }

    Ok(Some(json!({
        "id": STARVATION_RULE_ID,
        "phase": "engine:simulate",
        "priority": rule.priority,
        "query": { "all": component_names(rule) },
        "when": {
            "all": [{
                "op": "core:lte",
                "left": { "field": field },
                "right": rule.when.lte,
            }]
        },
        "trigger": trigger,
        "actions": actions,
    })))
}

fn component_names(rule: &Rule) -> Vec<&'static str> {
    rule.required()
        .iter()
        .map(|attribute| match attribute {
            Attribute::Health => "core:health",
            Attribute::Hunger => "core:hunger",
        })
        .collect()
}

fn rule_error(path: &str, rule: &Rule, reason: impl AsRef<str>) -> Diagnostic {
    diagnostic(
        path,
        format!(
            "规则 {} 无法可靠转换为可信 API4 生存规则：{}",
            rule.id,
            reason.as_ref()
        ),
    )
}

fn diagnostic(field: impl Into<String>, message: impl Into<String>) -> Diagnostic {
    Diagnostic {
        package: "core".to_string(),
        file: CORE_RULES_PATH.to_string(),
        field: field.into(),
        message: message.into(),
    }
}
