//! 各业务载荷的 GPF1 字节布局（实现引擎的 PackedPayload）。
//!
//! 字节布局知识在引擎的 packed 模块提供原语；这里只把「字段 -> 字节」接上。

use game_engine::presentation::packed::{
    put_bool, put_f32, put_u16, put_u32, put_u64, put_u8, PackedError, PackedPayload, Reader,
    MAX_TAGS,
};

use crate::input::actions::ActionId;

use std::collections::BTreeMap;

use super::{
    CustomPayload, ExtField, ExtValue, ExtensionPayload, InteractionHint, ModPayloadGroup,
    PresentationState, PresentedCamera, PresentedHealth, PresentedInputCaps, PresentedPrototype,
    PresentedVisibility, RawVoxelGroupPayload, RawVoxelPayload, VoxelTarget, MAX_EXT_FIELDS,
    MAX_EXT_TAGS, MAX_MOD_PAYLOAD_GROUPS,
};

impl PackedPayload for PresentationState {
    fn put_body(&self, out: &mut Vec<u8>) {
        put_u32(out, self.locomotion_state);
        put_u32(out, self.action_state);
        put_u32(out, self.overlay_tags.len() as u32);
        for tag in &self.overlay_tags {
            put_u32(out, *tag);
        }
    }

    fn write_pools(&self, _f: &mut Vec<f32>, i: &mut Vec<i64>) {
        i.push(i64::from(self.locomotion_state));
        i.push(i64::from(self.action_state));
        i.push(self.overlay_tags.len() as i64);
        for tag in &self.overlay_tags {
            i.push(i64::from(*tag));
        }
    }

    fn read_body(
        r: &mut Reader<'_>,
        _f: &mut Vec<f32>,
        i: &mut Vec<i64>,
    ) -> Result<(), PackedError> {
        let locomotion = r.u32()?;
        let action = r.u32()?;
        let count = r.u32()?;
        if count > MAX_TAGS {
            return Err(PackedError::TooManyTags);
        }
        i.push(i64::from(locomotion));
        i.push(i64::from(action));
        i.push(i64::from(count));
        for _ in 0..count {
            i.push(i64::from(r.u32()?));
        }
        Ok(())
    }

    fn from_pools(_f: &[f32], i: &[i64], _fo: usize, io: usize) -> Self {
        let count = i[io + 2] as usize;
        PresentationState {
            locomotion_state: i[io] as u32,
            action_state: i[io + 1] as u32,
            overlay_tags: i[io + 3..io + 3 + count]
                .iter()
                .map(|tag| *tag as u32)
                .collect(),
        }
    }
}

impl PackedPayload for PresentedHealth {
    fn put_body(&self, out: &mut Vec<u8>) {
        put_f32(out, self.current);
        put_f32(out, self.max);
    }

    fn write_pools(&self, f: &mut Vec<f32>, _i: &mut Vec<i64>) {
        f.push(self.current);
        f.push(self.max);
    }

    fn read_body(
        r: &mut Reader<'_>,
        f: &mut Vec<f32>,
        _i: &mut Vec<i64>,
    ) -> Result<(), PackedError> {
        f.push(r.f32()?);
        f.push(r.f32()?);
        Ok(())
    }

    fn from_pools(f: &[f32], _i: &[i64], fo: usize, _io: usize) -> Self {
        PresentedHealth {
            current: f[fo],
            max: f[fo + 1],
        }
    }
}

impl PackedPayload for PresentedCamera {
    fn put_body(&self, out: &mut Vec<u8>) {
        put_f32(out, self.yaw);
        put_f32(out, self.pitch);
    }

    fn write_pools(&self, f: &mut Vec<f32>, _i: &mut Vec<i64>) {
        f.push(self.yaw);
        f.push(self.pitch);
    }

    fn read_body(
        r: &mut Reader<'_>,
        f: &mut Vec<f32>,
        _i: &mut Vec<i64>,
    ) -> Result<(), PackedError> {
        f.push(r.f32()?);
        f.push(r.f32()?);
        Ok(())
    }

    fn from_pools(f: &[f32], _i: &[i64], fo: usize, _io: usize) -> Self {
        PresentedCamera {
            yaw: f[fo],
            pitch: f[fo + 1],
        }
    }
}

impl PackedPayload for PresentedVisibility {
    fn put_body(&self, out: &mut Vec<u8>) {
        put_bool(out, self.visible);
    }

    fn write_pools(&self, _f: &mut Vec<f32>, i: &mut Vec<i64>) {
        i.push(i64::from(self.visible as u8));
    }

    fn read_body(
        r: &mut Reader<'_>,
        _f: &mut Vec<f32>,
        i: &mut Vec<i64>,
    ) -> Result<(), PackedError> {
        i.push(i64::from(r.bool()? as u8));
        Ok(())
    }

    fn from_pools(_f: &[f32], i: &[i64], _io: usize, io: usize) -> Self {
        PresentedVisibility {
            visible: i[io] != 0,
        }
    }
}

impl PackedPayload for PresentedPrototype {
    fn put_body(&self, out: &mut Vec<u8>) {
        put_u32(out, self.0);
    }

    fn write_pools(&self, _f: &mut Vec<f32>, i: &mut Vec<i64>) {
        i.push(i64::from(self.0));
    }

    fn read_body(
        r: &mut Reader<'_>,
        _f: &mut Vec<f32>,
        i: &mut Vec<i64>,
    ) -> Result<(), PackedError> {
        i.push(i64::from(r.u32()?));
        Ok(())
    }

    fn from_pools(_f: &[f32], i: &[i64], _fo: usize, io: usize) -> Self {
        // 脏池 / 越界 offset 一律退化为 0，绝不 panic。
        PresentedPrototype(i.get(io).copied().unwrap_or(0) as u32)
    }
}

