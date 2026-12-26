//! DTH1：小端定宽。每条记录按稳定 ID 升序，剩余延迟兼作投递标签：
//! 1 = Queued（序号占位为 0），0 = Sent（共享头部 producer ID）。
use super::*;
use std::collections::BTreeSet;

const MAGIC: &[u8; 4] = b"DTH1";
const HEADER: usize = 4 + 4 + 4 + 8 + 8 + 4;
const RECORD: usize = 8 + 8 + 1 + 8;
const MAX_ENTRIES: usize = 65_536;

fn encoded_len(n: usize) -> Result<usize, String> {
    if n > MAX_ENTRIES {
        return Err("too many pending deaths".into());
    }
    Ok(HEADER + n * RECORD)
}

fn take<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], String> {
    let (value, rest) = bytes
        .split_first_chunk::<N>()
        .ok_or("truncated death checkpoint")?;
    *bytes = rest;
    Ok(*value)
}

impl DeathCheckpoint {
    fn validate_disk(&self) -> Result<(), String> {
        ActorProducer::from_parts(self.producer).map_err(|e| e.to_string())?;
        if self.producer.id == u32::MAX || self.tick == u64::MAX {
            return Err("exhausted death producer ID or tick".into());
        }
        let mut sent = BTreeSet::new();
        let mut queued = 0u64;
        for (&id, record) in &self.entries {
            if id == 0 || id == u64::MAX || record.accepted == 0 {
                return Err(format!(
                    "invalid pending death identity or acceptance tick: {id}"
                ));
            }
            match record.delivery {
                Delivery::Queued if record.accepted == self.tick => queued += 1,
                Delivery::Sent(order)
                    if record.accepted < self.tick
                        && order.producer == self.producer.id
                        && order.sequence < self.producer.sequence
                        && sent.insert(order.sequence) => {}
                _ => return Err(format!("invalid death delivery: {id}")),
            }
        }
        if self.producer.sequence.checked_add(queued).is_none()
            || self.count.checked_add(self.entries.len() as u32).is_none()
        {
            return Err("pending deaths overflow sequence or count".into());
        }
        Ok(())
    }

    pub(crate) fn encode(&self) -> Result<Vec<u8>, String> {
        let len = encoded_len(self.entries.len())?;
        self.validate_disk()?;
        let mut out = Vec::with_capacity(len);
        out.extend_from_slice(MAGIC);
        out.extend(self.count.to_le_bytes());
        out.extend(self.producer.id.to_le_bytes());
        out.extend(self.producer.sequence.to_le_bytes());
        out.extend(self.tick.to_le_bytes());
        out.extend((self.entries.len() as u32).to_le_bytes());
        for (&id, record) in &self.entries {
            out.extend(id.to_le_bytes());
            out.extend(record.accepted.to_le_bytes());
            let (remaining, sequence) = match record.delivery {
                Delivery::Queued => (1, 0),
                Delivery::Sent(order) => (0, order.sequence),
            };
            out.push(remaining);
            out.extend(sequence.to_le_bytes());
        }
        Ok(out)
    }

