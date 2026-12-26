use game_engine::actor::*;
use serde::{Deserialize, Serialize};

// 用位模式保留 f32 的精度和有符号零，不经过 JSON 浮点数。
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Attributes {
    values: Vec<(u32, u32, Option<u32>)>,
    modifiers: Vec<(u64, u32, Operation, i16)>,
    dirty: Vec<u32>,
}

#[derive(Serialize, Deserialize)]
enum Operation {
    Add(u32),
    AddPercent(u32),
    Multiply(u32),
    Override(u32),
}

impl From<ModifierOp> for Operation {
    fn from(op: ModifierOp) -> Self {
        match op {
            ModifierOp::Add(v) => Self::Add(v.to_bits()),
            ModifierOp::AddPercent(v) => Self::AddPercent(v.to_bits()),
            ModifierOp::Multiply(v) => Self::Multiply(v.to_bits()),
            ModifierOp::Override(v) => Self::Override(v.to_bits()),
        }
    }
}

impl From<Operation> for ModifierOp {
    fn from(op: Operation) -> Self {
        match op {
            Operation::Add(v) => Self::Add(f32::from_bits(v)),
            Operation::AddPercent(v) => Self::AddPercent(f32::from_bits(v)),
            Operation::Multiply(v) => Self::Multiply(f32::from_bits(v)),
            Operation::Override(v) => Self::Override(f32::from_bits(v)),
        }
    }
}

impl From<AttributeParts> for Attributes {
    fn from(parts: AttributeParts) -> Self {
        let mut values = Vec::new();
        for v in parts.values {
            values.push((
                v.id.index() as u32,
                v.base.to_bits(),
                v.current.map(f32::to_bits),
            ));
        }
        let mut modifiers = Vec::new();
        for m in parts.modifiers {
            modifiers.push((
                m.source.0,
                m.attribute.index() as u32,
                m.operation.into(),
                m.priority,
            ));
        }
        Self {
            values,
            modifiers,
            dirty: parts
                .dirty
                .into_iter()
                .map(|id| id.index() as u32)
                .collect(),
        }
    }
}

impl From<Attributes> for AttributeParts {
    fn from(a: Attributes) -> Self {
        let mut parts = Self::new();
        for (id, base, current) in a.values {
            parts.values.push(AttributeValueParts::new(
                AttributeId::from_raw(id),
                f32::from_bits(base),
                current.map(f32::from_bits),
            ));
        }
        for (source, id, operation, priority) in a.modifiers {
            parts.modifiers.push(
                AttributeModifierParts::new(
                    SourceToken(source),
                    AttributeId::from_raw(id),
                    operation.into(),
                )
                .priority(priority),
            );
        }
        parts.dirty = a.dirty.into_iter().map(AttributeId::from_raw).collect();
        parts
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Tags(Vec<(u64, Vec<u32>)>);

impl From<TagParts> for Tags {
    fn from(parts: TagParts) -> Self {
        let mut contributions = Vec::new();
        for c in parts.contributions {
            let tags = c.tags.into_iter().map(|id| id.index() as u32).collect();
            contributions.push((c.source.0, tags));
        }
        Self(contributions)
    }
}

impl From<Tags> for TagParts {
    fn from(tags: Tags) -> Self {
        let mut parts = Self::new();
        for (source, ids) in tags.0 {
            parts.contributions.push(TagContributionParts::new(
                SourceToken(source),
                ids.into_iter().map(TagId::from_raw),
            ));
        }
        parts
    }
}
