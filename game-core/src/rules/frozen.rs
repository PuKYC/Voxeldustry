//! v3 定义段。动态状态和 Actor 数据不属于这些段，调用方须另行检查。
use super::{PreparedRules, Program};
use game_engine::{rules::validate_saved, save::FrozenSection};
use std::sync::Arc;

impl PreparedRules {
    /// 提取建档表单能够表达的最终值。无法表达的形状必须显式拒绝。
    pub(crate) fn creation_options(&self) -> Result<super::source::Options, String> {
        let rule = self
            .program
            .rules()
            .iter()
            .find(|r| r.id == "core:starvation")
            .ok_or("缺少 core:starvation")?;
        let (super::Trigger::Interval { ticks }, [super::Action::Damage { amount }]) =
            (rule.trigger, rule.actions.as_slice())
        else {
            return Err("当前建档表单无法表达原档的饥饿规则".into());
        };
        Ok(super::source::Options {
            survival: Some(rule.enabled),
            interval_ticks: Some(ticks),
            damage_amount: Some(*amount),
        })
    }

    /// 输出规则子系统的两个只读段，完整世界还需要配置和运行状态。
    pub fn frozen_sections(&self) -> [FrozenSection; 2] {
        [
            FrozenSection {
                id: "core:program".into(),
                schema: 1,
                payload: self.program.canonical_bytes(),
            },
            FrozenSection {
                id: "core:schedule".into(),
                schema: 1,
                payload: self.plan.canonical_bytes(),
            },
        ]
    }

    /// 仅校验冻结字节；不会打开内容目录，也不会调用新世界分组器。
    pub fn from_sections(
        sections: &[FrozenSection],
        survival: bool,
        expected_rules: [u8; 32],
    ) -> Result<Self, String> {
        let payload = |name: &str| {
            let mut matching = sections.iter().filter(|s| s.id == name);
            let section = matching.next().ok_or_else(|| format!("missing {name}"))?;
            if matching.next().is_some() || section.schema != 1 {
                return Err(format!("invalid section {name}"));
            }
            Ok(section.payload.as_slice())
        };
        let program =
            Program::from_canonical_bytes(payload("core:program")?).map_err(|e| e.to_string())?;
        if program.rule_id("core:death").is_none() {
            return Err("missing core:death".into());
        }
        let plan =
            validate_saved(payload("core:schedule")?, &program).map_err(|e| e.to_string())?;
        let prepared = Self {
            program: Arc::new(program),
            plan: Arc::new(plan),
            survival,
            origins: Arc::new(Default::default()),
            rule_locations: Arc::new(Default::default()),
        };
        if prepared.fingerprint() != expected_rules {
            return Err("R010_PLAN_MISMATCH rule fingerprint".into());
        }
        Ok(prepared)
    }
}

#[test]
fn reopen_preserves_bytes_and_checks_both_sections() {
    let built = PreparedRules::builtin(true).unwrap();
    let sections = built.frozen_sections();
    let open =
        |data: &[FrozenSection]| PreparedRules::from_sections(data, true, built.fingerprint());
    assert_eq!(open(&sections).unwrap().frozen_sections(), sections);
    assert!(open(&sections[..1]).is_err());
    assert!(PreparedRules::from_sections(&sections, false, built.fingerprint()).is_err());
    for i in 0..2 {
        let mut bad = sections.clone();
        bad[i].payload.pop();
        assert!(open(&bad).is_err());
    }
}
