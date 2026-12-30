use std::cell::Cell;
use std::collections::BTreeMap;

use bevy::prelude::{App, Component, Entity, FixedUpdate, MinimalPlugins, World};

use super::*;
use crate::definition::rules::{
    HostRequestArgument, HostRequestCapability, HostRequestShape, RuleCapabilities,
};
use crate::definition::{
    CompiledSimulation, DeclarationFile, HostAuthorization, QueryPlan, RulePhase, ValueExpr as Expr,
};
use crate::dynamic::{DynamicValue, DynamicWorld};
use crate::identity::StableEntityId;
use crate::modding::{preflight_api4, ManifestInput};
use crate::simulation::eval::evaluate_active;
use crate::simulation::runtime::{HostRequestOutput, InstallError, ReferenceWorld};
use crate::simulation::{install, pause, requests, resume, state, Budget};

impl PrecompiledRule {
    fn evaluate_active(
        &self,
        tick: u64,
        active: Option<Active>,
        read: impl Fn(&FieldAddress) -> Option<FieldValue>,
    ) -> Result<ActiveEvaluation, EvalError> {
        self.evaluate_active_cached(tick, active, read, &mut self.scratch())
    }
    fn evaluate_active_cached(
        &self,
        tick: u64,
        active: Option<Active>,
        read: impl Fn(&FieldAddress) -> Option<FieldValue>,
        scratch: &mut EvalScratch,
    ) -> Result<ActiveEvaluation, EvalError> {
        let mut result = super::super::ActionResult::default();
        let next = Kernel::native(self).evaluate(
            self,
            tick,
            active,
            self.addresses().map(read),
            scratch,
            &mut result,
        )?;
        Ok(ActiveEvaluation {
            next,
            writes: result.writes,
            requests: result.requests,
        })
    }
}

const THERMAL: u32 = 7001;
const HEATER: u32 = 7002;
const TEMP: u32 = 7003;

const ENGINE_MANIFEST: &str = include_str!("../../../../tests/fixtures/incubator/engine/mod.json");
const ENGINE_IDENTITY: &str =
    include_str!("../../../../tests/fixtures/incubator/engine/data/identity.jsonc");
const LAB_MANIFEST: &str = include_str!("../../../../tests/fixtures/incubator/lab/mod.json");
const LAB_COMPONENTS: &str =
    include_str!("../../../../tests/fixtures/incubator/lab/data/components.jsonc");
const LAB_PROTOTYPES: &str =
    include_str!("../../../../tests/fixtures/incubator/lab/data/prototypes.jsonc");
const LAB_RULES: &str = include_str!("../../../../tests/fixtures/incubator/lab/rules/heat.jsonc");
const LAB_VIEWS: &str =
    include_str!("../../../../tests/fixtures/incubator/lab/views/thermal.jsonc");
const HEAT_RULE: &str = "lab:heat";

fn address(
    component: u32,
    field: u32,
    field_type: ValueType,
    access: Access,
    min: Option<i32>,
    max: Option<i32>,
) -> FieldAddress {
    FieldAddress {
        component: format!("test:component_{component}"),
        component_id: StableTypeId::new(component),
        field: format!("field_{field}"),
        field_id: FieldId::new(field),
        value_type: field_type,
        unit: None,
        access,
        min,
        max,
    }
}

fn i32_rw(component: u32, field: u32) -> FieldAddress {
    address(
        component,
        field,
        ValueType::I32,
        Access::ReadWrite,
        None,
        None,
    )
}

fn bool_rw(component: u32, field: u32) -> FieldAddress {
    address(
        component,
        field,
        ValueType::Bool,
        Access::ReadWrite,
        None,
        None,
    )
}

fn step_action(write: FieldAddress, target: Expr, step: Expr) -> ActionPlan {
    ActionPlan::StepTowardI32 {
        write,
        target,
        step,
    }
}

fn heat_plan(write: FieldAddress, target: FieldAddress, step: FieldAddress) -> RulePlan {
    let enabled = bool_rw(HEATER, 1);
    RulePlan {
        id: "lab:heat".to_string(),
        phase: RulePhase::EngineSimulate,
        priority: 0,
        query: QueryPlan { all: Vec::new() },
        when: vec![
            ConditionPlan::Eq {
                left: Expr::Field(enabled),
                right: Expr::Const(ConstValue::Bool(true)),
            },
            ConditionPlan::Lt {
                left: Expr::Field(i32_rw(THERMAL, 1)),
                right: Expr::Field(i32_rw(THERMAL, 2)),
            },
        ],
        trigger: TriggerPlan::Interval { ticks: 5 },
        actions: vec![step_action(write, Expr::Field(target), Expr::Field(step))],
    }
}

fn fixture_plan() -> RulePlan {
    heat_plan(i32_rw(THERMAL, 1), i32_rw(THERMAL, 2), i32_rw(HEATER, 2))
}

fn key(component: u32, field: u32) -> FieldKey {
    FieldKey {
        component_id: StableTypeId::new(component),
        field_id: FieldId::new(field),
    }
}

fn fixture_map(
    current: i32,
    target: i32,
    step: i32,
    enabled: bool,
) -> BTreeMap<FieldKey, FieldValue> {
    let mut map = BTreeMap::new();
    map.insert(key(THERMAL, 1), FieldValue::I32(current));
    map.insert(key(THERMAL, 2), FieldValue::I32(target));
    map.insert(key(HEATER, 1), FieldValue::Bool(enabled));
    map.insert(key(HEATER, 2), FieldValue::I32(step));
    map
}

fn read_map(
    map: &BTreeMap<FieldKey, FieldValue>,
) -> impl Fn(&FieldAddress) -> Option<FieldValue> + '_ {
    move |address| map.get(&FieldKey::from_address(address)).copied()
}

