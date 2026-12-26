//! 指南 §15：独立宿主。所有设备名、读取器和操作都留在这个测试里。
use game_engine::rules::{
    advance, planner_calls_on_current_thread, Active, Comparison, Compiled, Definition, RuleId,
    Trigger,
};
use serde::{Deserialize, Serialize};

#[derive(Default)]
struct Furnace {
    temperature: Option<i32>,
    running: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Deserialize)]
enum Fact {
    #[serde(rename = "factory:temperature")]
    Temperature,
}

impl Fact {
    fn read(self, furnace: &Furnace) -> Option<i32> {
        match self {
            Self::Temperature => furnace.temperature,
        }
    }
}

#[derive(Deserialize)]
enum Operation {
    #[serde(rename = "factory:stop")]
    Stop,
    #[serde(rename = "factory:alarm")]
    Alarm,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
enum Kernel {
    TemperatureEnterV1,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SafetyRule {
    id: String,
    priority: i16,
    fact: Fact,
    gte: i32,
    operation: Operation,
}

impl Definition for SafetyRule {
    type Fact = Fact;
    type Stage = ();
    type Kernel = Kernel;

    fn name(&self) -> &str {
        &self.id
    }
    fn enabled(&self) -> bool {
        true
    }
    fn stage(&self) {}
    fn priority(&self) -> i16 {
        self.priority
    }
    fn trigger(&self) -> Trigger {
        Trigger::OnEnter
    }
    fn action_count(&self) -> usize {
        1
    }
    fn required(&self) -> &[Fact] {
        std::slice::from_ref(&self.fact)
    }
    fn kernel(&self) -> Kernel {
        Kernel::TemperatureEnterV1
    }
    fn validate_binding(&self) -> Result<(), String> {
        match (&self.fact, &self.operation) {
            (Fact::Temperature, Operation::Stop | Operation::Alarm) => Ok(()),
        }
    }
}

fn compile() -> Compiled<SafetyRule> {
    let input = r#"[
        {"id":"factory:stop","priority":10,"fact":"factory:temperature","gte":800,"operation":"factory:stop"},
        {"id":"factory:alarm","priority":0,"fact":"factory:temperature","gte":800,"operation":"factory:alarm"}
    ]"#;
    Compiled::compile(serde_json::from_str(input).unwrap()).unwrap()
}

#[derive(Serialize, Deserialize)]
struct Batch {
    id: u32,
    kernel: Kernel,
    members: Vec<String>,
}

struct Host {
    program: Compiled<SafetyRule>,
    batches: Vec<Vec<RuleId>>,
    state: Vec<Option<Active>>,
    furnace: Furnace,
}

impl Host {
    fn open(saved: &[u8], entered: &[String], furnace: Furnace) -> Self {
        let program = compile();
        let frozen: Vec<Batch> = serde_json::from_slice(saved).unwrap();
        let assignment = program
            .restore_batches(
                frozen
                    .iter()
                    .map(|b| (b.id, (), b.kernel, b.members.as_slice())),
            )
            .unwrap();
        let batches = frozen
            .iter()
            .map(|b| {
                b.members
                    .iter()
                    .map(|name| {
                        let id = program.rule_id(name).unwrap();
                        assert_eq!(assignment[id], Some(b.id));
                        id
                    })
                    .collect()
            })
            .collect();
        let mut state = vec![None; program.rules().len()];
        for name in entered {
            state[program.rule_id(name).unwrap()] = Some(Active::Entered);
        }
        Self {
            program,
            batches,
            state,
            furnace,
        }
    }

    fn step(&mut self, tick: u64, temperature: Option<i32>) -> Vec<RuleId> {
        self.furnace.temperature = temperature;
        let mut commands = Vec::new();
        for batch in &self.batches {
            for &id in batch {
                let rule = &self.program.rules()[id];
                let matches = Comparison::Gte(rule.gte).matches(rule.fact.read(&self.furnace));
                let (next, fire) = advance(self.state[id], matches, rule.trigger(), tick).unwrap();
                self.state[id] = next;
                if fire {
                    commands.push(id);
                }
            }
        }
        commands.sort_unstable_by_key(|&id| self.program.command_key(id, (), 0));
        for &id in &commands {
            match self.program.rules()[id].operation {
                Operation::Stop => self.furnace.running = false,
                Operation::Alarm => assert!(!self.furnace.running, "必须先停机再报警"),
            }
        }
        commands
    }
}

#[test]
fn temperature_trip_uses_shared_compiler_planner_and_enter_state() {
    let program = compile();
    assert_eq!(program.watchers(Fact::Temperature), [1, 0]);
    let mut batches = Vec::new();
    program.plan_batches(32.try_into().unwrap(), |id, (), kernel, ids| {
        batches.push(Batch {
            id,
            kernel,
            members: ids.iter().map(|&i| program.rules()[i].id.clone()).collect(),
        });
    });
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].members, ["factory:alarm", "factory:stop"]);
    let saved = serde_json::to_vec(&batches).unwrap();
    let calls = planner_calls_on_current_thread();
    let mut host = Host::open(
        &saved,
        &[],
        Furnace {
            running: true,
            ..Default::default()
        },
    );
    assert!(host.step(1, Some(799)).is_empty());
    assert!(host.furnace.running);
    assert_eq!(host.step(2, Some(800)), [1, 0]);
    assert!(!host.furnace.running);
    let entered: Vec<_> = host
        .state
        .iter()
        .enumerate()
        .filter(|(_, s)| **s == Some(Active::Entered))
        .map(|(i, _)| host.program.rules()[i].id.clone())
        .collect();
    let mut host = Host::open(&saved, &entered, host.furnace);
    assert_eq!(planner_calls_on_current_thread(), calls);
    assert!(host.step(3, Some(801)).is_empty());
    assert!(host.step(4, Some(790)).is_empty());
    host.furnace.running = true;
    assert_eq!(host.step(5, Some(i32::MAX)), [1, 0]);
    assert!(!host.furnace.running);
    assert!(host.step(6, None).is_empty());
    assert_eq!(host.step(7, Some(800)), [1, 0]);
}
