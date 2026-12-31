//! 编译生存存档中的完整冻结模拟定义与世界参数。
//!
//! 存档只保存 API4 包源数据与参数，不保存机器码或真实文件系统路径；恢复时经同一
//! API4 预检/依赖检查/能力约束重新冻结，并对长度、数量、重复项与总预算
//! 做有界校验。`path` 字段只用于清单匹配与诊断，绝不用于访问磁盘。

use game_engine::modding::api4::{
    MAX_API4_FILES, MAX_API4_PACKAGES, MAX_MANIFEST_BYTES, MAX_PATH_BYTES,
};
use game_engine::modding::{
    FrozenPackage, FrozenPackageFile, FrozenPackageSet, FrozenSourceKind, TrustedPackageKind,
    MAX_SOURCE_FILE_BYTES,
};
use game_engine::snapshot::{GlobalSnapshot, MAX_MODULE_PAYLOAD_BYTES};

use crate::static_data::voxel::{BiomeId, DEFAULT_BIOME};
use crate::world::streaming::compiled::CompiledStreamingConfig;

/// 冻结定义模块在快照模块列表中的 ID。
pub const FROZEN_DEFINITION_MODULE_ID: &str = "core:frozen_definition";
/// 冻结定义模块版本。
pub const FROZEN_DEFINITION_MODULE_VERSION: u32 = 1;
/// 冻结定义编码魔数。
const FROZEN_DEFINITION_MAGIC: &[u8] = b"VXWORLDEF1";
/// 冻结定义编码格式版本。
const FROZEN_DEFINITION_VERSION: u32 = 1;
/// 默认世界种子，与基线编译生存流式配置一致。
pub const DEFAULT_WORLD_SEED: u64 = 0x00C0_FFEE;
/// 默认地形生成器版本。
pub const DEFAULT_GENERATOR_VERSION: u32 = 1;

/// 随世界冻结的生成参数。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompiledWorldParams {
    pub seed: u64,
    pub generator_version: u32,
    pub biome: u8,
}

impl Default for CompiledWorldParams {
    fn default() -> Self {
        Self {
            seed: DEFAULT_WORLD_SEED,
            generator_version: DEFAULT_GENERATOR_VERSION,
            biome: DEFAULT_BIOME.0,
        }
    }
}

impl CompiledWorldParams {
    /// 从流式地形配置提取可持久化参数。
    pub fn from_streaming_config(config: CompiledStreamingConfig) -> Self {
        Self {
            seed: config.seed,
            generator_version: config.generator_version,
            biome: config.biome.0,
        }
    }

    /// 还原为编译流式地形配置。
    pub fn streaming_config(self) -> CompiledStreamingConfig {
        CompiledStreamingConfig::new(self.seed, self.generator_version)
            .with_biome(BiomeId(self.biome))
    }
}

/// 存档中保存的完整冻结定义与参数。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedWorldDefinition {
    pub packages: FrozenPackageSet,
    pub params: CompiledWorldParams,
}

/// 把冻结包集合与世界参数编码为有界快照模块负载。
pub fn encode(packages: &FrozenPackageSet, params: CompiledWorldParams) -> Result<Vec<u8>, String> {
    let mut out = Writer::default();
    out.bytes(FROZEN_DEFINITION_MAGIC)?;
    out.u32(FROZEN_DEFINITION_VERSION)?;
    out.u64(params.seed)?;
    out.u32(params.generator_version)?;
    out.u8(params.biome)?;
    if packages.packages.len() > MAX_API4_PACKAGES {
        return Err(format!(
            "冻结定义包数量 {} 超过上限 {MAX_API4_PACKAGES}",
            packages.packages.len()
        ));
    }
    out.u32(u32::try_from(packages.packages.len()).map_err(|_| "包数量溢出")?)?;
    for package in &packages.packages {
        let trusted = match package.trusted {
            None => 0,
            Some(TrustedPackageKind::Engine) => 1,
            Some(TrustedPackageKind::Core) => 2,
        };
        out.u8(trusted)?;
        out.string(&package.manifest, MAX_MANIFEST_BYTES)?;
        let max_files = MAX_API4_FILES
            .checked_mul(3)
            .ok_or_else(|| "文件数量上限溢出".to_string())?;
        if package.files.len() > max_files {
            return Err(format!(
                "冻结定义文件数量 {} 超过上限 {max_files}",
                package.files.len()
            ));
        }
        out.u32(u32::try_from(package.files.len()).map_err(|_| "文件数量溢出")?)?;
        for file in &package.files {
            let kind = match file.kind {
                FrozenSourceKind::Declaration => 0,
                FrozenSourceKind::Rule => 1,
                FrozenSourceKind::View => 2,
            };
            out.u8(kind)?;
            out.string(&file.path, MAX_PATH_BYTES)?;
            out.string(&file.source, MAX_SOURCE_FILE_BYTES)?;
        }
    }
    if out.bytes.len() > MAX_MODULE_PAYLOAD_BYTES {
        return Err(format!(
            "冻结模拟定义超过存档模块预算 {MAX_MODULE_PAYLOAD_BYTES} 字节"
        ));
    }
    Ok(out.bytes)
}