fn assert_equiv(
    plan: &RulePlan,
    compiled: &PrecompiledRule,
    tick: u64,
    active: Option<Active>,
    map: &BTreeMap<FieldKey, FieldValue>,
) {
    let expected = evaluate_active(plan, tick, active, read_map(map));
    let actual = compiled.evaluate_active(tick, active, read_map(map));
    assert_eq!(actual, expected, "tick={tick} active={active:?}");
}

#[test]
fn backend_contract_external_and_rejected_backends() {
    use std::sync::Arc;
    struct Provider(bool);
    struct NeverMatches;
    impl RuleBackend for Provider {
        fn compile(
            &self,
            plan: &RulePlan,
            slots: &[&FieldAddress],
        ) -> Result<Box<dyn RuleKernel>, String> {
            assert_eq!(plan.id, HEAT_RULE);
            assert_eq!(slots.len(), 4);
            if self.0 {
                Ok(Box::new(NeverMatches))
            } else {
                Err("rejected".into())
            }
        }
    }
    impl RuleKernel for NeverMatches {
        fn evaluate(
            &self,
            inputs: &[i32],
            _: bool,
            outputs: &mut [i32],
        ) -> Result<bool, EvalError> {
            assert_eq!((inputs.len(), outputs.len()), (4, 1));
            Ok(false)
        }
    }
    let simulation = compile_incubator(LAB_RULES, &RuleCapabilities::with_core_ops());
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    if !cfg!(all(
        feature = "jit",
        any(target_arch = "x86_64", target_arch = "aarch64"),
        any(
            target_os = "linux",
            target_os = "windows",
            target_os = "macos"
        )
    )) {
        assert!(matches!(
            install(&mut app, simulation.clone(), Budget::default()),
            Err(InstallError::Backend { .. })
        ));
    }
    app.insert_resource(RuleBackendProvider(Arc::new(Provider(false))));
    assert!(
        matches!(install(&mut app, simulation.clone(), Budget::default()),
        Err(InstallError::Backend { reason, .. }) if reason == "rejected")
    );
    assert!(state(app.world()).is_none());
    app.insert_resource(RuleBackendProvider(Arc::new(Provider(true))));
    crate::simulation::prepare_backend(&mut app, &simulation).unwrap();
    app.world_mut().remove_resource::<RuleBackendProvider>();
    let binding = install(&mut app, simulation, Budget::default()).unwrap();
    app.finish();
    app.cleanup();
    let (_, id) = binding
        .spawn_from_prototype(app.world_mut(), "lab:incubator")
        .unwrap();
    app.world_mut().run_schedule(FixedUpdate);
    assert_eq!(crate::simulation::jit_rule_count(app.world()), 0);
    assert_eq!(state(app.world()).unwrap().tick(), 1);
    assert_eq!(state(app.world()).unwrap().due(id.0, HEAT_RULE), None);
}

#[cfg(all(
    feature = "jit",
    any(target_arch = "x86_64", target_arch = "aarch64"),
    any(target_os = "linux", target_os = "windows", target_os = "macos")
))]
#[test]
fn backend_contract_jit_matches_reference_including_action_errors() {
    let mut plan = fixture_plan();
    plan.when.truncate(1);
    plan.actions.push(plan.actions[0].clone());
    let ir = PrecompiledRule::compile(&plan).unwrap();
    let kernel = Kernel::compile(&ir, &plan, None).unwrap();
    assert!(kernel.is_jit());
    let mut scratch = ir.scratch();
    for (from, target, step, enabled) in [
        (i32::MIN, i32::MAX, i32::MAX, true),
        (i32::MAX, i32::MIN, i32::MAX, true),
        (5, 4, 10, true),
        (5, 4, 0, true),
        (5, 4, -1, false),
    ] {
        let fields = fixture_map(from, target, step, enabled);
        for (tick, active) in [(1, None), (6, Some(Active::Due(6))), (u64::MAX, None)] {
            let mut result = super::super::ActionResult::default();
            let actual = kernel
                .evaluate(
                    &ir,
                    tick,
                    active,
                    ir.addresses().map(read_map(&fields)),
                    &mut scratch,
                    &mut result,
                )
                .map(|next| ActiveEvaluation {
                    next,
                    writes: result.writes,
                    requests: result.requests,
                });
            assert_eq!(
                actual,
                evaluate_active(&plan, tick, active, read_map(&fields))
            );
        }
    }
}

