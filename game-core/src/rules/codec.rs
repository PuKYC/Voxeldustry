//! v1: 固定宽度小端；数组及 UTF-8 字符串以 u32 长度开头。
//! FNV-1a 只用于本层兼容性检查。宿主负责整个世界的定义指纹和存档完整性。
use super::{planner::invalid, *};
use std::collections::{BTreeMap, BTreeSet};

const PROGRAM: &[u8] = b"core:program\x01core.fixed.v1\0";
const SCHEDULE: &[u8] = b"core:schedule\x01core.fixed.v1\0rules.total_order.v1\0";

fn fingerprint(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
    })
}

fn length(out: &mut Vec<u8>, n: usize) {
    out.extend(
        u32::try_from(n)
            .expect("bounded by compile or decode")
            .to_le_bytes(),
    );
}

fn name(out: &mut Vec<u8>, s: &str) {
    length(out, s.len());
    out.extend(s.as_bytes());
}

struct Reader<'a>(&'a [u8]);
impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let (head, rest) = self
            .0
            .split_at_checked(n)
            .ok_or_else(|| invalid("truncated payload"))?;
        self.0 = rest;
        Ok(head)
    }
    fn array<const N: usize>(&mut self) -> Result<[u8; N], Error> {
        Ok(self.take(N)?.try_into().unwrap())
    }
    fn byte(&mut self) -> Result<u8, Error> {
        Ok(self.array::<1>()?[0])
    }
    fn u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_le_bytes(self.array()?))
    }
    fn count(&mut self, max: usize) -> Result<usize, Error> {
        let n = self.u32()? as usize;
        if n > max {
            return Err(invalid(format!("length {n} exceeds {max}")));
        }
        Ok(n)
    }
    fn name(&mut self) -> Result<String, Error> {
        let n = self.count(129)?;
        std::str::from_utf8(self.take(n)?)
            .map(String::from)
            .map_err(|_| invalid("invalid UTF-8"))
    }
    fn phase(&mut self) -> Result<Phase, Error> {
        match self.byte()? {
            0 => Ok(Phase::PreCombat),
            1 => Ok(Phase::Reaction),
            _ => Err(invalid("unknown phase")),
        }
    }
    fn header(&mut self, expected: &[u8]) -> Result<(), Error> {
        if self.take(expected.len())? != expected {
            return Err(invalid("unsupported schema or host contract"));
        }
        Ok(())
    }
    fn end(self) -> Result<(), Error> {
        if !self.0.is_empty() {
            return Err(invalid("trailing bytes"));
        }
        Ok(())
    }
}

impl Program {
    pub fn canonical_bytes(&self) -> Vec<u8> {
        let mut out = PROGRAM.to_vec();
        length(&mut out, self.rules().len());
        for r in self.rules() {
            name(&mut out, &r.id);
            out.extend([r.enabled as u8, r.phase as u8]);
            out.extend(r.priority.to_le_bytes());
            out.push(r.when.attribute as u8);
            out.extend(r.when.lte.to_le_bytes());
            match r.trigger {
                Trigger::OnEnter => out.push(0),
                Trigger::Interval { ticks } => {
                    out.push(1);
                    out.extend(ticks.to_le_bytes());
                }
            }
            length(&mut out, r.actions.len());
            for a in &r.actions {
                match a {
                    Action::Damage { amount } => {
                        out.push(0);
                        out.extend(amount.to_le_bytes());
                    }
                    Action::RequestDeath => out.push(1),
                }
            }
        }
        out
    }

    pub fn fingerprint(&self) -> u64 {
        fingerprint(&self.canonical_bytes())
    }

    pub fn from_canonical_bytes(bytes: &[u8]) -> Result<Self, Error> {
        let mut input = Reader(bytes);
        input.header(PROGRAM)?;
        let mut rules = Vec::new();
        for _ in 0..input.count(MAX_RULES)? {
            let id = input.name()?;
            if rules.last().is_some_and(|r: &Rule| r.id >= id) {
                return Err(invalid("unordered rule ids"));
            }
            let enabled = match input.byte()? {
                0 => false,
                1 => true,
                _ => return Err(invalid("invalid enabled")),
            };
            let phase = input.phase()?;
            let priority = i16::from_le_bytes(input.array()?);
            let attribute = match input.byte()? {
                0 => Attribute::Health,
                1 => Attribute::Hunger,
                _ => return Err(invalid("unknown attribute")),
            };
            let lte = i32::from_le_bytes(input.array()?);
            let trigger = match input.byte()? {
                0 => Trigger::OnEnter,
                1 => Trigger::Interval {
                    ticks: input.u32()?,
                },
                _ => return Err(invalid("unknown trigger")),
            };
            let mut actions = Vec::new();
            for _ in 0..input.count(MAX_ACTIONS)? {
                actions.push(match input.byte()? {
                    0 => Action::Damage {
                        amount: i32::from_le_bytes(input.array()?),
                    },
                    1 => Action::RequestDeath,
                    _ => return Err(invalid("unknown action")),
                });
            }
            rules.push(Rule {
                id,
                enabled,
                phase,
                priority,
                when: Condition { attribute, lte },
                trigger,
                actions,
            });
        }
        input.end()?;
        Self::compile(rules)
    }
}