/// 解码并有界校验冻结定义负载；路径语义与预检由后续 API4 加载再次校验。
pub fn decode(bytes: &[u8]) -> Result<SavedWorldDefinition, String> {
    if bytes.len() > MAX_MODULE_PAYLOAD_BYTES {
        return Err(format!(
            "冻结模拟定义超过存档模块预算 {MAX_MODULE_PAYLOAD_BYTES} 字节"
        ));
    }
    let mut reader = Reader::new(bytes);
    if reader.take(FROZEN_DEFINITION_MAGIC.len())? != FROZEN_DEFINITION_MAGIC {
        return Err("冻结模拟定义魔数无效".to_string());
    }
    let version = reader.u32()?;
    if version != FROZEN_DEFINITION_VERSION {
        return Err(format!("不支持的冻结模拟定义版本 {version}"));
    }
    let seed = reader.u64()?;
    let generator_version = reader.u32()?;
    let biome = reader.u8()?;
    let package_count = reader.count(MAX_API4_PACKAGES, "冻结定义包数量")?;
    let max_files = MAX_API4_FILES
        .checked_mul(3)
        .ok_or_else(|| "文件数量上限溢出".to_string())?;
    let mut packages = Vec::with_capacity(package_count);
    for _ in 0..package_count {
        let trusted = match reader.u8()? {
            0 => None,
            1 => Some(TrustedPackageKind::Engine),
            2 => Some(TrustedPackageKind::Core),
            other => return Err(format!("未知冻结包可信标记 {other}")),
        };
        let manifest = reader.string(MAX_MANIFEST_BYTES)?;
        let file_count = reader.count(max_files, "冻结定义文件数量")?;
        let mut files = Vec::with_capacity(file_count);
        for _ in 0..file_count {
            let kind = match reader.u8()? {
                0 => FrozenSourceKind::Declaration,
                1 => FrozenSourceKind::Rule,
                2 => FrozenSourceKind::View,
                other => return Err(format!("未知冻结文件类别 {other}")),
            };
            let path = reader.string(MAX_PATH_BYTES)?;
            let source = reader.string(MAX_SOURCE_FILE_BYTES)?;
            files.push(FrozenPackageFile { kind, path, source });
        }
        packages.push(FrozenPackage {
            trusted,
            manifest,
            files,
        });
    }
    if reader.remaining() != 0 {
        return Err("冻结模拟定义尾部存在多余字节".to_string());
    }
    Ok(SavedWorldDefinition {
        packages: FrozenPackageSet { packages },
        params: CompiledWorldParams {
            seed,
            generator_version,
            biome,
        },
    })
}

/// 从快照中取出并解码冻结定义模块，缺失或版本不符时拒绝。
pub fn take_from_snapshot(snapshot: &mut GlobalSnapshot) -> Result<SavedWorldDefinition, String> {
    let index = snapshot
        .modules
        .iter()
        .position(|module| module.id == FROZEN_DEFINITION_MODULE_ID)
        .ok_or_else(|| "存档缺少冻结模拟定义模块".to_string())?;
    let record = snapshot.modules.remove(index);
    if record.version != FROZEN_DEFINITION_MODULE_VERSION {
        return Err(format!("不支持的冻结定义模块版本 {}", record.version));
    }
    decode(&record.payload)
}

#[derive(Default)]
struct Writer {
    bytes: Vec<u8>,
}

impl Writer {
    fn bytes(&mut self, data: &[u8]) -> Result<(), String> {
        let end = self
            .bytes
            .len()
            .checked_add(data.len())
            .ok_or_else(|| "冻结定义长度溢出".to_string())?;
        if end > MAX_MODULE_PAYLOAD_BYTES {
            return Err(format!(
                "冻结模拟定义超过存档模块预算 {MAX_MODULE_PAYLOAD_BYTES} 字节"
            ));
        }
        self.bytes.extend_from_slice(data);
        Ok(())
    }