#[test]
fn interval_and_on_enter_timing_directions_match_reference() {
    let plan = fixture_plan();
    let compiled = PrecompiledRule::compile(&plan).expect("heat 应可编译");
    assert_eq!(compiled.slot_count(), 4);

    let mut map = fixture_map(20_000, 20_500, 250, true);
    assert_equiv(&plan, &compiled, 1, None, &map);
    assert_equiv(&plan, &compiled, 4, Some(Active::Due(6)), &map);
    let due = compiled
        .evaluate_active(6, Some(Active::Due(6)), read_map(&map))
        .unwrap();
    assert_eq!(due.next, Some(Active::Due(11)));
    assert_eq!(due.writes.len(), 1);
    assert_eq!(due.writes[0].value, FieldValue::I32(20_250));
    assert_eq!(due.writes[0].component_id, StableTypeId::new(THERMAL));
    assert_eq!(due.writes[0].field_id, FieldId::new(1));
    assert_eq!(due.writes[0].action_index, 0);

    map.insert(key(THERMAL, 1), FieldValue::I32(20_250));
    map.insert(key(HEATER, 2), FieldValue::I32(300));
    assert_equiv(&plan, &compiled, 11, Some(Active::Due(11)), &map);
    let clamped = compiled
        .evaluate_active(11, Some(Active::Due(11)), read_map(&map))
        .unwrap();
    assert_eq!(clamped.writes[0].value, FieldValue::I32(20_500));

    map.insert(key(THERMAL, 1), FieldValue::I32(20_500));
    assert_equiv(&plan, &compiled, 12, Some(Active::Due(16)), &map);
    let cancelled = compiled
        .evaluate_active(12, Some(Active::Due(16)), read_map(&map))
        .unwrap();
    assert_eq!(cancelled.next, None);
    assert!(cancelled.writes.is_empty());
    assert_equiv(&plan, &compiled, 12, Some(Active::Due(16)), &map);

    assert_equiv(&plan, &compiled, 7, Some(Active::Due(6)), &map);
    assert_equiv(&plan, &compiled, 6, Some(Active::Entered), &map);
    assert_eq!(
        compiled
            .evaluate_active(7, Some(Active::Due(6)), read_map(&map))
            .unwrap_err(),
        EvalError::ExpiredDue { due: 6, now: 7 }
    );

    map.insert(key(THERMAL, 1), FieldValue::I32(20_500));
    map.insert(key(THERMAL, 2), FieldValue::I32(20_000));
    map.insert(key(HEATER, 2), FieldValue::I32(3_000));
    let mut reverse_plan = plan.clone();
    reverse_plan.when.clear();
    let compiled_reverse = PrecompiledRule::compile(&reverse_plan).unwrap();
    assert_equiv(
        &reverse_plan,
        &compiled_reverse,
        20,
        Some(Active::Due(20)),
        &map,
    );
    let reverse = compiled_reverse
        .evaluate_active(20, Some(Active::Due(20)), read_map(&map))
        .unwrap();
    assert_eq!(reverse.writes[0].value, FieldValue::I32(20_000));

    let mut on_enter = plan.clone();
    on_enter.trigger = TriggerPlan::OnEnter;
    let compiled_on_enter = PrecompiledRule::compile(&on_enter).unwrap();
    let mut entering = fixture_map(20_000, 20_500, 250, true);
    let first = compiled_on_enter
        .evaluate_active(1, None, read_map(&entering))
        .unwrap();
    assert_eq!(first.next, Some(Active::Entered));
    assert_eq!(first.writes[0].value, FieldValue::I32(20_250));
    assert_equiv(&on_enter, &compiled_on_enter, 1, None, &entering);
    assert_equiv(
        &on_enter,
        &compiled_on_enter,
        2,
        Some(Active::Entered),
        &entering,
    );
    entering.insert(key(THERMAL, 1), FieldValue::I32(20_500));
    assert_equiv(
        &on_enter,
        &compiled_on_enter,
        3,
        Some(Active::Entered),
        &entering,
    );
    assert_eq!(
        compiled_on_enter
            .evaluate_active(4, Some(Active::Due(9)), read_map(&entering))
            .unwrap_err(),
        EvalError::InvalidTriggerState
    );
    assert_equiv(
        &on_enter,
        &compiled_on_enter,
        4,
        Some(Active::Due(9)),
        &entering,
    );
}

#[test]
fn all_condition_operators_constants_and_slot_cache_reuse_are_equivalent() {
    let write = i32_rw(THERMAL, 1);
    let target = i32_rw(THERMAL, 2);
    let step = i32_rw(HEATER, 2);
    let plan = RulePlan {
        id: "test:conditions".to_string(),
        phase: RulePhase::EngineSimulate,
        priority: 0,
        query: QueryPlan { all: Vec::new() },
        when: vec![
            ConditionPlan::Eq {
                left: Expr::Field(i32_rw(TEMP, 1)),
                right: Expr::Const(ConstValue::I32(5)),
            },
            ConditionPlan::Lt {
                left: Expr::Const(ConstValue::I32(0)),
                right: Expr::Field(step.clone()),
            },
            ConditionPlan::Lte {
                left: Expr::Field(target.clone()),
                right: Expr::Const(ConstValue::I32(500)),
            },
        ],
        trigger: TriggerPlan::Interval { ticks: 1 },
        actions: vec![step_action(
            write.clone(),
            Expr::Field(target.clone()),
            Expr::Field(step.clone()),
        )],
    };
    let compiled = PrecompiledRule::compile(&plan).unwrap();
    assert_eq!(compiled.slot_count(), 4);
    let mut map = BTreeMap::new();
    map.insert(key(TEMP, 1), FieldValue::I32(5));
    map.insert(key(THERMAL, 1), FieldValue::I32(10));
    map.insert(key(THERMAL, 2), FieldValue::I32(500));
    map.insert(key(HEATER, 2), FieldValue::I32(100));
    assert_equiv(&plan, &compiled, 1, None, &map);
    assert_equiv(&plan, &compiled, 2, Some(Active::Due(2)), &map);
    map.insert(key(TEMP, 1), FieldValue::I32(6));
    assert_equiv(&plan, &compiled, 2, Some(Active::Due(2)), &map);

    let heat = fixture_plan();
    let compiled_heat = PrecompiledRule::compile(&heat).unwrap();
    let heat_map = fixture_map(20_000, 20_500, 250, true);
    let read_calls = Cell::new(0usize);
    let counted = |address: &FieldAddress| {
        read_calls.set(read_calls.get() + 1);
        heat_map.get(&FieldKey::from_address(address)).copied()
    };
    let reference_reads = Cell::new(0usize);
    let reference = |address: &FieldAddress| {
        reference_reads.set(reference_reads.get() + 1);
        heat_map.get(&FieldKey::from_address(address)).copied()
    };
    let reference_result = evaluate_active(&heat, 6, Some(Active::Due(6)), reference);
    let candidate_result = compiled_heat.evaluate_active(6, Some(Active::Due(6)), counted);
    assert_eq!(candidate_result, reference_result);
    assert_eq!(reference_reads.get(), 6);
    assert_eq!(read_calls.get(), 4);
}