// ── 输入能力载荷：present u64 + available u64 + source u64 + local bool + look bool ──
//
// 载荷体（不含 kind 码）字节布局（小端）：
//   [0,8)    present     u64 LE
//   [8,16)   available   u64 LE
//   [16,24)  source      u64 LE
//   [24]     local       u8（0 / 1）
//   [25]     look        u8（0 / 1）
//
// SoA 池布局（write_pools 与 read_body 必须逐槽一致）：
//   i64 池依次 [present, available, source, local, look]，u64 一律按位 as i64。
impl PackedPayload for PresentedInputCaps {
    fn put_body(&self, out: &mut Vec<u8>) {
        put_u64(out, self.present);
        put_u64(out, self.available);
        put_u64(out, self.source);
        put_bool(out, self.local);
        put_bool(out, self.look);
    }

    fn write_pools(&self, _f: &mut Vec<f32>, i: &mut Vec<i64>) {
        i.push(self.present as i64);
        i.push(self.available as i64);
        i.push(self.source as i64);
        i.push(i64::from(self.local as u8));
        i.push(i64::from(self.look as u8));
    }

    fn read_body(
        r: &mut Reader<'_>,
        _f: &mut Vec<f32>,
        i: &mut Vec<i64>,
    ) -> Result<(), PackedError> {
        i.push(r.u64()? as i64);
        i.push(r.u64()? as i64);
        i.push(r.u64()? as i64);
        i.push(i64::from(r.bool()? as u8));
        i.push(i64::from(r.bool()? as u8));
        Ok(())
    }

    fn from_pools(_f: &[f32], i: &[i64], _fo: usize, io: usize) -> Self {
        // 脏池 / 越界 offset 一律退化为 default，绝不 panic。
        let (Some(io1), Some(io2), Some(io3), Some(io4)) = (
            io.checked_add(1),
            io.checked_add(2),
            io.checked_add(3),
            io.checked_add(4),
        ) else {
            return Self::default();
        };
        let (Some(present), Some(available), Some(source), Some(local), Some(look)) = (
            i.get(io).copied(),
            i.get(io1).copied(),
            i.get(io2).copied(),
            i.get(io3).copied(),
            i.get(io4).copied(),
        ) else {
            return Self::default();
        };
        Self {
            present: present as u64,
            available: available as u64,
            source: source as u64,
            local: local != 0,
            look: look != 0,
        }
    }
}

// ── 交互提示：action u32 / enabled u8(bool) / target u32 ──
//
// 载荷体顺序：action(u32 LE)、enabled(u8)、target(u32 LE)。
// SoA 池：i32 池依次 [action, enabled, target]（与 read_body 逐槽一致）。
impl PackedPayload for InteractionHint {
    fn put_body(&self, out: &mut Vec<u8>) {
        put_u32(out, self.action.0);
        put_bool(out, self.enabled);
        put_u32(out, u32::from(self.target));
    }

    fn write_pools(&self, _f: &mut Vec<f32>, i: &mut Vec<i64>) {
        i.push(i64::from(self.action.0));
        i.push(i64::from(self.enabled as u8));
        i.push(i64::from(self.target));
    }

    fn read_body(
        r: &mut Reader<'_>,
        _f: &mut Vec<f32>,
        i: &mut Vec<i64>,
    ) -> Result<(), PackedError> {
        i.push(i64::from(r.u32()?));
        i.push(i64::from(r.bool()? as u8));
        i.push(i64::from(r.u32()?));
        Ok(())
    }

    fn from_pools(_f: &[f32], i: &[i64], _io: usize, io: usize) -> Self {
        InteractionHint {
            action: ActionId(i[io] as u32),
            enabled: i[io + 1] != 0,
            target: i[io + 2] as u8,
        }
    }
}

// 体素目标：active(u8) + 世界原点和边向量（12 个 f32 LE）。
impl PackedPayload for VoxelTarget {
    fn put_body(&self, out: &mut Vec<u8>) {
        put_bool(out, self.active);
        for vector in [self.origin, self.edge_x, self.edge_y, self.edge_z] {
            for axis in vector {
                put_f32(out, axis);
            }
        }
    }

    fn write_pools(&self, f: &mut Vec<f32>, i: &mut Vec<i64>) {
        i.push(i64::from(self.active));
        for vector in [self.origin, self.edge_x, self.edge_y, self.edge_z] {
            f.extend_from_slice(&vector);
        }
    }

    fn read_body(
        r: &mut Reader<'_>,
        f: &mut Vec<f32>,
        i: &mut Vec<i64>,
    ) -> Result<(), PackedError> {
        i.push(i64::from(r.bool()?));
        for _ in 0..12 {
            f.push(r.f32()?);
        }
        Ok(())
    }

    fn from_pools(f: &[f32], i: &[i64], fo: usize, io: usize) -> Self {
        let vector = |offset: usize| [f[fo + offset], f[fo + offset + 1], f[fo + offset + 2]];
        Self {
            active: i[io] != 0,
            origin: vector(0),
            edge_x: vector(3),
            edge_y: vector(6),
            edge_z: vector(9),
        }
    }
}

// ── 原始体素载荷：byte_len u32 LE + lod u8 + skirt_mask u8 + byte_len 字节 ──
//
// 载荷体（不含 kind 码）字节布局：
//   [0,4)            byte_len   u32 LE
//   [4]              lod        u8
//   [5]              skirt_mask u8（6 bit，ExternalPlane 顺序；0 = 无裙边）
//   [6,6+byte_len)   byte_len 个原始体素字节
//
// SoA 池布局（write_pools 与 read_body 必须逐槽一致）：
//   i32 池依次 [lod, skirt_mask, byte_len, chunk_count, chunk...]，
//   其中 chunk_count = ceil(byte_len / 8)，每 chunk 是 8 字节小端打包的 u64
//   （尾部补零）再 as i64。绝不 1 byte 占 1 个 i64。
impl PackedPayload for RawVoxelPayload {
    fn put_body(&self, out: &mut Vec<u8>) {
        put_u32(out, self.blocks.len() as u32);
        put_u8(out, self.lod);
        put_u8(out, self.skirt_mask);
        out.extend_from_slice(&self.blocks);
    }

