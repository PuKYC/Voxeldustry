//! 可信宿主的存档扩展接口。模块拥有自己的编码，不接触文件和其他模块的负载。
use std::collections::BTreeMap;

use bevy::prelude::{Resource, World};

use crate::snapshot::{validate_module_id, ModuleSnapshot, MAX_MODULES, MAX_MODULE_PAYLOAD_BYTES};

/// 在装配阶段注册。每个模块都必须存在且版本匹配；恢复只在候选世界中执行。
pub trait SaveModule {
    const ID: &'static str;
    const VERSION: u32;

    fn capture(world: &World) -> Result<Vec<u8>, String>;
    fn restore(world: &mut World, payload: &[u8]) -> Result<(), String>;
}

type Restore = fn(&mut World, &[u8]) -> Result<(), String>;

struct Codec {
    version: u32,
    capture: fn(&World) -> Result<Vec<u8>, String>,
    restore: Restore,
}

/// 一个世界一份注册表；按模块 ID 排序，不依赖插件装配顺序。
#[derive(Resource, Default)]
pub struct SaveModules(BTreeMap<&'static str, Codec>);

impl SaveModules {
    pub fn register<M: SaveModule>(&mut self) -> Result<(), String> {
        validate_module_id(M::ID).map_err(|e| e.to_string())?;
        if M::VERSION == 0 || self.0.len() >= MAX_MODULES || self.0.contains_key(M::ID) {
            return Err(format!("invalid or duplicate save module {}", M::ID));
        }
        self.0.insert(
            M::ID,
            Codec {
                version: M::VERSION,
                capture: M::capture,
                restore: M::restore,
            },
        );
        Ok(())
    }

    /// 宿主快照容器负责检查完整清单及总预算。
    pub fn capture(&self, world: &World) -> Result<Vec<ModuleSnapshot>, String> {
        self.0
            .iter()
            .map(|(&id, codec)| {
                let payload = (codec.capture)(world).map_err(|e| format!("{id}: {e}"))?;
                if payload.len() > MAX_MODULE_PAYLOAD_BYTES {
                    return Err(format!("save module {id} exceeds payload limit"));
                }
                Ok(ModuleSnapshot {
                    id: id.into(),
                    version: codec.version,
                    payload,
                })
            })
            .collect()
    }

    /// 拆出扩展模块，其余记录交还宿主校验。宿主必须拒绝无法识别的剩余记录。
    pub fn prepare(&self, records: &mut Vec<ModuleSnapshot>) -> Result<PendingModules, String> {
        let mut pending = Vec::with_capacity(self.0.len());
        for (&id, codec) in &self.0 {
            let index = records
                .iter()
                .position(|m| m.id == id)
                .ok_or_else(|| format!("missing save module {id}"))?;
            let record = records.remove(index);
            if record.version != codec.version
                || record.payload.len() > MAX_MODULE_PAYLOAD_BYTES
                || records.iter().any(|m| m.id == id)
            {
                return Err(format!(
                    "invalid save module {id} version {}",
                    record.version
                ));
            }
            pending.push((record, codec.restore));
        }
        Ok(PendingModules(pending))
    }
}

/// 在稳定实体恢复完成后执行。任一模块失败，调用方必须丢弃整个候选世界。
#[must_use]
pub struct PendingModules(Vec<(ModuleSnapshot, Restore)>);

impl PendingModules {
    pub fn restore(self, world: &mut World) -> Result<(), String> {
        for (record, restore) in self.0 {
            restore(world, &record.payload).map_err(|e| format!("{}: {e}", record.id))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Resource)]
    struct Weather(u8);

    impl SaveModule for Weather {
        const ID: &'static str = "lab:weather";
        const VERSION: u32 = 1;

        fn capture(world: &World) -> Result<Vec<u8>, String> {
            Ok(vec![world.resource::<Self>().0])
        }

        fn restore(world: &mut World, payload: &[u8]) -> Result<(), String> {
            let [value] = payload else {
                return Err("invalid weather".into());
            };
            world.insert_resource(Self(*value));
            Ok(())
        }
    }

    #[test]
    fn module_data_is_owned_by_the_registered_codec() {
        let mut registry = SaveModules::default();
        registry.register::<Weather>().unwrap();
        assert!(registry.register::<Weather>().is_err());
        let mut source = World::new();
        source.insert_resource(Weather(19));
        let mut records = registry.capture(&source).unwrap();
        let mut incompatible = records.clone();
        incompatible[0].version += 1;
        assert!(registry.prepare(&mut incompatible).is_err());
        let mut target = World::new();
        registry
            .prepare(&mut records)
            .unwrap()
            .restore(&mut target)
            .unwrap();
        assert_eq!(target.resource::<Weather>().0, 19);
        assert!(registry.prepare(&mut records).is_err());
    }
}
