//! 独立的 PreCombat 快照基准；不改变生产调度、预算和存档。
use super::*;
use game_engine::rules::{Action, Attribute, Trigger};
use std::sync::OnceLock;

const WIDTH: usize = 8;
const HUNGER_RULES: usize = 2;
const NOW: u64 = 61;

#[derive(Clone, Copy, Debug)]
enum Mode {
    Direct,
    FullScan,
    Serial,
    PerRule,
    Auto,
}

fn fixture() -> PreparedRules {
    let builtin = source::builtin(true).unwrap();
    let starvation = &builtin.rules()[builtin.rule_id("core:starvation").unwrap()];
    let rules = (0..WIDTH)
        .map(|i| {
            let mut r = starvation.clone();
            r.id = format!("bench:damage_{i}");
            if i >= HUNGER_RULES {
                r.when.attribute = Attribute::Health;
            }
            r.when.lte = i as i32;
            r.trigger = Trigger::Interval {
                ticks: 60 + i as u32,
            };
            r
        })
        .collect();
    PreparedRules::new(Program::compile(rules).unwrap(), true)
}

fn groups(mode: Mode, rules: &PreparedRules) -> Vec<Vec<usize>> {
    match mode {
        Mode::PerRule => (0..WIDTH).map(|i| vec![i]).collect(),
        Mode::Auto => rules
            .plan()
            .batches()
            .iter()
            .map(|batch| {
                batch
                    .rules
                    .iter()
                    .map(|id| rules.program.rule_id(id).unwrap())
                    .collect()
            })
            .collect(),
        _ => vec![(0..WIDTH).collect()],
    }
}

#[derive(Clone, Copy)]
struct Row {
    id: usize,
    hunger: i32,
    hp: i32,
    due: [u64; WIDTH],
}

#[derive(Resource)]
struct Snapshot {
    rows: Vec<Row>,
    dirty: Vec<usize>,
    slots: Vec<OnceLock<Vec<Delta>>>,
}

impl Snapshot {
    // 每个样本独立。轮换时旧 ID 已移除，新 ID 没有继承计时器。
    fn prepare(&mut self, load: Load, sample: usize) {
        let n = self.rows.len();
        let width = match load {
            Load::Idle => 0,
            Load::Change => n / 100,
            Load::Churn => n / 10,
            Load::Due => n,
        };
        self.dirty.clear();
        for (i, row) in self.rows.iter_mut().enumerate() {
            let changed = (i + sample * width) % n < width;
            let exiting = changed && load == Load::Change && sample % 2 == 1;
            *row = Row {
                id: i + 1 + if changed && load == Load::Churn { n } else { 0 },
                hunger: if changed && !exiting { 0 } else { 8 },
                hp: 10,
                due: if load == Load::Due || exiting {
                    std::array::from_fn(|j| if j < HUNGER_RULES { NOW + j as u64 } else { 0 })
                } else {
                    [0; WIDTH]
                },
            };
            if changed {
                self.dirty.push(i);
            }
        }
    }

    fn merge(&mut self, budget: usize) -> Result<usize, usize> {
        let mut changes = Vec::new();
        for slot in &mut self.slots {
            changes.extend(slot.take().unwrap());
        }
        let commands = changes.iter().filter(|d| d.damage != 0).count();
        if commands > budget {
            return Err(commands);
        }
        // 同优先级，规则下标按全名升序。
        changes.sort_unstable_by_key(|d| (d.rule, self.rows[d.row].id));
        for d in changes {
            let row = &mut self.rows[d.row];
            row.due[d.rule] = d.next;
            row.hp -= d.damage;
        }
        Ok(commands)
    }
}

struct Delta {
    row: usize,
    rule: usize,
    next: u64,
    damage: i32,
}

fn schedule(mode: Mode, groups: Vec<Vec<usize>>) -> Schedule {
    let mut schedule = Schedule::default();
    for (slot, group) in groups.into_iter().enumerate() {
        schedule.add_systems(move |input: Res<Snapshot>, rules: Res<PreparedRules>| {
            let mut output = Vec::new();
            match mode {
                Mode::Direct => {
                    for (row, fact) in input.rows.iter().enumerate() {
                        for (rule, &old) in fact.due.iter().enumerate() {
                            let value = if rule < HUNGER_RULES {
                                fact.hunger
                            } else {
                                fact.hp
                            };
                            if value > rule as i32 {
                                if old != 0 {
                                    output.push(Delta {
                                        row,
                                        rule,
                                        next: 0,
                                        damage: 0,
                                    });
                                }
                            } else if old <= NOW {
                                output.push(Delta {
                                    row,
                                    rule,
                                    next: NOW + 60 + rule as u64,
                                    damage: i32::from(old == NOW),
                                });
                            }
                        }
                    }
                }
                _ => {
                    for &rule in &group {
                        let r = &rules.program.rules()[rule];
                        let Trigger::Interval { ticks } = r.trigger else {
                            unreachable!()
                        };
                        let [Action::Damage { amount }] = r.actions.as_slice() else {
                            unreachable!()
                        };
                        let mut visit = |row: usize| {
                            let fact = &input.rows[row];
                            let old = fact.due[rule];
                            let value = match r.when.attribute {
                                Attribute::Hunger => fact.hunger,
                                Attribute::Health => fact.hp,
                            };
                            let next = if value > r.when.lte {
                                0
                            } else if old > NOW {
                                old
                            } else {
                                NOW + u64::from(ticks)
                            };
                            if old != next {
                                output.push(Delta {
                                    row,
                                    rule,
                                    next,
                                    damage: if old == NOW && next != 0 { *amount } else { 0 },
                                });
                            }
                        };
                        if matches!(mode, Mode::FullScan) {
                            (0..input.rows.len()).for_each(visit);
                        } else {
                            for &row in &input.dirty {
                                visit(row);
                            }
                        }
                    }
                }
            }
            assert!(input.slots[slot].set(output).is_ok());
        });
    }
    schedule
}