#[test]
fn jit_errors_match_reference() {
    let always = |actions: Vec<ActionPlan>| -> RulePlan {
        RulePlan {
            id: "test:always".to_string(),
            phase: RulePhase::EngineSimulate,
            priority: 0,
            query: QueryPlan { all: Vec::new() },
            when: vec![ConditionPlan::Eq {
                left: Expr::Const(ConstValue::Bool(true)),
                right: Expr::Const(ConstValue::Bool(true)),
            }],
            trigger: TriggerPlan::Interval { ticks: 5 },
            actions,
        }
    };
    let write = i32_rw(THERMAL, 1);
    let due = Some(Active::Due(5));
    let plan = always(vec![step_action(
        write.clone(),
        Expr::Field(i32_rw(THERMAL, 2)),
        Expr::Const(ConstValue::I32(1)),
    )]);
    let compiled = PrecompiledRule::compile(&plan).unwrap();
    let mut map = BTreeMap::new();
    map.insert(key(THERMAL, 1), FieldValue::I32(0));
    map.insert(key(THERMAL, 2), FieldValue::I32(10));
    map.remove(&key(THERMAL, 1));
    assert_equiv(&plan, &compiled, 5, due, &map);
    assert_eq!(
        compiled
            .evaluate_active(5, due, read_map(&map))
            .unwrap_err(),
        EvalError::MissingField {
            field: key(THERMAL, 1)
        }
    );

    map.insert(key(THERMAL, 1), FieldValue::Bool(true));
    assert_equiv(&plan, &compiled, 5, due, &map);
    map.insert(key(THERMAL, 1), FieldValue::I32(0));
    map.remove(&key(THERMAL, 2));
    assert_equiv(&plan, &compiled, 5, due, &map);

    let zero_step = always(vec![
        step_action(
            write.clone(),
            Expr::Const(ConstValue::I32(10)),
            Expr::Const(ConstValue::I32(1)),
        ),
        step_action(
            write.clone(),
            Expr::Const(ConstValue::I32(10)),
            Expr::Const(ConstValue::I32(0)),
        ),
    ]);
    let compiled_zero = PrecompiledRule::compile(&zero_step).unwrap();
    let mut values = BTreeMap::new();
    values.insert(key(THERMAL, 1), FieldValue::I32(0));
    assert_eq!(
        compiled_zero
            .evaluate_active(5, due, read_map(&values))
            .unwrap_err(),
        EvalError::NonPositiveStep {
            action: 1,
            value: 0
        }
    );
    assert_equiv(&zero_step, &compiled_zero, 5, due, &values);

    let bounded = address(
        THERMAL,
        1,
        ValueType::I32,
        Access::ReadWrite,
        Some(150),
        Some(250),
    );
    let target_out = always(vec![step_action(
        bounded.clone(),
        Expr::Const(ConstValue::I32(300)),
        Expr::Const(ConstValue::I32(10)),
    )]);
    let compiled_target = PrecompiledRule::compile(&target_out).unwrap();
    let mut bounded_map = BTreeMap::new();
    bounded_map.insert(key(THERMAL, 1), FieldValue::I32(200));
    assert_equiv(&target_out, &compiled_target, 5, due, &bounded_map);
    assert_eq!(
        compiled_target
            .evaluate_active(5, due, read_map(&bounded_map))
            .unwrap_err(),
        EvalError::TargetOutOfRange {
            action: 0,
            field: key(THERMAL, 1),
            value: 300,
            min: Some(150),
            max: Some(250)
        }
    );
    let result_out = always(vec![step_action(
        bounded.clone(),
        Expr::Const(ConstValue::I32(160)),
        Expr::Const(ConstValue::I32(10)),
    )]);
    let compiled_result = PrecompiledRule::compile(&result_out).unwrap();
    bounded_map.insert(key(THERMAL, 1), FieldValue::I32(0));
    assert_equiv(&result_out, &compiled_result, 5, due, &bounded_map);
    assert_eq!(
        compiled_result
            .evaluate_active(5, due, read_map(&bounded_map))
            .unwrap_err(),
        EvalError::ResultOutOfRange {
            action: 0,
            field: key(THERMAL, 1),
            value: 10,
            min: Some(150),
            max: Some(250)
        }
    );
    map.insert(key(THERMAL, 1), FieldValue::I32(0));
    map.insert(key(THERMAL, 2), FieldValue::I32(10));
    assert_equiv(&plan, &compiled, u64::MAX, None, &map);
    assert_eq!(
        compiled
            .evaluate_active(u64::MAX, None, read_map(&map))
            .unwrap_err(),
        EvalError::TimerOverflow {
            now: u64::MAX,
            ticks: 5
        }
    );

    let mut invalid = plan.clone();
    invalid.trigger = TriggerPlan::Interval { ticks: 0 };
    assert!(PrecompiledRule::compile(&invalid).is_none());
    let expected = evaluate_active(&invalid, 1, None, read_map(&map)).unwrap_err();
    assert_eq!(expected, EvalError::InvalidInterval { ticks: 0 });
    invalid.trigger = TriggerPlan::Interval {
        ticks: MAX_TICKS + 1,
    };
    assert!(PrecompiledRule::compile(&invalid).is_none());

    let read_only = address(THERMAL, 1, ValueType::I32, Access::ReadOnly, None, None);
    let readonly_plan = always(vec![step_action(
        read_only.clone(),
        Expr::Const(ConstValue::I32(10)),
        Expr::Const(ConstValue::I32(1)),
    )]);
    assert!(PrecompiledRule::compile(&readonly_plan).is_none());
    assert_eq!(
        evaluate_active(&readonly_plan, 5, due, read_map(&map)).unwrap_err(),
        EvalError::ReadOnlyField {
            field: FieldKey::from_address(&read_only)
        }
    );

    let bool_target = always(vec![step_action(
        write.clone(),
        Expr::Const(ConstValue::Bool(true)),
        Expr::Const(ConstValue::I32(1)),
    )]);
    assert!(PrecompiledRule::compile(&bool_target).is_none());
    assert!(matches!(
        evaluate_active(&bool_target, 5, due, read_map(&map)).unwrap_err(),
        EvalError::TypeMismatch { .. }
    ));

    let host_request = always(vec![ActionPlan::HostRequest {
        op: "lab:settle".to_string(),
        version: 1,
        rule_id: "test:always".to_string(),
        phase: RulePhase::EngineSimulate,
        argument: HostRequestArgument::PositiveI32(3),
    }]);
    assert!(PrecompiledRule::compile(&host_request).is_some());
    let request_result = evaluate_active(&host_request, 5, due, read_map(&map)).unwrap();
    assert_eq!(request_result.writes.len(), 0);
    assert_eq!(request_result.requests.len(), 1);
    assert_eq!(request_result.requests[0].op, "lab:settle");
}

