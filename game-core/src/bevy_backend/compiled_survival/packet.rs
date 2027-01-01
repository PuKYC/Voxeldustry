//! Godot 会话的传输格式。区块身份、编辑内容与校验由检查点模块负责。
use game_engine::snapshot::{self, GlobalSnapshot};

/// 存档传输常量的唯一清单。宿主绑定消费名称和类型，值直接引用 packet 常量。
#[macro_export]
macro_rules! world_save_constants {
    ($consumer:ident) => {
        $consumer! {
            PACKAGE_MAGIC: [u8; 8] = *b"VXWORLD1";
            SNAPSHOT_MAGIC: [u8; 8] = *snapshot::MAGIC;
            SNAPSHOT_VERSION: u16 = snapshot::FORMAT_VERSION;
            MAX_PACKET_BYTES: usize = 68 * 1024 * 1024;
            MAX_CHUNKS: usize = 65536;
            MAX_CHUNK_BYTES: usize = snapshot::MAX_ENCODED_BYTES;
            MAX_GLOBAL_BYTES: usize = snapshot::MAX_ENCODED_BYTES;
        }
    };
}

macro_rules! define_constants {
    ($($name:ident: $ty:ty = $value:expr;)*) => {
        $(pub const $name: $ty = $value;)*
    };
}
world_save_constants!(define_constants);

pub(super) struct Packet {
    pub snapshot: GlobalSnapshot,
    pub chunks: Vec<Vec<u8>>,
}

impl Packet {
    pub fn encode(self) -> Result<Vec<u8>, String> {
        let global = self.snapshot.encode().map_err(|e| e.to_string())?;
        if self.chunks.len() > MAX_CHUNKS {
            return Err("编辑区块数量超限".into());
        }
        let mut bytes = PACKAGE_MAGIC.to_vec();
        bytes.extend_from_slice(&(global.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&global);
        bytes.extend_from_slice(&(self.chunks.len() as u32).to_le_bytes());
        for chunk in self.chunks {
            if chunk.is_empty()
                || chunk.len() > MAX_CHUNK_BYTES
                || bytes.len() + 4 + chunk.len() > MAX_PACKET_BYTES
            {
                return Err("编辑区块长度或存档总长度超限".into());
            }
            bytes.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() > MAX_PACKET_BYTES {
            return Err("存档总长度超限".into());
        }
        let mut input = bytes.strip_prefix(&PACKAGE_MAGIC).ok_or("存档格式不匹配")?;
        let snapshot = GlobalSnapshot::decode(read_section(&mut input, MAX_GLOBAL_BYTES)?)
            .map_err(|e| e.to_string())?;
        let count = read_length(&mut input)?;
        if count > MAX_CHUNKS || count > input.len() / 5 {
            return Err("编辑区块数量非法".into());
        }
        let mut chunks = Vec::with_capacity(count);
        for _ in 0..count {
            chunks.push(read_section(&mut input, MAX_CHUNK_BYTES)?.to_vec());
        }
        if !input.is_empty() {
            return Err("存档包含多余数据".into());
        }
        Ok(Self { snapshot, chunks })
    }
}

fn read_length(input: &mut &[u8]) -> Result<usize, &'static str> {
    let (value, rest) = input.split_first_chunk::<4>().ok_or("存档缺少长度")?;
    *input = rest;
    Ok(u32::from_le_bytes(*value) as usize)
}

fn read_section<'a>(input: &mut &'a [u8], max_len: usize) -> Result<&'a [u8], &'static str> {
    let len = read_length(input)?;
    if !(1..=max_len).contains(&len) {
        return Err("存档段长度非法");
    }
    input.split_off(..len).ok_or("存档段不完整")
}