fn percentiles(mut ns: Vec<u128>) -> [u128; 3] {
    ns.sort_unstable();
    [50, 95, 99].map(|p| ns[(ns.len() * p).div_ceil(100) - 1])
}

fn run(
    rules: &PreparedRules,
    mode: Mode,
    load: Load,
    n: usize,
    samples: usize,
    budget: usize,
) -> blake3::Hash {
    let groups = groups(mode, rules);
    let systems = groups.len();
    let mut graph = blake3::Hasher::new();
    graph.update(&rules.fingerprint());
    graph.update(format!("{mode:?}:{groups:?}:{budget}").as_bytes());
    let mut schedule = schedule(mode, groups);
    let mut world = World::new();
    world.insert_resource(rules.clone());
    world.insert_resource(Snapshot {
        rows: vec![
            Row {
                id: 0,
                hunger: 8,
                hp: 10,
                due: [0; WIDTH]
            };
            n
        ],
        dirty: Vec::new(),
        slots: (0..systems).map(|_| OnceLock::new()).collect(),
    });
    let mut total = Vec::with_capacity(samples);
    let mut eval = Vec::with_capacity(samples);
    let mut merge = Vec::with_capacity(samples);
    let mut digest = blake3::Hasher::new();
    let mut committed = 0;
    let mut allocations = 0;
    let mut rss = None;
    let expected = if load == Load::Due { n } else { 0 };
    for iteration in 0..=samples {
        world
            .resource_mut::<Snapshot>()
            .prepare(load, iteration.saturating_sub(1));
        let before = ALLOCS.load(Ordering::Relaxed);
        let start = Instant::now();
        schedule.run(&mut world);
        let split = Instant::now();
        let mut snapshot = world.resource_mut::<Snapshot>();
        let result = snapshot.merge(budget);
        let end = Instant::now();
        if iteration == 0 {
            continue;
        }
        allocations += ALLOCS.load(Ordering::Relaxed) - before;
        rss = rss.max(rss_kib());
        total.push((end - start).as_nanos());
        eval.push((split - start).as_nanos());
        merge.push((end - split).as_nanos());
        assert_eq!(
            result,
            if expected > budget {
                Err(expected)
            } else {
                Ok(expected)
            }
        );
        committed += result.unwrap_or_default();
        for row in &snapshot.rows {
            let hit = load == Load::Due && expected <= budget;
            assert_eq!(row.hp, 10 - i32::from(hit));
            digest.update(&(row.id as u64).to_le_bytes());
            digest.update(&row.hp.to_le_bytes());
            for (j, &due) in row.due.iter().enumerate() {
                let target = if j >= HUNGER_RULES || row.hunger == 8 {
                    0
                } else if load == Load::Due && !(hit && j == 0) {
                    NOW + j as u64
                } else {
                    NOW + 60 + j as u64
                };
                assert_eq!(due, target);
                digest.update(&due.to_le_bytes());
            }
        }
    }
    let checksum = digest.finalize();
    let rate = committed as f64 * 1e9 / total.iter().sum::<u128>().max(1) as f64;
    println!(
        "{mode:?} {load:?} n={n} samples={samples} threads={} systems={systems} program={:016x} \
         fingerprint={} budget={budget} reject={} total_ns={:?} eval_ns={:?} merge_ns={:?} \
         commands_per_s={rate:.1} allocs_per_step={:?} max_rss_kib={rss:?} checksum={checksum}",
        ComputeTaskPool::get().thread_num(),
        rules.program.fingerprint(),
        graph.finalize(),
        expected > budget,
        percentiles(total),
        percentiles(eval),
        percentiles(merge),
        COUNT.then_some(allocations as f64 / samples as f64)
    );
    checksum
}

fn compare(n: usize, samples: usize, load: Load, budget: usize) {
    ComputeTaskPool::get_or_init(|| TaskPoolBuilder::new().build());
    let rules = fixture();
    let reference = run(&rules, Mode::Direct, load, n, samples, budget);
    for mode in [Mode::FullScan, Mode::Serial, Mode::PerRule, Mode::Auto] {
        assert_eq!(
            run(&rules, mode, load, n, samples, budget),
            reference,
            "{mode:?}"
        );
    }
}

#[test]
fn small_comparison() {
    for load in [Load::Idle, Load::Change, Load::Churn, Load::Due] {
        compare(100, 2, load, 100);
    }
    compare(100, 1, Load::Due, 99);
}

#[test]
#[ignore = "独立调度对照，需独占运行"]
fn matrix() {
    let (samples, sizes) = settings();
    for n in sizes {
        for load in [Load::Idle, Load::Change, Load::Churn, Load::Due] {
            compare(n, samples, load, runtime::MAX_COMMANDS);
        }
        if n > runtime::MAX_COMMANDS {
            compare(n, samples, Load::Due, n);
        }
    }
}