#[test]
fn malformed_plans_are_rejected_and_boundaries_hold() {
    let write = i32_rw(THERMAL, 1);
    let empty = RulePlan {
        id: "test:empty".to_string(),
        phase: RulePhase::EngineSimulate,
        priority: 0,
        query: QueryPlan { all: Vec::new() },
        when: Vec::new(),
        trigger: TriggerPlan::Interval { ticks: 1 },
        actions: Vec::new(),
    };
    let compiled = PrecompiledRule::compile(&empty).unwrap();
    let map = BTreeMap::new();
    assert_equiv(&empty, &compiled, 1, None, &map);
    let result = compiled.evaluate_active(1, None, read_map(&map)).unwrap();
    assert_eq!(result.next, Some(Active::Due(2)));
    assert!(result.writes.is_empty());

    let mut max_interval = empty.clone();
    max_interval.trigger = TriggerPlan::Interval { ticks: MAX_TICKS };
    let compiled = PrecompiledRule::compile(&max_interval).unwrap();
    assert_equiv(&max_interval, &compiled, 1, None, &map);
    assert_eq!(
        compiled
            .evaluate_active(1, None, read_map(&map))
            .unwrap()
            .next,
        Some(Active::Due(1 + u64::from(MAX_TICKS)))
    );

    let mismatch = RulePlan {
        id: "test:mismatch".to_string(),
        phase: RulePhase::EngineSimulate,
        priority: 0,
        query: QueryPlan { all: Vec::new() },
        when: vec![ConditionPlan::Eq {
            left: Expr::Field(i32_rw(THERMAL, 1)),
            right: Expr::Const(ConstValue::Bool(true)),
        }],
        trigger: TriggerPlan::OnEnter,
        actions: Vec::new(),
    };
    assert!(PrecompiledRule::compile(&mismatch).is_none());

    let first = address(THERMAL, 1, ValueType::I32, Access::ReadWrite, None, None);
    let second = address(
        THERMAL,
        1,
        ValueType::I32,
        Access::ReadWrite,
        None,
        Some(10),
    );
    let duplicate_key = RulePlan {
        id: "test:duplicate".to_string(),
        phase: RulePhase::EngineSimulate,
        priority: 0,
        query: QueryPlan { all: Vec::new() },
        when: vec![ConditionPlan::Eq {
            left: Expr::Field(first),
            right: Expr::Field(second),
        }],
        trigger: TriggerPlan::OnEnter,
        actions: Vec::new(),
    };
    assert!(PrecompiledRule::compile(&duplicate_key).is_none());

    let bounded = address(
        THERMAL,
        1,
        ValueType::I32,
        Access::ReadWrite,
        Some(100),
        Some(200),
    );
    let boundary = RulePlan {
        id: "test:boundary".to_string(),
        phase: RulePhase::EngineSimulate,
        priority: 0,
        query: QueryPlan { all: Vec::new() },
        when: Vec::new(),
        trigger: TriggerPlan::OnEnter,
        actions: vec![step_action(
            bounded,
            Expr::Const(ConstValue::I32(200)),
            Expr::Const(ConstValue::I32(100)),
        )],
    };
    let compiled = PrecompiledRule::compile(&boundary).unwrap();
    let mut values = BTreeMap::new();
    values.insert(key(THERMAL, 1), FieldValue::I32(100));
    assert_equiv(&boundary, &compiled, 1, None, &values);
    values.insert(key(THERMAL, 1), FieldValue::I32(200));
    assert_equiv(&boundary, &compiled, 1, Some(Active::Entered), &values);

    let extreme = always_plan(vec![step_action(
        i32_rw(THERMAL, 1),
        Expr::Const(ConstValue::I32(i32::MAX)),
        Expr::Const(ConstValue::I32(i32::MAX)),
    )]);
    let compiled = PrecompiledRule::compile(&extreme).unwrap();
    let mut extremes = BTreeMap::new();
    extremes.insert(key(THERMAL, 1), FieldValue::I32(i32::MIN));
    assert_equiv(&extreme, &compiled, 1, None, &extremes);
    extremes.insert(key(THERMAL, 1), FieldValue::I32(i32::MAX));
    assert_equiv(&extreme, &compiled, 1, None, &extremes);
    assert_eq!(write.component_id, StableTypeId::new(THERMAL));
}

fn always_plan(actions: Vec<ActionPlan>) -> RulePlan {
    RulePlan {
        id: "test:always".to_string(),
        phase: RulePhase::EngineSimulate,
        priority: 0,
        query: QueryPlan { all: Vec::new() },
        when: Vec::new(),
        trigger: TriggerPlan::Interval { ticks: 1 },
        actions,
    }
}

#[test]
fn reusable_scratch_resets_between_subjects() {
    let plan = fixture_plan();
    let compiled = PrecompiledRule::compile(&plan).unwrap();
    let mut scratch = compiled.scratch();
    let subjects = [
        fixture_map(20_000, 20_500, 250, true),
        fixture_map(20_500, 20_000, 500, true),
        fixture_map(1, 2, 1, false),
        fixture_map(-10, 10, 5, true),
    ];
    for map in &subjects {
        let expected = evaluate_active(&plan, 6, Some(Active::Due(6)), read_map(map));
        let actual =
            compiled.evaluate_active_cached(6, Some(Active::Due(6)), read_map(map), &mut scratch);
        assert_eq!(actual, expected);
    }
    let missing = BTreeMap::new();
    let expected = evaluate_active(&plan, 6, Some(Active::Due(6)), read_map(&missing));
    let actual =
        compiled.evaluate_active_cached(6, Some(Active::Due(6)), read_map(&missing), &mut scratch);
    assert_eq!(actual, expected);
}