    pub(crate) fn decode(mut bytes: &[u8]) -> Result<Self, String> {
        let len = bytes.len();
        if &take::<4>(&mut bytes)? != MAGIC {
            return Err("unknown death checkpoint version".into());
        }
        let count = u32::from_le_bytes(take(&mut bytes)?);
        let producer = ActorProducerParts::new(
            u32::from_le_bytes(take(&mut bytes)?),
            u64::from_le_bytes(take(&mut bytes)?),
        );
        let tick = u64::from_le_bytes(take(&mut bytes)?);
        let n = u32::from_le_bytes(take(&mut bytes)?) as usize;
        if len != encoded_len(n)? {
            return Err("death checkpoint length mismatch".into());
        }
        let mut entries = BTreeMap::new();
        let mut previous = 0;
        for _ in 0..n {
            let id = u64::from_le_bytes(take(&mut bytes)?);
            if id <= previous {
                return Err(format!("pending death IDs not strictly increasing: {id}"));
            }
            previous = id;
            let accepted = u64::from_le_bytes(take(&mut bytes)?);
            let [remaining] = take(&mut bytes)?;
            let sequence = u64::from_le_bytes(take(&mut bytes)?);
            let delivery = match remaining {
                1 if sequence == 0 => Delivery::Queued,
                0 => Delivery::Sent(ActorOrder {
                    producer: producer.id,
                    sequence,
                }),
                _ => return Err(format!("invalid death delay or sequence: {id}")),
            };
            entries.insert(id, PendingDeath { accepted, delivery });
        }
        let checkpoint = Self {
            count,
            producer,
            tick,
            entries,
        };
        checkpoint.validate_disk()?;
        Ok(checkpoint)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> DeathCheckpoint {
        DeathCheckpoint {
            count: 12,
            producer: ActorProducerParts::new(0, 3),
            tick: 9,
            entries: BTreeMap::from([
                (
                    7,
                    PendingDeath {
                        accepted: 9,
                        delivery: Delivery::Queued,
                    },
                ),
                (
                    42,
                    PendingDeath {
                        accepted: 4,
                        delivery: Delivery::Sent(ActorOrder {
                            producer: 0,
                            sequence: 0,
                        }),
                    },
                ),
            ]),
        }
    }

    #[test]
    fn round_trip_rebinds_markers_and_continues_producer() {
        let saved = sample();
        let bytes = saved.encode().unwrap();
        let restored = DeathCheckpoint::decode(&bytes).unwrap();
        assert_eq!(restored, saved);
        let mut world = World::new();
        let mut allocator = ExtensionIdAllocator::default();
        world.insert_resource(DeathProducer(ActorProducer::new(
            allocator.allocate_producer(),
        )));
        world.insert_resource(allocator);
        world.init_resource::<PendingDeaths>();
        world.spawn(StableEntityId(42));
        world.spawn(StableEntityId(7));
        restored.restore(&mut world).unwrap();
        assert_eq!(
            DeathCheckpoint::capture(&mut world)
                .unwrap()
                .encode()
                .unwrap(),
            bytes
        );
        assert_eq!(
            world
                .resource_mut::<DeathProducer>()
                .0
                .next_order()
                .sequence,
            3
        );
    }

    #[test]
    fn rejects_bad_framing_and_noncanonical_records() {
        let bytes = sample().encode().unwrap();
        for end in 0..bytes.len() {
            assert!(DeathCheckpoint::decode(&bytes[..end]).is_err());
        }
        let mut extra = bytes.clone();
        extra.push(0);
        assert!(DeathCheckpoint::decode(&extra).is_err());
        let mut oversized = bytes.clone();
        oversized[HEADER - 4..HEADER].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(DeathCheckpoint::decode(&oversized).is_err());
        for (offset, value) in [
            (3, b'2'),
            (HEADER, 0),
            (HEADER + RECORD, 7),
            (HEADER + RECORD, 6),
            (HEADER + 8, 8),
            (HEADER + 16, 2),
            (HEADER + 17, 1),
            (HEADER + RECORD + 8, 9),
            (HEADER + RECORD + 17, 3),
        ] {
            let mut bad = bytes.clone();
            bad[offset] = value;
            assert!(DeathCheckpoint::decode(&bad).is_err(), "offset {offset}");
        }
    }

    #[test]
    fn rejects_foreign_duplicate_or_exhausted_orders() {
        let mut saved = sample();
        saved.producer.id = 1;
        assert!(saved.encode().is_err());
        saved.producer = ActorProducerParts::new(0, u64::MAX);
        assert!(saved.encode().is_err());
        let mut saved = sample();
        saved.entries.insert(43, saved.entries[&42]);
        assert!(saved.encode().is_err());
        let mut bytes = sample().encode().unwrap();
        bytes[HEADER + 8] = 3;
        bytes[HEADER + 16] = 0;
        assert!(DeathCheckpoint::decode(&bytes).is_err());
    }
}