    fn write_pools(&self, _f: &mut Vec<f32>, i: &mut Vec<i64>) {
        let byte_len = self.blocks.len();
        let chunk_count = byte_len.div_ceil(8);
        i.push(i64::from(self.lod));
        i.push(i64::from(self.skirt_mask));
        i.push(byte_len as i64);
        i.push(chunk_count as i64);
        for chunk in self.blocks.chunks(8) {
            let mut word = [0u8; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            i.push(u64::from_le_bytes(word) as i64);
        }
    }

    fn read_body(
        r: &mut Reader<'_>,
        _f: &mut Vec<f32>,
        i: &mut Vec<i64>,
    ) -> Result<(), PackedError> {
        let byte_len = r.u32()? as usize;
        let lod = r.u8()?;
        let skirt_mask = r.u8()?;
        let chunk_count = byte_len.div_ceil(8);
        i.push(i64::from(lod));
        i.push(i64::from(skirt_mask));
        i.push(byte_len as i64);
        i.push(chunk_count as i64);
        let mut remaining = byte_len;
        while remaining >= 8 {
            i.push(r.u64()? as i64);
            remaining -= 8;
        }
        if remaining > 0 {
            let mut word = [0u8; 8];
            for byte in word.iter_mut().take(remaining) {
                *byte = r.u8()?;
            }
            i.push(u64::from_le_bytes(word) as i64);
        }
        Ok(())
    }

    fn from_pools(_f: &[f32], i: &[i64], _fo: usize, io: usize) -> Self {
        // 脏池 / 越界 offset 一律退化为空载荷，绝不 panic。
        let (Some(io1), Some(io2), Some(io3), Some(io4)) = (
            io.checked_add(1),
            io.checked_add(2),
            io.checked_add(3),
            io.checked_add(4),
        ) else {
            return Self::default();
        };
        let (Some(lod_raw), Some(skirt_raw), Some(byte_len_raw), Some(chunk_count_raw)) = (
            i.get(io).copied(),
            i.get(io1).copied(),
            i.get(io2).copied(),
            i.get(io3).copied(),
        ) else {
            return Self::default();
        };
        let (Ok(lod), Ok(skirt_mask), Ok(byte_len), Ok(chunk_count)) = (
            u8::try_from(lod_raw),
            u8::try_from(skirt_raw),
            usize::try_from(byte_len_raw),
            usize::try_from(chunk_count_raw),
        ) else {
            return Self::default();
        };
        if chunk_count != byte_len.div_ceil(8) {
            return Self::default();
        }
        let Some(chunks_end) = io4.checked_add(chunk_count) else {
            return Self::default();
        };
        let Some(chunks) = i.get(io4..chunks_end) else {
            return Self::default();
        };
        let mut blocks = Vec::with_capacity(byte_len);
        for (index, chunk) in chunks.iter().enumerate() {
            let word = (*chunk as u64).to_le_bytes();
            let take = byte_len.saturating_sub(index.saturating_mul(8)).min(8);
            blocks.extend_from_slice(&word[..take]);
        }
        Self {
            lod,
            skirt_mask,
            blocks,
        }
    }
}

// ── 原始体素分组载荷：lod u8 + count u32 + 每块 (x,y,z,byte_len,skirt_mask,bytes) ──
//
// 载荷体（不含 kind 码）字节布局（小端）：
//   [0]              lod        u8
//   [1,5)            count      u32 LE
//   每条记录（按 (x, y, z) 升序）：
//     x, y, z        u32 LE × 3（i32 的补码位模式）
//     byte_len       u32 LE
//     skirt_mask     u8（6 bit，ExternalPlane 顺序；0 = 无裙边）
//     bytes          byte_len 个原始体素字节
//
// SoA 池布局（write_pools 与 read_body 必须逐槽一致）：
//   i32 池依次 [lod, count, (x, y, z, byte_len, skirt_mask, chunk_count, chunk...)*]，
//   其中 chunk_count = ceil(byte_len / 8)，每 chunk 是 8 字节小端打包的 u64
//   （尾部补零）再 as i64。绝不 1 byte 占 1 个 i64。
//
// 注意：wire 体与池的字段顺序**不同**——wire 体是 byte_len 后紧跟 skirt_mask，
// 池是 byte_len, skirt_mask, chunk_count；两边都各自确定，GDScript 按池序解。
impl PackedPayload for RawVoxelGroupPayload {
    fn put_body(&self, out: &mut Vec<u8>) {
        put_u8(out, self.lod);
        put_u32(out, self.chunks.len() as u32);
        // BTreeMap 升序遍历：输出逐字节确定。
        for (key, (bytes, mask)) in &self.chunks {
            put_u32(out, key.0 as u32);
            put_u32(out, key.1 as u32);
            put_u32(out, key.2 as u32);
            put_u32(out, bytes.len() as u32);
            put_u8(out, *mask);
            out.extend_from_slice(bytes);
        }
    }

    fn write_pools(&self, _f: &mut Vec<f32>, i: &mut Vec<i64>) {
        i.push(i64::from(self.lod));
        i.push(self.chunks.len() as i64);
        for (key, (bytes, mask)) in &self.chunks {
            i.push(i64::from(key.0));
            i.push(i64::from(key.1));
            i.push(i64::from(key.2));
            let byte_len = bytes.len();
            i.push(byte_len as i64);
            i.push(i64::from(*mask));
            i.push(byte_len.div_ceil(8) as i64);
            for chunk in bytes.chunks(8) {
                let mut word = [0u8; 8];
                word[..chunk.len()].copy_from_slice(chunk);
                i.push(u64::from_le_bytes(word) as i64);
            }
        }
    }

