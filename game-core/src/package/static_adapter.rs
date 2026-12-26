//! 静态 Mod API 的唯一适配边界。缓存仅限制索引，不能回收已发布的静态引用。
use super::*;
use std::collections::VecDeque;
use std::sync::Mutex;

// 一个扫描批次最多 MAX_PACKAGES 个包。最近使用的放在队尾。
static RECENT: Mutex<VecDeque<Entry>> = Mutex::new(VecDeque::new());

struct Entry {
    source: PackageManifest,
    manifest: &'static ModManifest,
    layers: Vec<&'static str>,
}

impl Entry {
    fn new(source: &PackageManifest) -> Self {
        Self {
            source: source.clone(),
            manifest: leak_manifest(source),
            layers: Vec::new(),
        }
    }

    fn refresh(&mut self, package: &LoadedPackage) {
        // 同 id、同版本也可能在编辑。不得只比较版本号或哈希。
        if self.source != package.manifest {
            self.source.clone_from(&package.manifest);
            self.manifest = leak_manifest(&self.source);
        }
        self.layers.truncate(package.data.len());
        for (index, data) in package.data.iter().enumerate() {
            match self.layers.get_mut(index) {
                Some(old) if *old == data.text => {}
                Some(old) => *old = leak_str(&data.text),
                None => self.layers.push(leak_str(&data.text)),
            }
        }
    }
}

pub(super) fn adapt<S: GameSpec>(package: &LoadedPackage) -> PackageMod<S> {
    let mut recent = RECENT.lock().unwrap_or_else(|err| err.into_inner());
    let mut entry = recent
        .iter()
        .position(|e| e.source.id == package.id())
        .and_then(|index| recent.remove(index))
        .unwrap_or_else(|| Entry::new(&package.manifest));
    entry.refresh(package);
    let module = PackageMod {
        manifest: entry.manifest,
        layers: entry.layers.clone(),
        rules: package.into(),
        bindings: package.manifest.input_bindings.clone(),
        _spec: PhantomData,
    };
    if recent.len() == MAX_PACKAGES {
        recent.pop_front();
    }
    recent.push_back(entry);
    module
}

fn leak_str(text: &str) -> &'static str {
    Box::leak(text.to_string().into_boxed_str())
}

fn leak_slice<T>(values: Vec<T>) -> &'static [T] {
    Box::leak(values.into_boxed_slice())
}

fn leak_str_slice(values: &[String]) -> &'static [&'static str] {
    leak_slice(values.iter().map(|value| leak_str(value)).collect())
}

fn static_param(param: &PackageParam) -> ParamSpec {
    ParamSpec {
        key: leak_str(&param.key),
        ty: match &param.ty {
            PackageParamType::Bool => ParamType::Bool,
            PackageParamType::Int { min, max, step } => ParamType::Int {
                min: *min,
                max: *max,
                step: *step,
            },
            PackageParamType::Fixed {
                scale,
                min,
                max,
                step,
            } => ParamType::Fixed {
                scale: *scale,
                min: *min,
                max: *max,
                step: *step,
            },
            PackageParamType::Enum { values } => ParamType::Enum {
                values: leak_str_slice(values),
            },
        },
        default: param.default,
        scope: match param.scope {
            PackageParamScope::World => ParamScope::World,
            PackageParamScope::Debug => ParamScope::Debug,
        },
        group: leak_str(&param.group),
        visible_if: param.visible_if.as_ref().map(|(key, equals)| VisibleIf {
            key: leak_str(key),
            equals: *equals,
        }),
    }
}

fn leak_manifest(manifest: &PackageManifest) -> &'static ModManifest {
    let params = manifest.params.iter().map(static_param).collect();
    let presentation = manifest
        .presentation
        .iter()
        .map(|payload| ModPayloadSpec {
            name: leak_str(&payload.name),
            fields: leak_slice(
                payload
                    .fields
                    .iter()
                    .map(|field| ModFieldSpec {
                        key: field.key,
                        name: leak_str(&field.name),
                        visibility: field.visibility,
                        required_bits: field.required_bits,
                    })
                    .collect(),
            ),
        })
        .collect();
    Box::leak(Box::new(ModManifest {
        id: leak_str(&manifest.id),
        version: manifest.version,
        engine_api: manifest.engine_api,
        load_after: leak_str_slice(&manifest.load_after),
        load_after_optional: leak_str_slice(&manifest.load_after_optional),
        conflicts: leak_str_slice(&manifest.conflicts),
        exclusive_groups: leak_str_slice(&manifest.exclusive_groups),
        params: leak_slice(params),
        actions: leak_str_slice(&manifest.actions),
        presentation: leak_slice(presentation),
    }))
}