fn incubator_preflight() -> crate::modding::Api4Preflight {
    preflight_api4(&[
        ManifestInput::trusted_engine("engine/mod.json", ENGINE_MANIFEST),
        ManifestInput::new("lab/mod.json", LAB_MANIFEST),
    ])
    .expect("incubator preflight")
}

fn compile_incubator(rules: &str, capabilities: &RuleCapabilities) -> CompiledSimulation {
    incubator_preflight()
        .compile_simulation(
            &[
                DeclarationFile::new("engine", "data/identity.jsonc", ENGINE_IDENTITY),
                DeclarationFile::new("lab", "data/components.jsonc", LAB_COMPONENTS),
                DeclarationFile::new("lab", "data/prototypes.jsonc", LAB_PROTOTYPES),
            ],
            &[DeclarationFile::new("lab", "rules/heat.jsonc", rules)],
            &[DeclarationFile::new(
                "lab",
                "views/thermal.jsonc",
                LAB_VIEWS,
            )],
            &HostAuthorization::with_stable_entity_id(),
            capabilities,
        )
        .expect("compile incubator")
}

#[derive(Debug, PartialEq, Eq)]
struct Trace {
    tick: u64,
    fault: Option<crate::simulation::RuntimeFault>,
    dues: Vec<(u64, String, u64)>,
    entered: Vec<(u64, bool)>,
    values: Vec<(u64, i32, i32, bool, i32)>,
}

#[derive(Component)]
struct TableMarker;

#[derive(Component)]
struct ExcludedMarker;

fn build_world(
    simulation: CompiledSimulation,
    budget: Budget,
    reference: bool,
    entities: usize,
) -> (App, DynamicWorld, Vec<Entity>) {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    DynamicWorld::register_query_exclusion_marker::<ExcludedMarker>(app.world_mut());
    if reference {
        app.insert_resource(ReferenceWorld);
    }
    let dynamic = install(&mut app, simulation, budget).expect("install test world");
    app.finish();
    app.cleanup();
    app.world_mut()
        .init_resource::<crate::identity::StableIdAllocator>();
    app.world_mut()
        .resource_mut::<crate::identity::StableIdAllocator>()
        .restore(entities as u64 + 1);
    let mut spawned = Vec::with_capacity(entities);
    for index in 0..entities {
        let entity = app.world_mut().spawn(StableEntityId(index as u64 + 1)).id();
        assert!(dynamic
            .add_component(app.world_mut(), entity, StableTypeId::new(THERMAL))
            .unwrap());
        assert!(dynamic
            .add_component(app.world_mut(), entity, StableTypeId::new(HEATER))
            .unwrap());
        if index % 2 == 1 {
            dynamic
                .write_field(
                    app.world_mut(),
                    entity,
                    StableTypeId::new(HEATER),
                    FieldId::new(1),
                    FieldValue::Bool(false),
                )
                .unwrap();
        }
        spawned.push(entity);
    }
    (app, dynamic, spawned)
}

fn capture_trace(world: &World, dynamic: &DynamicWorld, entities: &[Entity]) -> Trace {
    let simulation = state(world).expect("state installed");
    let mut entered = Vec::new();
    let mut values = Vec::new();
    for &entity in entities {
        let stable = world
            .get_entity(entity)
            .expect("entity alive")
            .get::<StableEntityId>()
            .copied()
            .expect("stable id")
            .0;
        entered.push((stable, simulation.entered(stable, HEAT_RULE)));
        let current = match dynamic
            .read_field(world, entity, StableTypeId::new(THERMAL), FieldId::new(1))
            .unwrap()
        {
            DynamicValue::I32(value) => value,
            other => panic!("current_mc type {other:?}"),
        };
        let target = match dynamic
            .read_field(world, entity, StableTypeId::new(THERMAL), FieldId::new(2))
            .unwrap()
        {
            DynamicValue::I32(value) => value,
            other => panic!("target_mc type {other:?}"),
        };
        let enabled = match dynamic
            .read_field(world, entity, StableTypeId::new(HEATER), FieldId::new(1))
            .unwrap()
        {
            DynamicValue::Bool(value) => value,
            other => panic!("enabled type {other:?}"),
        };
        let step = match dynamic
            .read_field(world, entity, StableTypeId::new(HEATER), FieldId::new(2))
            .unwrap()
        {
            DynamicValue::I32(value) => value,
            other => panic!("step_mc type {other:?}"),
        };
        values.push((stable, current, target, enabled, step));
    }
    Trace {
        tick: simulation.tick(),
        fault: simulation.fault().cloned(),
        dues: simulation
            .dues()
            .map(|(stable, rule, due)| (stable, rule.to_string(), due))
            .collect(),
        entered,
        values,
    }
}