    fn read_body(
        r: &mut Reader<'_>,
        _f: &mut Vec<f32>,
        i: &mut Vec<i64>,
    ) -> Result<(), PackedError> {
        let lod = r.u8()?;
        let count = r.u32()?;
        i.push(i64::from(lod));
        i.push(i64::from(count));
        for _ in 0..count {
            let x = r.u32()? as i32;
            let y = r.u32()? as i32;
            let z = r.u32()? as i32;
            let byte_len = r.u32()? as usize;
            let mask = r.u8()?;
            let chunk_count = byte_len.div_ceil(8);
            i.push(i64::from(x));
            i.push(i64::from(y));
            i.push(i64::from(z));
            i.push(byte_len as i64);
            i.push(i64::from(mask));
            i.push(chunk_count as i64);
            let mut remaining = byte_len;
            while remaining >= 8 {
                i.push(r.u64()? as i64);
                remaining -= 8;
            }
            if remaining > 0 {
                let mut word = [0u8; 8];
                for byte in word.iter_mut().take(remaining) {
                    *byte = r.u8()?;
                }
                i.push(u64::from_le_bytes(word) as i64);
            }
        }
        Ok(())
    }

    fn from_pools(_f: &[f32], i: &[i64], _fo: usize, io: usize) -> Self {
        // 脏池 / 越界 offset 一律退化为空载荷，绝不 panic。
        let Some(count_at) = io.checked_add(1) else {
            return Self::default();
        };
        let (Some(lod_raw), Some(count_raw)) = (i.get(io).copied(), i.get(count_at).copied())
        else {
            return Self::default();
        };
        let (Ok(lod), Ok(count)) = (u8::try_from(lod_raw), usize::try_from(count_raw)) else {
            return Self::default();
        };
        let mut cursor = match count_at.checked_add(1) {
            Some(cursor) => cursor,
            None => return Self::default(),
        };
        let mut chunks = BTreeMap::new();
        for _ in 0..count {
            // 每条记录 6 个头部槽：x, y, z, byte_len, skirt_mask, chunk_count。
            let base = cursor;
            let (
                Some(raw_x),
                Some(raw_y),
                Some(raw_z),
                Some(raw_len),
                Some(raw_mask),
                Some(raw_chunks),
            ) = (
                i.get(base).copied(),
                i.get(base + 1).copied(),
                i.get(base + 2).copied(),
                i.get(base + 3).copied(),
                i.get(base + 4).copied(),
                i.get(base + 5).copied(),
            )
            else {
                return Self::default();
            };
            let (Ok(x), Ok(y), Ok(z), Ok(byte_len), Ok(mask), Ok(chunk_count)) = (
                i32::try_from(raw_x),
                i32::try_from(raw_y),
                i32::try_from(raw_z),
                usize::try_from(raw_len),
                u8::try_from(raw_mask),
                usize::try_from(raw_chunks),
            ) else {
                return Self::default();
            };
            if chunk_count != byte_len.div_ceil(8) {
                return Self::default();
            }
            let Some(data_start) = base.checked_add(6) else {
                return Self::default();
            };
            let Some(data_end) = data_start.checked_add(chunk_count) else {
                return Self::default();
            };
            let Some(words) = i.get(data_start..data_end) else {
                return Self::default();
            };
            let mut blocks = Vec::with_capacity(byte_len);
            for (index, word) in words.iter().enumerate() {
                let bytes = (*word as u64).to_le_bytes();
                let take = byte_len.saturating_sub(index.saturating_mul(8)).min(8);
                blocks.extend_from_slice(&bytes[..take]);
            }
            chunks.insert((x, y, z), (blocks, mask));
            cursor = data_end;
        }
        Self { lod, chunks }
    }
}

// ── 通用字段编解码：扩展袋与 mod 表现载荷共用 ──
//
// 一组字段的字节体：count(u32)，然后每字段 [key(u32), tag(u8), value]；
// 池布局：count，每字段 key, tag, 然后按 tag 推值。两个载荷只是外层容器不同
// （扩展袋一份字段集，mod 载荷每组一份），抽成共用 helper 避免两份实现漂移。

/// 写一组字段的字节体（count + 每字段 key/tag/值；超限按上限截断）。
fn put_ext_fields(out: &mut Vec<u8>, fields: &[ExtField]) {
    let count = fields.len().min(MAX_EXT_FIELDS);
    put_u32(out, count as u32);
    for field in &fields[..count] {
        put_u32(out, u32::from(field.key));
        match &field.value {
            ExtValue::I32(v) => {
                put_u8(out, 0);
                put_u32(out, *v as u32);
            }
            ExtValue::Bool(b) => {
                put_u8(out, 1);
                put_u8(out, u8::from(*b));
            }
            ExtValue::Tags(tags) => {
                debug_assert!(
                    tags.len() <= MAX_EXT_TAGS,
                    "扩展 Tags 数 {} 超过上限 {}（normalize 应已截断）",
                    tags.len(),
                    MAX_EXT_TAGS
                );
                let n = tags.len().min(MAX_EXT_TAGS);
                put_u8(out, 2);
                put_u32(out, n as u32);
                for tag in &tags[..n] {
                    put_u32(out, *tag);
                }
            }
        }
    }
}

/// 推一组字段的池槽（与 [put_ext_fields] 逐项对应）。
fn push_ext_fields_pools(i: &mut Vec<i64>, fields: &[ExtField]) {
    let count = fields.len().min(MAX_EXT_FIELDS);
    i.push(count as i64);
    for field in &fields[..count] {
        i.push(i64::from(u32::from(field.key)));
        match &field.value {
            ExtValue::I32(v) => {
                i.push(0);
                i.push(i64::from(*v));
            }
            ExtValue::Bool(b) => {
                i.push(1);
                i.push(i64::from(*b as u8));
            }
            ExtValue::Tags(tags) => {
                let n = tags.len().min(MAX_EXT_TAGS);
                i.push(2);
                i.push(n as i64);
                for tag in &tags[..n] {
                    i.push(i64::from(*tag));
                }
            }
        }
    }
}

/// 读一组字段并推池槽（只校验 + 建池；载荷重建走 from_pools）。
fn read_ext_fields(r: &mut Reader<'_>, i: &mut Vec<i64>) -> Result<(), PackedError> {
    let count = r.u32()?;
    if count as usize > MAX_EXT_FIELDS {
        return Err(PackedError::TooManyExtensionFields);
    }
    i.push(i64::from(count));
    for _ in 0..count {
        let key = r.u32()?;
        let tag = r.u8()?;
        i.push(i64::from(key));
        i.push(i64::from(tag));
        match tag {
            0 => i.push(i64::from(r.u32()? as i32)),
            1 => i.push(i64::from(r.u8()?)),
            2 => {
                let n = r.u32()?;
                if n as usize > MAX_EXT_TAGS {
                    return Err(PackedError::TooManyTags);
                }
                i.push(i64::from(n));
                for _ in 0..n {
                    i.push(i64::from(r.u32()?));
                }
            }
            // 未知 tag 无长度信息，无法安全跳过：整帧拒绝（前向兼容靠尾部追加）。
            other => return Err(PackedError::BadExtensionTag(other)),
        }
    }
    Ok(())
}

/// 从池里解一组字段；脏池 / 越界返回 None（调用方退化为默认载荷）。
fn ext_fields_from_pools(i: &[i64], cursor: &mut usize) -> Option<Vec<ExtField>> {
    if *cursor >= i.len() {
        return None;
    }
    let count = i[*cursor] as usize;
    *cursor += 1;
    if count > MAX_EXT_FIELDS {
        return None;
    }
    let mut fields = Vec::with_capacity(count);
    for _ in 0..count {
        if *cursor + 2 > i.len() {
            return None;
        }
        let key = i[*cursor] as u32 as u16;
        *cursor += 1;
        let tag = i[*cursor];
        *cursor += 1;
        let value = match tag {
            0 => {
                if *cursor >= i.len() {
                    return None;
                }
                let value = i[*cursor] as u32 as i32;
                *cursor += 1;
                ExtValue::I32(value)
            }
            1 => {
                if *cursor >= i.len() {
                    return None;
                }
                let value = i[*cursor] != 0;
                *cursor += 1;
                ExtValue::Bool(value)
            }
            2 => {
                if *cursor >= i.len() {
                    return None;
                }
                let n = i[*cursor] as usize;
                *cursor += 1;
                if n > MAX_EXT_TAGS || *cursor + n > i.len() {
                    return None;
                }
                let tags = i[*cursor..*cursor + n].iter().map(|x| *x as u32).collect();
                *cursor += n;
                ExtValue::Tags(tags)
            }
            _ => ExtValue::I32(0),
        };
        fields.push(ExtField { key, value });
    }
    Some(fields)
}

// ── 扩展载荷：字段袋的 GPF1 布局（原型期全部写 i32 池）──
//
// 线格式：count, 然后每字段 [key(u32), tag(u8), value]；池布局与之一一对应。
impl PackedPayload for ExtensionPayload {
    fn put_body(&self, out: &mut Vec<u8>) {
        // 上限的最终防线：即使载荷经 serde / 手工路径构造（绕过 from_fields），
        // 写出的帧也必然落在解码端上限内，不会让整帧被拒收。
        let fields = self.fields();
        debug_assert!(
            fields.len() <= MAX_EXT_FIELDS,
            "扩展字段数 {} 超过上限 {}（from_fields 应已拦截）",
            fields.len(),
            MAX_EXT_FIELDS
        );
        put_ext_fields(out, fields);
    }