impl Node {
    fn encode(self, out: &mut Vec<u8>) {
        match self {
            Self::ObservePre => out.push(0),
            Self::Batch(id) => {
                out.push(1);
                out.extend(id.to_le_bytes());
            }
            Self::CommitDamage => out.push(2),
            Self::ApplyDamage => out.push(3),
            Self::ObserveHealth => out.push(4),
            Self::CommitDeath => out.push(5),
            Self::Cleanup => out.push(6),
        }
    }
    fn read(input: &mut Reader<'_>) -> Result<Self, Error> {
        Ok(match input.byte()? {
            0 => Self::ObservePre,
            1 => Self::Batch(input.u32()?),
            2 => Self::CommitDamage,
            3 => Self::ApplyDamage,
            4 => Self::ObserveHealth,
            5 => Self::CommitDeath,
            6 => Self::Cleanup,
            _ => return Err(invalid("unknown anchor")),
        })
    }
}

impl Plan {
    pub fn canonical_bytes(&self) -> Vec<u8> {
        self.encode_with_program_fingerprint(self.program_fingerprint)
    }

    /// 仅用于分模块差异报告：排除另行比较的程序指纹及其对尾部校验值的影响。
    /// 存档和网络传输仍使用绑定实际程序的 `canonical_bytes`。
    pub fn schedule_structure_bytes(&self) -> Vec<u8> {
        self.encode_with_program_fingerprint(0)
    }

    fn encode_with_program_fingerprint(&self, program_fingerprint: u64) -> Vec<u8> {
        let mut out = SCHEDULE.to_vec();
        out.extend(self.planner_version.to_le_bytes());
        out.extend(program_fingerprint.to_le_bytes());
        length(&mut out, self.batches.len());
        for b in &self.batches {
            out.extend(b.id.to_le_bytes());
            out.extend([b.phase as u8, self.kernels[&b.id] as u8, 1]); // kernel version
            length(&mut out, b.rules.len());
            for id in &b.rules {
                name(&mut out, id);
            }
        }
        length(&mut out, self.edges.len());
        for &(from, to) in &self.edges {
            from.encode(&mut out);
            to.encode(&mut out);
        }
        out.extend(fingerprint(&out).to_le_bytes());
        out
    }

    pub(super) fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let mut input = Reader(bytes);
        input.header(SCHEDULE)?;
        let planner_version = input.u32()?;
        if planner_version == 0 {
            return Err(invalid("zero planner version"));
        }
        let program_fingerprint = u64::from_le_bytes(input.array()?);
        let mut batches = Vec::new();
        let mut kernels = BTreeMap::new();
        let mut remaining = MAX_WATCHERS;
        for _ in 0..input.count(MAX_WATCHERS)? {
            let id = input.u32()?;
            if batches.last().is_some_and(|b: &Batch| b.id >= id) {
                return Err(invalid(format!("duplicate or unordered batch/{id}")));
            }
            let phase = input.phase()?;
            let kernel = match input.byte()? {
                0 => Kernel::HealthEnter,
                1 => Kernel::HealthInterval,
                2 => Kernel::HungerEnter,
                3 => Kernel::HungerInterval,
                tag => return Err(invalid(format!("batch/{id} unknown kernel {tag}"))),
            };
            if input.byte()? != 1 {
                return Err(invalid(format!("batch/{id} unknown kernel version")));
            }
            kernels.insert(id, kernel);
            let n = input.count(remaining)?;
            remaining -= n;
            let rules = (0..n).map(|_| input.name()).collect::<Result<_, _>>()?;
            batches.push(Batch { id, phase, rules });
        }
        let mut edges = BTreeSet::new();
        for _ in 0..input.count(2 * MAX_WATCHERS + 6)? {
            let edge = (Node::read(&mut input)?, Node::read(&mut input)?);
            if edges.last().is_some_and(|e| *e >= edge) {
                return Err(invalid("duplicate or unordered edge"));
            }
            edges.insert(edge);
        }
        let checksum = u64::from_le_bytes(input.array()?);
        input.end()?;
        if fingerprint(&bytes[..bytes.len() - 8]) != checksum {
            let expected = format!("{:016x}", fingerprint(&bytes[..bytes.len() - 8]));
            let actual = format!("{checksum:016x}");
            return Err(
                BuildDiagnostic::new(DiagnosticCode::PlanMismatch, "schedule checksum")
                    .with_expected(expected)
                    .with_actual(actual)
                    .into(),
            );
        }
        Ok(Self {
            planner_version,
            program_fingerprint,
            batches,
            kernels,
            edges,
            rule_to_batch: Vec::new(),
        })
    }
}

#[test]
fn s04_unknown_template_with_valid_checksum() {
    let rule = Rule {
        id: "p:one".into(),
        enabled: true,
        phase: Phase::PreCombat,
        priority: 0,
        when: Condition {
            attribute: Attribute::Health,
            lte: 0,
        },
        trigger: Trigger::OnEnter,
        actions: vec![Action::Damage { amount: 1 }],
    };
    let program = Program::compile(vec![rule]).unwrap();
    let bytes = plan_new(&program).canonical_bytes();
    // 跳过头、规划器版本、程序指纹、系统数、第一个系统 ID 和阶段。
    let kernel = SCHEDULE.len() + 4 + 8 + 4 + 4 + 1;
    for (offset, reason) in [
        (kernel, "unknown kernel 255"),
        (kernel + 1, "unknown kernel version"),
    ] {
        let mut bad = bytes.clone();
        bad[offset] = 255;
        let (body, checksum) = bad.split_at_mut(bytes.len() - 8);
        checksum.copy_from_slice(&fingerprint(body).to_le_bytes());
        let message = validate_saved(&bad, &program).unwrap_err().to_string();
        assert!(
            message.contains(&format!("R009_PLAN_INVALID batch/0 {reason}")),
            "{message}"
        );
    }
}