#[test]
fn jit_matches_reference_schedule() {
    let simulation = compile_incubator(LAB_RULES, &RuleCapabilities::with_core_ops());
    let identity = simulation.simulation_identity_bytes();
    let compiled_rule =
        PrecompiledRule::compile(simulation.rules().rule(HEAT_RULE).expect("heat rule"))
            .expect("heat rule supported");
    assert_eq!(compiled_rule.slot_count(), 4);
    assert_eq!(simulation.simulation_identity_bytes(), identity);

    let (mut reference, reference_dynamic, reference_entities) =
        build_world(simulation.clone(), Budget::default(), true, 128);
    let (mut candidate, candidate_dynamic, candidate_entities) =
        build_world(simulation.clone(), Budget::default(), false, 128);
    assert_eq!(crate::simulation::jit_rule_count(candidate.world()), 1);
    let mut trajectory = Vec::new();
    assert_eq!(simulation.simulation_identity_bytes(), identity);

    for tick in 1..=12u64 {
        if tick == 7 {
            pause(reference.world_mut());
            pause(candidate.world_mut());
            reference.world_mut().run_schedule(FixedUpdate);
            candidate.world_mut().run_schedule(FixedUpdate);
            assert_eq!(
                capture_trace(reference.world(), &reference_dynamic, &reference_entities),
                capture_trace(candidate.world(), &candidate_dynamic, &candidate_entities)
            );
            resume(reference.world_mut());
            resume(candidate.world_mut());
        }
        reference.world_mut().run_schedule(FixedUpdate);
        candidate.world_mut().run_schedule(FixedUpdate);
        let snapshot = |app: &App| {
            crate::simulation::runtime::capture(app.world())
                .unwrap()
                .encode()
                .unwrap()
        };
        let bytes = snapshot(&candidate);
        assert_eq!(
            bytes,
            snapshot(&reference),
            "canonical snapshot at tick {tick}"
        );
        trajectory.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        trajectory.extend_from_slice(&bytes);
        assert_eq!(
            capture_trace(reference.world(), &reference_dynamic, &reference_entities),
            capture_trace(candidate.world(), &candidate_dynamic, &candidate_entities),
            "tick {tick}"
        );
    }
    let reference_trace = capture_trace(reference.world(), &reference_dynamic, &reference_entities);
    assert_eq!(crate::simulation::column_commits(candidate.world()), 11);
    assert_eq!(reference_trace.tick, 12);
    assert_eq!(reference_trace.fault, None);
    assert!(reference_trace
        .values
        .iter()
        .any(|(stable, current, ..)| { *stable == 1 && *current == 20_500 }));
    let candidate_trace = capture_trace(candidate.world(), &candidate_dynamic, &candidate_entities);
    assert_eq!(candidate_trace, reference_trace);
    if let Some(path) = std::env::var_os("VOXELDUSTRY_JIT_TRAJECTORY") {
        std::fs::write(path, trajectory).unwrap();
    }
}

#[test]
fn direct_query_matches_reference_across_trace_and_table_order_changes() {
    use crate::simulation::RuleTrace;
    let simulation = compile_incubator(LAB_RULES, &RuleCapabilities::with_core_ops());
    let mut reference = build_world(simulation.clone(), Budget::default(), true, 5);
    let mut candidate = build_world(simulation, Budget::default(), false, 5);
    for tick in 1..=13 {
        for (app, _, entities) in [&mut reference, &mut candidate] {
            let world = app.world_mut();
            match tick {
                3 => world.resource_mut::<RuleTrace>().enable_with_capacity(64),
                5 => world.resource_mut::<RuleTrace>().disable(),
                6 => {
                    // 倒置查询中的稳定 ID 顺序，且已有主体计时即将到期。
                    world.entity_mut(entities[0]).insert(StableEntityId(5));
                    world.entity_mut(entities[4]).insert(StableEntityId(1));
                }
                _ => {}
            }
            world.run_schedule(FixedUpdate);
            assert_eq!(state(world).unwrap().tick(), tick);
        }
        assert_eq!(
            capture_trace(reference.0.world(), &reference.1, &reference.2),
            capture_trace(candidate.0.world(), &candidate.1, &candidate.2)
        );
        let records = candidate.0.world().resource::<RuleTrace>().records();
        if tick == 3 {
            assert!(!records.is_empty());
        }
        assert_eq!(
            reference.0.world().resource::<RuleTrace>().records(),
            records
        );
    }
}

#[test]
fn direct_query_matches_reference_across_markers_and_exclusion() {
    let simulation = compile_incubator(LAB_RULES, &RuleCapabilities::with_core_ops());
    let mut reference = build_world(simulation.clone(), Budget::default(), true, 5);
    let mut candidate = build_world(simulation, Budget::default(), false, 5);
    for (app, _, entities) in [&mut reference, &mut candidate] {
        let world = app.world_mut();
        world.entity_mut(entities[0]).insert(TableMarker);
        world.entity_mut(entities[2]).insert(ExcludedMarker);
    }
    for tick in 1..=12 {
        for (app, _, entities) in [&mut reference, &mut candidate] {
            let world = app.world_mut();
            match tick {
                4 => {
                    world.entity_mut(entities[0]).remove::<TableMarker>();
                }
                7 => {
                    world.entity_mut(entities[0]).insert(TableMarker);
                }
                _ => {}
            }
            world.run_schedule(FixedUpdate);
            assert_eq!(state(world).unwrap().tick(), tick);
        }
        assert_eq!(
            capture_trace(reference.0.world(), &reference.1, &reference.2),
            capture_trace(candidate.0.world(), &candidate.1, &candidate.2),
            "tick {tick}"
        );
    }
    let reference_trace = capture_trace(reference.0.world(), &reference.1, &reference.2);
    assert!(reference_trace.dues.iter().all(|(stable, ..)| *stable != 3));
    assert!(reference_trace
        .entered
        .iter()
        .all(|(stable, entered)| *stable != 3 || !*entered));
    assert!(reference_trace
        .values
        .iter()
        .any(|(stable, current, ..)| *stable == 3 && *current == 20_000));
    assert!(reference_trace
        .values
        .iter()
        .any(|(stable, current, ..)| *stable == 1 && *current == 20_500));
}

#[test]
fn adding_a_fixed_system_restores_the_commit_barrier() {
    use crate::simulation::runtime::{immediate_commits, RuntimeSet};
    use bevy::ecs::schedule::IntoScheduleConfigs;
    let simulation = compile_incubator(LAB_RULES, &RuleCapabilities::with_core_ops());
    let (mut app, dynamic, entities) = build_world(simulation, Budget::default(), false, 128);
    for _ in 0..5 {
        app.world_mut().run_schedule(FixedUpdate);
    }
    assert_eq!(immediate_commits(app.world()), 4);
    let entity = entities[0];
    let reader = dynamic.clone();
    app.add_systems(
        FixedUpdate,
        (move |world: &mut World| {
            assert_eq!(
                reader
                    .read_field(world, entity, StableTypeId::new(THERMAL), FieldId::new(1))
                    .unwrap(),
                DynamicValue::I32(20_000)
            );
        })
        .after(RuntimeSet::SimulateEvaluate)
        .before(RuntimeSet::SimulateCommit),
    );
    app.world_mut().run_schedule(FixedUpdate);
    assert_eq!(immediate_commits(app.world()), 4);
    assert_eq!(
        dynamic
            .read_field(
                app.world(),
                entity,
                StableTypeId::new(THERMAL),
                FieldId::new(1)
            )
            .unwrap(),
        DynamicValue::I32(20_250)
    );
}