    fn write_pools(&self, _f: &mut Vec<f32>, i: &mut Vec<i64>) {
        // 与 read_body 的池布局逐项一致；上限截断同 put_body。
        push_ext_fields_pools(i, self.fields());
    }

    fn read_body(
        r: &mut Reader<'_>,
        _f: &mut Vec<f32>,
        i: &mut Vec<i64>,
    ) -> Result<(), PackedError> {
        read_ext_fields(r, i)
    }

    fn from_pools(_f: &[f32], i: &[i64], _fo: usize, io: usize) -> Self {
        // 公开 API 且无 Result：脏池 / 越界 offset 一律退化为空载荷，绝不 panic。
        let mut cursor = io;
        let Some(fields) = ext_fields_from_pools(i, &mut cursor) else {
            return ExtensionPayload::default();
        };
        // 脏池可能给出重复 key / 超限字段数：交给 from_fields 兜底为空载荷。
        ExtensionPayload::from_fields(fields).unwrap_or_default()
    }
}

// ── mod 表现载荷：分组字段的 GPF1 布局（沿用扩展字段的编解码）──
//
// 线格式：group_count(u32)，然后每组 [sub_kind(u16), field_count(u32), 字段…]；
// 池布局：group_count, 每组 sub_kind，然后字段池布局逐项对应。
impl PackedPayload for CustomPayload {
    fn put_body(&self, out: &mut Vec<u8>) {
        let groups = self.groups();
        debug_assert!(
            groups.len() <= MAX_MOD_PAYLOAD_GROUPS,
            "mod 表现组数 {} 超过上限 {}（from_groups 应已拦截）",
            groups.len(),
            MAX_MOD_PAYLOAD_GROUPS
        );
        let count = groups.len().min(MAX_MOD_PAYLOAD_GROUPS);
        put_u32(out, count as u32);
        for group in &groups[..count] {
            put_u16(out, group.sub_kind);
            put_ext_fields(out, &group.fields);
        }
    }