    fn u8(&mut self, value: u8) -> Result<(), String> {
        self.bytes(&[value])
    }

    fn u32(&mut self, value: u32) -> Result<(), String> {
        self.bytes(&value.to_le_bytes())
    }

    fn u64(&mut self, value: u64) -> Result<(), String> {
        self.bytes(&value.to_le_bytes())
    }

    fn string(&mut self, value: &str, limit: usize) -> Result<(), String> {
        if value.len() > limit {
            return Err(format!("冻结定义字符串超过上限 {limit} 字节"));
        }
        let length = u32::try_from(value.len()).map_err(|_| "冻结定义字符串长度溢出")?;
        self.u32(length)?;
        self.bytes(value.as_bytes())
    }
}

struct Reader<'a> {
    input: &'a [u8],
    position: usize,
}

impl<'a> Reader<'a> {
    fn new(input: &'a [u8]) -> Self {
        Self { input, position: 0 }
    }

    fn remaining(&self) -> usize {
        self.input.len().saturating_sub(self.position)
    }

    fn take(&mut self, length: usize) -> Result<&'a [u8], String> {
        let end = self
            .position
            .checked_add(length)
            .ok_or_else(|| "冻结定义解码位置溢出".to_string())?;
        let bytes = self
            .input
            .get(self.position..end)
            .ok_or_else(|| "冻结模拟定义被截断".to_string())?;
        self.position = end;
        Ok(bytes)
    }

    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, String> {
        let bytes: [u8; 4] = self
            .take(4)?
            .try_into()
            .map_err(|_| "冻结模拟定义被截断".to_string())?;
        Ok(u32::from_le_bytes(bytes))
    }

    fn u64(&mut self) -> Result<u64, String> {
        let bytes: [u8; 8] = self
            .take(8)?
            .try_into()
            .map_err(|_| "冻结模拟定义被截断".to_string())?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn count(&mut self, limit: usize, what: &'static str) -> Result<usize, String> {
        let count = self.u32()? as usize;
        if count > limit {
            return Err(format!("{what} {count} 超过上限 {limit}"));
        }
        Ok(count)
    }

    fn string(&mut self, limit: usize) -> Result<String, String> {
        let length = self.u32()? as usize;
        if length > limit {
            return Err(format!("冻结定义字符串长度 {length} 超过上限 {limit}"));
        }
        let bytes = self.take(length)?;
        String::from_utf8(bytes.to_vec()).map_err(|_| "冻结定义字符串不是合法 UTF-8".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> (FrozenPackageSet, CompiledWorldParams) {
        let package = FrozenPackage {
            trusted: Some(TrustedPackageKind::Core),
            manifest: r#"{"id":"core","version":1,"engine_api":4}"#.to_string(),
            files: vec![FrozenPackageFile {
                kind: FrozenSourceKind::Declaration,
                path: "data/survival.jsonc".to_string(),
                source: "{}".to_string(),
            }],
        };
        (
            FrozenPackageSet {
                packages: vec![package],
            },
            CompiledWorldParams {
                seed: 0x5EED,
                generator_version: 7,
                biome: 2,
            },
        )
    }

    #[test]
    fn frozen_definition_roundtrip_and_bounds() {
        let (packages, params) = sample();
        let bytes = encode(&packages, params).unwrap();
        let decoded = decode(&bytes).unwrap();
        assert_eq!(decoded.packages, packages);
        assert_eq!(decoded.params, params);

        let mut trailing = bytes.clone();
        trailing.push(0);
        assert!(decode(&trailing).is_err());
        assert!(decode(&bytes[..bytes.len() - 1]).is_err());

        let mut bad_magic = bytes.clone();
        bad_magic[0] ^= 0xFF;
        assert!(decode(&bad_magic).is_err());

        let mut bad_version = bytes.clone();
        bad_version[FROZEN_DEFINITION_MAGIC.len()..FROZEN_DEFINITION_MAGIC.len() + 4]
            .copy_from_slice(&2u32.to_le_bytes());
        assert!(decode(&bad_version).is_err());

        let oversized = vec![0u8; MAX_MODULE_PAYLOAD_BYTES + 1];
        assert!(decode(&oversized).is_err());
    }
}