#[test]
fn cached_columns_detect_same_count_membership_changes_and_reentry() {
    let simulation = compile_incubator(LAB_RULES, &RuleCapabilities::with_core_ops());
    let mut reference = build_world(simulation.clone(), Budget::default(), true, 128);
    let mut candidate = build_world(simulation, Budget::default(), false, 128);
    for tick in 1..=15 {
        for (app, dynamic, entities) in [&mut reference, &mut candidate] {
            if matches!(tick, 3 | 5) {
                for (i, enabled) in [(0, tick == 5), (1, tick == 3)] {
                    dynamic
                        .write_field(
                            app.world_mut(),
                            entities[i],
                            StableTypeId::new(HEATER),
                            FieldId::new(1),
                            FieldValue::Bool(enabled),
                        )
                        .unwrap();
                }
            }
            if tick == 4 {
                dynamic
                    .write_field(
                        app.world_mut(),
                        entities[126],
                        StableTypeId::new(THERMAL),
                        FieldId::new(2),
                        FieldValue::I32(19_999),
                    )
                    .unwrap();
            }
            app.world_mut().run_schedule(FixedUpdate);
        }
        assert_eq!(
            capture_trace(reference.0.world(), &reference.1, &reference.2),
            capture_trace(candidate.0.world(), &candidate.1, &candidate.2)
        );
    }
}

#[test]
fn column_interval_preserves_mixed_deadlines_and_budget_faults() {
    let simulation = compile_incubator(LAB_RULES, &RuleCapabilities::with_core_ops());
    for limit in [31, 64] {
        let budget = Budget::new(64, 64, limit);
        let mut reference = build_world(simulation.clone(), budget, true, 64);
        let mut candidate = build_world(simulation.clone(), budget, false, 64);
        for tick in 1..=8 {
            for (app, dynamic, entities) in [&mut reference, &mut candidate] {
                if limit == 64 && tick == 3 {
                    dynamic
                        .write_field(
                            app.world_mut(),
                            entities[1],
                            StableTypeId::new(HEATER),
                            FieldId::new(1),
                            FieldValue::Bool(true),
                        )
                        .unwrap();
                }
                app.world_mut().run_schedule(FixedUpdate);
            }
            assert_eq!(
                capture_trace(reference.0.world(), &reference.1, &reference.2),
                capture_trace(candidate.0.world(), &candidate.1, &candidate.2)
            );
        }
        assert_eq!(
            crate::simulation::column_commits(candidate.0.world()),
            if limit == 31 { 5 } else { 2 }
        );
        assert_eq!(
            state(candidate.0.world()).unwrap().fault().is_some(),
            limit == 31
        );
    }
}

#[test]
fn budget_fault_and_compiled_host_request_match_reference() {
    let simulation = compile_incubator(LAB_RULES, &RuleCapabilities::with_core_ops());
    let budget = Budget::new(16, 16, 1);
    // 3 个主体中 2 个启用，到期步产生 2 条命令，超过上限 1。
    let (mut reference, reference_dynamic, reference_entities) =
        build_world(simulation.clone(), budget, true, 3);
    let (mut candidate, candidate_dynamic, candidate_entities) =
        build_world(simulation, budget, false, 3);
    for _ in 0..6 {
        reference.world_mut().run_schedule(FixedUpdate);
        candidate.world_mut().run_schedule(FixedUpdate);
    }
    let reference_trace = capture_trace(reference.world(), &reference_dynamic, &reference_entities);
    let candidate_trace = capture_trace(candidate.world(), &candidate_dynamic, &candidate_entities);
    assert_eq!(candidate_trace, reference_trace);
    assert!(matches!(
        reference_trace.fault,
        Some(crate::simulation::RuntimeFault::BudgetExceeded {
            stage: crate::simulation::RuntimeStage::Evaluate,
            resource: "commands",
            limit: 1,
            ..
        })
    ));

    const REQUEST_RULE: &str = r#"{
      "schema": 2,
      "definitions": [
        {
          "id": "lab:req",
          "phase": "engine:simulate",
          "priority": 0,
          "query": { "all": ["lab:thermal"] },
          "when": { "all": [{
            "op": "core:lte",
            "left": { "field": "lab:thermal.current_mc" },
            "right": 20500
          }] },
          "trigger": { "kind": "on_enter" },
          "actions": [{ "op": "lab:settle", "amount": 3 }]
        }
      ],
      "overrides": []
    }"#;
    let mut capabilities = RuleCapabilities::with_core_ops();
    capabilities
        .register_host_request(HostRequestCapability::new(
            "lab:settle",
            1,
            "lab:req",
            [RulePhase::EngineSimulate],
            HostRequestShape::PositiveI32Amount,
        ))
        .unwrap();
    let request_simulation = compile_incubator(REQUEST_RULE, &capabilities);
    assert!(
        PrecompiledRule::compile(request_simulation.rules().rule("lab:req").unwrap()).is_some()
    );
    let (mut app, _dynamic, _entities) =
        build_world(request_simulation, Budget::default(), false, 1);
    assert_eq!(crate::simulation::jit_rule_count(app.world()), 1);
    app.world_mut().run_schedule(FixedUpdate);
    let simulation_state = state(app.world()).unwrap();
    assert_eq!(simulation_state.tick(), 1);
    assert!(simulation_state.entered(1, "lab:req"));
    let output: &HostRequestOutput = requests(app.world()).unwrap();
    assert_eq!(output.simulate().len(), 1);
    assert_eq!(output.simulate()[0].op, "lab:settle");
    assert_eq!(
        output.simulate()[0].argument,
        HostRequestArgument::PositiveI32(3)
    );
}