    fn write_pools(&self, _f: &mut Vec<f32>, i: &mut Vec<i64>) {
        let groups = self.groups();
        let count = groups.len().min(MAX_MOD_PAYLOAD_GROUPS);
        i.push(count as i64);
        for group in &groups[..count] {
            i.push(i64::from(group.sub_kind));
            push_ext_fields_pools(i, &group.fields);
        }
    }

    fn read_body(
        r: &mut Reader<'_>,
        _f: &mut Vec<f32>,
        i: &mut Vec<i64>,
    ) -> Result<(), PackedError> {
        let count = r.u32()?;
        if count as usize > MAX_MOD_PAYLOAD_GROUPS {
            return Err(PackedError::TooManyModGroups);
        }
        i.push(i64::from(count));
        for _ in 0..count {
            i.push(i64::from(r.u16()?));
            read_ext_fields(r, i)?;
        }
        Ok(())
    }

    fn from_pools(_f: &[f32], i: &[i64], _fo: usize, io: usize) -> Self {
        if io >= i.len() {
            return CustomPayload::default();
        }
        let mut cursor = io;
        let count = i[cursor] as usize;
        cursor += 1;
        if count > MAX_MOD_PAYLOAD_GROUPS {
            return CustomPayload::default();
        }
        let mut groups = Vec::with_capacity(count);
        for _ in 0..count {
            if cursor >= i.len() {
                return CustomPayload::default();
            }
            // 与字段 key 一致：只取低 16 位，脏池不 panic。
            let sub_kind = i[cursor] as u16;
            cursor += 1;
            let Some(fields) = ext_fields_from_pools(i, &mut cursor) else {
                return CustomPayload::default();
            };
            groups.push(ModPayloadGroup { sub_kind, fields });
        }
        // 脏池可能给出重复 sub_kind / 越界字段数：from_groups 兜底为空载荷。
        CustomPayload::from_groups(groups).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::presentation::payload::{PresentedInputCaps, RawVoxelGroupPayload, RawVoxelPayload};
    use game_engine::presentation::packed::{PackedPayload, Reader};
    use game_engine::presentation::voxel::RAW_VOXELS;
    use game_engine::voxel::ChunkKey;

    fn raw_body_bytes(payload: &RawVoxelPayload) -> Vec<u8> {
        let mut out = Vec::new();
        payload.put_body(&mut out);
        out
    }

    /// read_body 推进的池必须与 write_pools 逐槽一致，并能 from_pools 还原。
    fn decode_raw_body(bytes: &[u8]) -> RawVoxelPayload {
        let mut r = Reader::new(bytes);
        let mut f = Vec::new();
        let mut i = Vec::new();
        RawVoxelPayload::read_body(&mut r, &mut f, &mut i).expect("raw 载荷体必须能解码");
        assert!(r.u8().is_err(), "载荷体必须正好消费完，不能有尾部字节");
        let decoded = RawVoxelPayload::from_pools(&f, &i, 0, 0);
        let mut f2 = Vec::new();
        let mut i2 = Vec::new();
        decoded.write_pools(&mut f2, &mut i2);
        assert_eq!(f2, f, "read_body 与 write_pools 的 f32 池必须一致");
        assert_eq!(i2, i, "read_body 与 write_pools 的 i32 池必须逐槽一致");
        decoded
    }

    /// 非空 / 空 / 非 8 倍数长度的往返必须无损，且跨 LOD 裙边掩码逐位保留。
    #[test]
    fn raw_voxel_payload_roundtrips_losslessly() {
        // 掩码与 lod 一起覆盖：0（无裙边）与 6 bit 全置位两种。
        for (lod, skirt_mask) in [(0u8, 0u8), (3, 0b11_1111)] {
            for len in [0usize, 1, 7, 8, 9, 17, RAW_VOXELS] {
                let blocks: Vec<u8> = (0..len).map(|i| ((i * 7 + 1) % 256) as u8).collect();
                let payload =
                    RawVoxelPayload::from_halo_with_skirts(lod, blocks.clone(), skirt_mask);
                let out = raw_body_bytes(&payload);

                // 版本化布局自检：byte_len u32 LE + lod u8 + skirt_mask u8 + byte_len 字节。
                assert_eq!(out.len(), 4 + 1 + 1 + len);
                assert_eq!(
                    u32::from_le_bytes(out[0..4].try_into().unwrap()),
                    len as u32
                );
                assert_eq!(out[4], lod);
                assert_eq!(out[5], skirt_mask, "掩码必须紧跟 lod 写在线格式里");
                assert_eq!(&out[6..], &blocks[..]);

                let decoded = decode_raw_body(&out);
                assert_eq!(decoded, payload);
                assert_eq!(decoded.blocks, blocks);
                assert_eq!(decoded.skirt_mask, skirt_mask, "掩码往返必须无损");
            }
        }
    }

    /// 池布局必须是 [lod, skirt_mask, byte_len, chunk_count, chunk...]，
    /// chunk 数 = ceil(len/8)。
    #[test]
    fn raw_voxel_pool_layout_is_chunked() {
        let payload = RawVoxelPayload::from_halo_with_skirts(2, vec![1, 2, 3, 4, 5], 0b10_1010);
        let mut f = Vec::new();
        let mut i = Vec::new();
        payload.write_pools(&mut f, &mut i);
        assert!(f.is_empty(), "raw 载荷不写 f32 池");
        assert_eq!(i.len(), 4 + 1, "5 字节 = 1 个补齐 chunk");
        assert_eq!(i[0], 2, "lod");
        assert_eq!(i[1], 0b10_1010, "skirt_mask 紧跟 lod");
        assert_eq!(i[2], 5, "byte_len");
        assert_eq!(i[3], 1, "chunk_count");
        let expected = u64::from_le_bytes([1, 2, 3, 4, 5, 0, 0, 0]) as i64;
        assert_eq!(i[4], expected);

        let mut f = Vec::new();
        let mut i = Vec::new();
        RawVoxelPayload::from_halo(0, vec![9; RAW_VOXELS]).write_pools(&mut f, &mut i);
        assert_eq!(i[3], RAW_VOXELS.div_ceil(8) as i64);
    }

    /// 脏池 / 越界 offset 必须退化为 default，绝不 panic。
    #[test]
    fn raw_voxel_from_pools_degrades_on_dirty_pool() {
        assert_eq!(
            RawVoxelPayload::from_pools(&[], &[], 0, 0),
            RawVoxelPayload::default()
        );
        assert_eq!(
            RawVoxelPayload::from_pools(&[], &[1], 0, 0),
            RawVoxelPayload::default()
        );
        // chunk_count 与 byte_len 不一致 -> default。
        assert_eq!(
            RawVoxelPayload::from_pools(&[], &[0, 5, 99, 1], 0, 0),
            RawVoxelPayload::default()
        );
        // 越界 io -> default。
        assert_eq!(
            RawVoxelPayload::from_pools(&[], &[0, 0, 0], 0, 99),
            RawVoxelPayload::default()
        );
    }
    fn raw_group_body_bytes(payload: &RawVoxelGroupPayload) -> Vec<u8> {
        let mut out = Vec::new();
        payload.put_body(&mut out);
        out
    }

    /// read_body 推进的池必须与 write_pools 逐槽一致，并能 from_pools 还原。
    fn decode_raw_group_body(bytes: &[u8]) -> RawVoxelGroupPayload {
        let mut r = Reader::new(bytes);
        let mut f = Vec::new();
        let mut i = Vec::new();
        RawVoxelGroupPayload::read_body(&mut r, &mut f, &mut i)
            .expect("raw group 载荷体必须能解码");
        assert!(r.u8().is_err(), "载荷体必须正好消费完，不能有尾部字节");
        let decoded = RawVoxelGroupPayload::from_pools(&f, &i, 0, 0);
        let mut f2 = Vec::new();
        let mut i2 = Vec::new();
        decoded.write_pools(&mut f2, &mut i2);
        assert_eq!(f2, f, "read_body 与 write_pools 的 f32 池必须一致");
        assert_eq!(i2, i, "read_body 与 write_pools 的 i32 池必须逐槽一致");
        decoded
    }

    /// 空组 / 单块 / 多块 / 完整 34³ 的往返必须无损（含逐块 mask），且字节长度精确。
    #[test]
    fn raw_voxel_group_payload_roundtrips_losslessly() {
        let mut chunks: BTreeMap<ChunkKey, (Vec<u8>, u8)> = BTreeMap::new();
        chunks.insert(
            ChunkKey::new(-1, 5, 2),
            (
                (0..10).map(|i| ((i * 3 + 1) % 256) as u8).collect(),
                0b00_1010,
            ),
        );
        chunks.insert(ChunkKey::new(0, 0, 0), (Vec::new(), 0));
        chunks.insert(
            ChunkKey::new(2, -3, 4),
            (
                (0..RAW_VOXELS).map(|i| (i % 251) as u8).collect(),
                0b11_1111,
            ),
        );
        let payload = RawVoxelGroupPayload::from_chunks(1, chunks);

        let out = raw_group_body_bytes(&payload);
        // 版本化布局自检：lod u8 + count u32 + 每条记录 (12 + 4 + 1 + byte_len)。
        let expected = 1
            + 4
            + payload
                .chunks
                .values()
                .map(|(b, _)| 17 + b.len())
                .sum::<usize>();
        assert_eq!(out.len(), expected, "载荷体字节数必须精确");
        assert_eq!(out[0], 1, "lod 必须在小端 count 之前");
        assert_eq!(u32::from_le_bytes(out[1..5].try_into().unwrap()), 3);

        let decoded = decode_raw_group_body(&out);
        assert_eq!(decoded, payload);
        assert_eq!(decoded.chunks.len(), 3);
        // 逐块 mask 与字节都必须原样回来。
        assert_eq!(decoded.chunks[&(-1, 5, 2)].1, 0b00_1010);
        assert_eq!(decoded.chunks[&(0, 0, 0)].1, 0);
        assert_eq!(decoded.chunks[&(2, -3, 4)].1, 0b11_1111);
    }

    /// 池布局必须是 [lod, count, (x, y, z, byte_len, skirt_mask, chunk_count, chunk...)*]。
    #[test]
    fn raw_voxel_group_pool_layout_is_chunked_per_block() {
        let mut chunks = BTreeMap::new();
        chunks.insert(ChunkKey::new(7, -1, 0), (vec![1u8, 2, 3, 4, 5], 0b10_1010));
        let payload = RawVoxelGroupPayload::from_chunks(2, chunks);
        let mut f = Vec::new();
        let mut i = Vec::new();
        payload.write_pools(&mut f, &mut i);
        assert!(f.is_empty(), "group 载荷不写 f32 池");
        assert_eq!(i.len(), 2 + 6 + 1, "每记录 6 个头槽 + 1 个补齐 chunk");
        assert_eq!(i[0], 2);
        assert_eq!(i[1], 1);
        assert_eq!(i[2], 7);
        assert_eq!(i[3], -1);
        assert_eq!(i[4], 0);
        assert_eq!(i[5], 5, "byte_len");
        assert_eq!(i[6], 0b10_1010, "skirt_mask 紧跟 byte_len");
        assert_eq!(i[7], 1, "chunk_count");
        let expected = u64::from_le_bytes([1, 2, 3, 4, 5, 0, 0, 0]) as i64;
        assert_eq!(i[8], expected);
    }

    /// 同一组内容无论插入顺序如何，字节必须逐字节相同；记录按 ChunkKey 升序。
    #[test]
    fn raw_voxel_group_payload_is_byte_deterministic_and_sorted() {
        let make = |order: &[(i32, i32, i32)]| -> BTreeMap<ChunkKey, (Vec<u8>, u8)> {
            let mut chunks = BTreeMap::new();
            for &(x, y, z) in order {
                let block = vec![(x + 3) as u8, (y + 4) as u8, (z + 5) as u8];
                // mask 随插入顺序而变：若遍历不确定，字节就会分叉。
                let mask = ((x + 1) & 0x3F) as u8;
                chunks.insert(ChunkKey::new(x, y, z), (block, mask));
            }
            chunks
        };
        let a = RawVoxelGroupPayload::from_chunks(2, make(&[(0, 0, 1), (-1, 5, 0), (2, -3, 4)]));
        let b = RawVoxelGroupPayload::from_chunks(2, make(&[(2, -3, 4), (0, 0, 1), (-1, 5, 0)]));
        assert_eq!(
            raw_group_body_bytes(&a),
            raw_group_body_bytes(&b),
            "插入顺序不得影响字节"
        );

        // 手工解析记录键序列，断言升序且正好消费完。
        let bytes = raw_group_body_bytes(&a);
        let count = u32::from_le_bytes(bytes[1..5].try_into().unwrap()) as usize;
        let mut cursor = 5usize;
        let mut keys: Vec<(i32, i32, i32)> = Vec::new();
        for _ in 0..count {
            let x = i32::from_le_bytes(bytes[cursor..cursor + 4].try_into().unwrap());
            let y = i32::from_le_bytes(bytes[cursor + 4..cursor + 8].try_into().unwrap());
            let z = i32::from_le_bytes(bytes[cursor + 8..cursor + 12].try_into().unwrap());
            let len =
                u32::from_le_bytes(bytes[cursor + 12..cursor + 16].try_into().unwrap()) as usize;
            // 记录头 = x,y,z(12) + byte_len(4) + skirt_mask(1)。
            cursor += 17 + len;
            keys.push((x, y, z));
        }
        assert_eq!(cursor, bytes.len(), "记录必须正好消费完载荷体");
        assert_eq!(keys, vec![(-1, 5, 0), (0, 0, 1), (2, -3, 4)]);
    }

    /// 脏池 / 越界 offset 必须退化为 default，绝不 panic。
    #[test]
    fn raw_voxel_group_from_pools_degrades_on_dirty_pool() {
        assert_eq!(
            RawVoxelGroupPayload::from_pools(&[], &[], 0, 0),
            RawVoxelGroupPayload::default()
        );
        assert_eq!(
            RawVoxelGroupPayload::from_pools(&[], &[1], 0, 0),
            RawVoxelGroupPayload::default()
        );
        // chunk_count 与 byte_len 不一致 -> default（槽：lod,count,x,y,z,len,mask,count）。
        assert_eq!(
            RawVoxelGroupPayload::from_pools(&[], &[0, 1, 0, 0, 0, 5, 0, 99], 0, 0),
            RawVoxelGroupPayload::default()
        );
        // mask 超过 u8 -> default。
        assert_eq!(
            RawVoxelGroupPayload::from_pools(&[], &[0, 1, 0, 0, 0, 5, 300, 1], 0, 0),
            RawVoxelGroupPayload::default()
        );
        // 越界 io -> default。
        assert_eq!(
            RawVoxelGroupPayload::from_pools(&[], &[0, 0, 0], 0, 99),
            RawVoxelGroupPayload::default()
        );
    }

    /// 输入能力载荷：put_body -> read_body -> from_pools 必须与 write_pools
    /// 的池逐槽一致；脏池 / 越界 offset 退化为 default，绝不 panic。
    #[test]
    fn input_caps_payload_roundtrips_and_pool_layout_matches() {
        let payload = PresentedInputCaps {
            present: 0b1111_1111_1111,
            available: 0b0000_0101_0101,
            source: 3,
            local: true,
            look: true,
        };

        let mut out = Vec::new();
        payload.put_body(&mut out);
        assert_eq!(out.len(), 8 * 3 + 2, "3 个 u64 + 2 个 bool");

        let mut r = Reader::new(&out);
        let mut f = Vec::new();
        let mut i = Vec::new();
        PresentedInputCaps::read_body(&mut r, &mut f, &mut i).expect("输入能力载荷体必须能解码");
        assert!(r.u8().is_err(), "载荷体必须正好消费完，不能有尾部字节");
        assert!(f.is_empty(), "输入能力载荷不写 f32 池");

        let mut f2 = Vec::new();
        let mut i2 = Vec::new();
        payload.write_pools(&mut f2, &mut i2);
        assert_eq!(f2, f, "read_body 与 write_pools 的 f32 池必须一致");
        assert_eq!(i2, i, "read_body 与 write_pools 的 i32 池必须逐槽一致");
        assert_eq!(i.len(), 5);
        assert_eq!(i[0], payload.present as i64);
        assert_eq!(i[1], payload.available as i64);
        assert_eq!(i[2], payload.source as i64);
        assert_eq!(i[3], 1, "local = true -> 1");
        assert_eq!(i[4], 1, "look = true -> 1");

        assert_eq!(PresentedInputCaps::from_pools(&f, &i, 0, 0), payload);

        // 脏池 / 越界 offset 一律退化，绝不 panic。
        assert_eq!(
            PresentedInputCaps::from_pools(&[], &[], 0, 0),
            PresentedInputCaps::default()
        );
        assert_eq!(
            PresentedInputCaps::from_pools(&[], &[1, 2], 0, 0),
            PresentedInputCaps::default()
        );
        assert_eq!(
            PresentedInputCaps::from_pools(&[], &[1, 2, 3, 1, 1], 0, usize::MAX),
            PresentedInputCaps::default()
        );
        // 少了 look 槽 -> default。
        assert_eq!(
            PresentedInputCaps::from_pools(&[], &[1, 2, 3, 1], 0, 0),
            PresentedInputCaps::default()
        );
    }
}
