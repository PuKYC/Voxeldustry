//! API4 实际数据包目录入口：读取宿主指定的包目录并冻结模拟。
//!
//! 普通目录来源永久不可信；只有宿主显式构造的 [`TrustedPackage`] 才能提供
//! `engine` / `core` 清单，且其清单与声明/规则/视图文件都来自同一份宿主内存
//! 输入，不能与目录来源混用。目录读取只接受包内普通文件，逐步拒绝符号链接、
//! 非常规文件、路径越界、超限单文件、累计预算与重复包。清单校验和冻结分别复用
//! 已有的 [`preflight`] 与 [`Api4Preflight::compile_simulation`]，本模块不实现
//! 第二套编译器。

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::definition::{
    CompiledSimulation, DeclarationFile, Diagnostic, HostAuthorization, RuleCapabilities,
};

use super::api4::{
    preflight, Api4Error, Api4Manifest, Api4Preflight, ManifestInput, MAX_API4_PACKAGES,
    MAX_MANIFEST_BYTES, MAX_PATH_BYTES,
};

/// 单个声明 / 规则 / 视图源文件的字节上限。
pub const MAX_SOURCE_FILE_BYTES: usize = 1024 * 1024;
/// 单次加载所有包（含 manifest）的累计字节预算，同时也是单包累计预算。
pub const MAX_SOURCE_TOTAL_BYTES: usize = 8 * 1024 * 1024;
/// [`MAX_SOURCE_FILE_BYTES`] 的包级别名。
pub const MAX_PACKAGE_FILE_BYTES: usize = MAX_SOURCE_FILE_BYTES;
/// [`MAX_SOURCE_TOTAL_BYTES`] 的包级别名。
pub const MAX_PACKAGE_TOTAL_BYTES: usize = MAX_SOURCE_TOTAL_BYTES;

/// 宿主显式提供的可信包名称空间。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustedPackageKind {
    /// 宿主可信 `engine` 名称空间。
    Engine,
    /// 宿主可信 `core` 名称空间。
    Core,
}

/// 宿主可信包中的一份内存文件。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrustedFile {
    /// 包内相对路径，必须与清单声明一一对应。
    pub path: String,
    /// UTF-8 文件原文。
    pub source: String,
}

impl TrustedFile {
    /// 构造可信内存文件。
    pub fn new(path: impl Into<String>, source: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            source: source.into(),
        }
    }
}

/// 冻结定义中一份源文件的类别。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum FrozenSourceKind {
    /// `declarations` 文件。
    Declaration,
    /// `rules` 文件。
    Rule,
    /// `views` 文件。
    View,
}

/// 冻结定义中的一份内存源文件；`path` 只作为诊断与清单匹配标签，绝不用于文件系统访问。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrozenPackageFile {
    pub kind: FrozenSourceKind,
    pub path: String,
    pub source: String,
}

/// 冻结定义中的一个 API4 包（清单原文与声明的源文件）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrozenPackage {
    /// 宿主可信包类型；普通内容包为 `None`。
    pub trusted: Option<TrustedPackageKind>,
    /// 已通过预检的清单原文。
    pub manifest: String,
    /// 清单声明的全部内存文件。
    pub files: Vec<FrozenPackageFile>,
}

/// 可随存档保存的冻结 API4 包集合；恢复时只作为数据重新预检与编译，不访问磁盘。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FrozenPackageSet {
    pub packages: Vec<FrozenPackage>,
}

/// 宿主显式提供的可信 `engine` / `core` 包（清单与文件全部内嵌）。
///
/// 该类型只能由宿主 Rust 代码构造；普通包目录读取接口永远不会产生它，因此
/// 目录路径无法冒充可信来源。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrustedPackage {
    kind: TrustedPackageKind,
    source: String,
    manifest: String,
    files: Vec<TrustedFile>,
}

impl TrustedPackage {
    /// 构造可信包；`source` 仅作为诊断来源标签。
    pub fn new(
        kind: TrustedPackageKind,
        source: impl Into<String>,
        manifest: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            source: source.into(),
            manifest: manifest.into(),
            files: Vec::new(),
        }
    }

    /// 构造宿主可信 `engine` 包。
    pub fn engine(source: impl Into<String>, manifest: impl Into<String>) -> Self {
        Self::new(TrustedPackageKind::Engine, source, manifest)
    }

    /// 构造宿主可信 `core` 包。
    pub fn core(source: impl Into<String>, manifest: impl Into<String>) -> Self {
        Self::new(TrustedPackageKind::Core, source, manifest)
    }

    /// 追加一份宿主内存文件。
    pub fn with_file(mut self, path: impl Into<String>, source: impl Into<String>) -> Self {
        self.files.push(TrustedFile::new(path, source));
        self
    }

    /// 批量追加宿主内存文件。
    pub fn with_files<I, P, S>(mut self, files: I) -> Self
    where
        I: IntoIterator<Item = (P, S)>,
        P: Into<String>,
        S: Into<String>,
    {
        for (path, source) in files {
            self.files.push(TrustedFile::new(path, source));
        }
        self
    }

    /// 可信包种类。
    pub fn kind(&self) -> TrustedPackageKind {
        self.kind
    }

    /// 诊断来源标签。
    pub fn source_label(&self) -> &str {
        &self.source
    }

    /// 内嵌清单原文。
    pub fn manifest(&self) -> &str {
        &self.manifest
    }

    /// 内嵌文件列表。
    pub fn files(&self) -> &[TrustedFile] {
        &self.files
    }
}

/// 实际包来源读取、预检或冻结失败。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PackageSourceError {
    /// 文件系统读取失败。
    Io {
        package: String,
        path: String,
        message: String,
    },
    /// 包内路径非法或试图越界。
    UnsafePath {
        package: String,
        path: String,
        message: String,
    },
    /// 路径分量或文件是符号链接。
    Symlink { package: String, path: String },
    /// 需要的路径或路径分量不是目录。
    NotDirectory { package: String, path: String },
    /// 文件不是普通文件（目录、FIFO、设备等）。
    NotRegularFile { package: String, path: String },
    /// 文件不是合法 UTF-8。
    InvalidUtf8 {
        package: String,
        path: String,
        message: String,
    },
    /// 单文件超过上限。
    FileTooLarge {
        package: String,
        path: String,
        size: u64,
        limit: usize,
    },
    /// 单包累计超过预算。
    PackageBudgetExceeded {
        package: String,
        path: String,
        used: usize,
        limit: usize,
    },
    /// 本次加载的累计预算耗尽。
    LoadBudgetExceeded {
        package: String,
        path: String,
        used: usize,
        limit: usize,
    },
    /// 包数量超过 API4 上限。
    TooManyPackages { count: usize, limit: usize },
    /// 重复包（同一目录来源或重复来源标签）。
    DuplicatePackage { package: String, source: String },
    /// 同一包内文件重复。
    DuplicateFile { package: String, path: String },
    /// 可信包提供了清单未声明的文件。
    UndeclaredFile { package: String, path: String },
    /// 清单声明的文件缺失。
    MissingFile { package: String, path: String },
    /// 来源标签或可信来源与清单不一致。
    SourceMismatch { package: String, message: String },
    /// 冻结存档声称可信的内置包与宿主提供的内置内容不一致。
    TrustedDefinitionMismatch { package: String, message: String },
    /// 内部映射辅助错误（预检已通过后仍无法取得 id）。
    InvalidSource {
        package: String,
        path: String,
        message: String,
    },
    /// 复用 `preflight_api4` 的清单错误。
    Preflight(Api4Error),
    /// 复用 `compile_simulation` 的编译诊断。
    Compile(Diagnostic),
}

fn display_location(package: &str, path: &str) -> String {
    match (package.is_empty(), path.is_empty()) {
        (true, _) => path.to_string(),
        (false, true) => package.to_string(),
        (false, false) => format!("{package}/{path}"),
    }
}

impl std::fmt::Display for PackageSourceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io {
                package,
                path,
                message,
            } => write!(
                formatter,
                "{}: 读取失败：{message}",
                display_location(package, path)
            ),
            Self::UnsafePath {
                package,
                path,
                message,
            } => write!(
                formatter,
                "{}: 非法包内路径：{message}",
                display_location(package, path)
            ),
            Self::Symlink { package, path } => write!(
                formatter,
                "{}: 不允许符号链接",
                display_location(package, path)
            ),
            Self::NotDirectory { package, path } => write!(
                formatter,
                "{}: 路径分量不是目录",
                display_location(package, path)
            ),
            Self::NotRegularFile { package, path } => write!(
                formatter,
                "{}: 不是普通文件",
                display_location(package, path)
            ),
            Self::InvalidUtf8 {
                package,
                path,
                message,
            } => write!(
                formatter,
                "{}: 不是合法 UTF-8：{message}",
                display_location(package, path)
            ),
            Self::FileTooLarge {
                package,
                path,
                size,
                limit,
            } => write!(
                formatter,
                "{}: 文件大小 {size} 字节超过单文件上限 {limit} 字节",
                display_location(package, path)
            ),
            Self::PackageBudgetExceeded {
                package,
                path,
                used,
                limit,
            } => write!(
                formatter,
                "{}: 单包累计 {used} 字节超过预算 {limit} 字节",
                display_location(package, path)
            ),
            Self::LoadBudgetExceeded {
                package,
                path,
                used,
                limit,
            } => write!(
                formatter,
                "{}: 本次加载累计 {used} 字节超过预算 {limit} 字节",
                display_location(package, path)
            ),
            Self::TooManyPackages { count, limit } => {
                write!(formatter, "包数量 {count} 超过上限 {limit}")
            }
            Self::DuplicatePackage { package, source } => {
                write!(formatter, "重复包：{}", display_location(package, source))
            }
            Self::DuplicateFile { package, path } => write!(
                formatter,
                "{}: 包内文件重复",
                display_location(package, path)
            ),
            Self::UndeclaredFile { package, path } => write!(
                formatter,
                "{}: 可信包文件未在清单中声明",
                display_location(package, path)
            ),
            Self::MissingFile { package, path } => write!(
                formatter,
                "{}: 缺少清单声明的文件",
                display_location(package, path)
            ),
            Self::SourceMismatch { package, message } => {
                write!(formatter, "{package}: 包来源不能混用：{message}")
            }
            Self::TrustedDefinitionMismatch { package, message } => {
                write!(formatter, "{package}: 可信内置包定义不匹配：{message}")
            }
            Self::InvalidSource {
                package,
                path,
                message,
            } => write!(
                formatter,
                "{}: 包来源无效：{message}",
                display_location(package, path)
            ),
            Self::Preflight(error) => error.fmt(formatter),
            Self::Compile(diagnostic) => diagnostic.fmt(formatter),
        }
    }
}

impl std::error::Error for PackageSourceError {}

/// 读取并预检后的实际包集合，可复用现有入口冻结为 [`CompiledSimulation`]。
#[derive(Clone, Debug)]
pub struct PackageSet {
    preflight: Api4Preflight,
    declarations: Vec<DeclarationFile>,
    rules: Vec<DeclarationFile>,
    views: Vec<DeclarationFile>,
    sources: BTreeMap<String, String>,
    manifests: BTreeMap<String, String>,
}

impl PackageSet {
    /// 从宿主指定的普通目录与宿主显式提供的可信包加载并预检。
    ///
    /// `directories` 中的目录永远按不可信普通包读取；即使目录里写着
    /// `engine` / `core`，也会被 `preflight_api4` 拒绝。可信包只能通过
    /// `trusted` 传入内嵌清单与文件。
    pub fn load(
        directories: &[PathBuf],
        trusted: &[TrustedPackage],
    ) -> Result<Self, PackageSourceError> {
        let count = directories.len().saturating_add(trusted.len());
        if count > MAX_API4_PACKAGES {
            return Err(PackageSourceError::TooManyPackages {
                count,
                limit: MAX_API4_PACKAGES,
            });
        }

        let mut load_used = 0usize;
        let mut seen_sources = BTreeSet::new();
        let mut pending = Vec::with_capacity(count);
        collect_directory_inputs(directories, &mut seen_sources, &mut load_used, &mut pending)?;
        collect_trusted_inputs(trusted, &mut seen_sources, &mut load_used, &mut pending)?;

        let manifest_inputs: Vec<ManifestInput> = pending
            .iter()
            .map(|entry| match entry.origin {
                Origin::Directory { .. } => {
                    ManifestInput::new(entry.source.clone(), entry.manifest_text.clone())
                }
                Origin::Trusted { index } => match trusted[index].kind {
                    TrustedPackageKind::Engine => ManifestInput::trusted_engine(
                        entry.source.clone(),
                        entry.manifest_text.clone(),
                    ),
                    TrustedPackageKind::Core => ManifestInput::trusted_core(
                        entry.source.clone(),
                        entry.manifest_text.clone(),
                    ),
                },
            })
            .collect();
        let preflight = preflight(&manifest_inputs).map_err(PackageSourceError::Preflight)?;

        let mut by_id: BTreeMap<String, PendingInput> = BTreeMap::new();
        for entry in pending {
            let id = extract_manifest_id(&entry)?;
            if by_id.insert(id.clone(), entry).is_some() {
                return Err(PackageSourceError::DuplicatePackage {
                    package: id,
                    source: "manifest id".to_string(),
                });
            }
        }

        let mut declarations = Vec::new();
        let mut rules = Vec::new();
        let mut views = Vec::new();
        let mut sources = BTreeMap::new();
        let mut manifests = BTreeMap::new();
        for id in preflight.order() {
            let entry = by_id
                .remove(id)
                .ok_or_else(|| PackageSourceError::InvalidSource {
                    package: id.clone(),
                    path: "mod.json".to_string(),
                    message: "预检清单与实际输入无法一一对应".to_string(),
                })?;
            let manifest =
                preflight
                    .manifest(id)
                    .ok_or_else(|| PackageSourceError::InvalidSource {
                        package: id.clone(),
                        path: "mod.json".to_string(),
                        message: "预检清单缺少包".to_string(),
                    })?;
            ensure_origin_trust(&entry.origin, manifest, id, trusted)?;
            sources.insert(id.clone(), entry.source.clone());
            manifests.insert(id.clone(), entry.manifest_text.clone());
            let mut package_used = entry.manifest_bytes;
            match entry.origin {
                Origin::Directory { root } => {
                    load_directory_group(
                        id,
                        &root,
                        &manifest.declarations,
                        &mut package_used,
                        &mut load_used,
                        &mut declarations,
                    )?;
                    load_directory_group(
                        id,
                        &root,
                        &manifest.rules,
                        &mut package_used,
                        &mut load_used,
                        &mut rules,
                    )?;
                    load_directory_group(
                        id,
                        &root,
                        &manifest.views,
                        &mut package_used,
                        &mut load_used,
                        &mut views,
                    )?;
                }
                Origin::Trusted { index } => {
                    let mut remaining = prepare_trusted_files(
                        id,
                        &trusted[index],
                        &mut package_used,
                        &mut load_used,
                    )?;
                    consume_trusted_group(
                        id,
                        &manifest.declarations,
                        &mut remaining,
                        &mut declarations,
                    )?;
                    consume_trusted_group(id, &manifest.rules, &mut remaining, &mut rules)?;
                    consume_trusted_group(id, &manifest.views, &mut remaining, &mut views)?;
                    if let Some((path, _)) = remaining.into_iter().next() {
                        return Err(PackageSourceError::UndeclaredFile {
                            package: id.clone(),
                            path: path.to_string(),
                        });
                    }
                }
            }
        }

        Ok(Self {
            preflight,
            declarations,
            rules,
            views,
            sources,
            manifests,
        })
    }

    /// 从存档中的冻结包集合恢复。所有路径只用于清单匹配与诊断，绝不访问文件系统。
    ///
    /// 存档中的 `trusted` 只是待校验声明：`trusted` 参数由宿主显式提供可信内置包
    /// 内容，只有在清单原文与全套文件路径、类别和内容都与宿主内置包完全一致时，
    /// 才把对应冻结包按可信来源送入预检；不匹配或宿主未提供时明确拒绝。普通冻结包
    /// 不要求与当前磁盘内容一致，实际编译始终使用存档内的冻结数据。
    pub fn load_frozen(
        frozen: &FrozenPackageSet,
        trusted: &[TrustedPackage],
    ) -> Result<Self, PackageSourceError> {
        let count = frozen.packages.len();
        if count > MAX_API4_PACKAGES {
            return Err(PackageSourceError::TooManyPackages {
                count,
                limit: MAX_API4_PACKAGES,
            });
        }
        let mut load_used = 0usize;
        let mut seen_sources = BTreeSet::new();
        let mut manifest_inputs = Vec::with_capacity(count);
        let mut pending = Vec::with_capacity(count);
        let mut package_manifest_used = Vec::with_capacity(count);
        for (index, package) in frozen.packages.iter().enumerate() {
            let source = format!("frozen[{index}]");
            if !seen_sources.insert(source.clone()) {
                return Err(PackageSourceError::DuplicatePackage {
                    package: String::new(),
                    source,
                });
            }
            if package.manifest.len() > MAX_MANIFEST_BYTES {
                return Err(PackageSourceError::FileTooLarge {
                    package: source,
                    path: "mod.json".to_string(),
                    size: package.manifest.len() as u64,
                    limit: MAX_MANIFEST_BYTES,
                });
            }
            let mut package_used = 0usize;
            charge_budget(
                &source,
                "mod.json",
                package.manifest.len(),
                &mut package_used,
                &mut load_used,
            )?;
            package_manifest_used.push(package_used);
            verify_frozen_trusted_package(&source, package, trusted)?;
            let input = match package.trusted {
                None => ManifestInput::new(source.clone(), package.manifest.clone()),
                Some(TrustedPackageKind::Engine) => {
                    ManifestInput::trusted_engine(source.clone(), package.manifest.clone())
                }
                Some(TrustedPackageKind::Core) => {
                    ManifestInput::trusted_core(source.clone(), package.manifest.clone())
                }
            };
            manifest_inputs.push(input);
            pending.push((source, package));
        }

        let preflight = preflight(&manifest_inputs).map_err(PackageSourceError::Preflight)?;

        let mut by_id: BTreeMap<String, usize> = BTreeMap::new();
        for (index, (source, package)) in pending.iter().enumerate() {
            let value: serde_json::Value =
                serde_json::from_str(&package.manifest).map_err(|error| {
                    PackageSourceError::InvalidSource {
                        package: source.clone(),
                        path: "mod.json".to_string(),
                        message: error.to_string(),
                    }
                })?;
            let id = value
                .get("id")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| PackageSourceError::InvalidSource {
                    package: source.clone(),
                    path: "mod.json".to_string(),
                    message: "清单缺少字符串 id".to_string(),
                })?
                .to_owned();
            if by_id.insert(id.clone(), index).is_some() {
                return Err(PackageSourceError::DuplicatePackage {
                    package: id,
                    source: "manifest id".to_string(),
                });
            }
        }

        let mut declarations = Vec::new();
        let mut rules = Vec::new();
        let mut views = Vec::new();
        let mut sources = BTreeMap::new();
        let mut manifests = BTreeMap::new();
        for id in preflight.order() {
            let &index = by_id
                .get(id)
                .ok_or_else(|| PackageSourceError::InvalidSource {
                    package: id.clone(),
                    path: "mod.json".to_string(),
                    message: "预检清单与实际冻结输入无法一一对应".to_string(),
                })?;
            let (source_label, package) = &pending[index];
            let package: &FrozenPackage = *package;
            let manifest =
                preflight
                    .manifest(id)
                    .ok_or_else(|| PackageSourceError::InvalidSource {
                        package: id.clone(),
                        path: "mod.json".to_string(),
                        message: "预检清单缺少包".to_string(),
                    })?;
            match package.trusted {
                None if !manifest.trusted_engine && !manifest.trusted_core => {}
                Some(TrustedPackageKind::Engine)
                    if manifest.trusted_engine && !manifest.trusted_core => {}
                Some(TrustedPackageKind::Core)
                    if manifest.trusted_core && !manifest.trusted_engine => {}
                _ => {
                    return Err(PackageSourceError::SourceMismatch {
                        package: id.clone(),
                        message: "冻结包来源与清单可信标记不一致".to_string(),
                    })
                }
            }
            sources.insert(id.clone(), source_label.to_string());
            manifests.insert(id.clone(), package.manifest.clone());
            let mut package_used = package_manifest_used[index];
            let mut remaining =
                prepare_frozen_files(id, package, &mut package_used, &mut load_used)?;
            consume_frozen_group(
                id,
                FrozenSourceKind::Declaration,
                &manifest.declarations,
                &mut remaining,
                &mut declarations,
            )?;
            consume_frozen_group(
                id,
                FrozenSourceKind::Rule,
                &manifest.rules,
                &mut remaining,
                &mut rules,
            )?;
            consume_frozen_group(
                id,
                FrozenSourceKind::View,
                &manifest.views,
                &mut remaining,
                &mut views,
            )?;
            if let Some((path, _)) = remaining.into_iter().next() {
                return Err(PackageSourceError::UndeclaredFile {
                    package: id.clone(),
                    path,
                });
            }
        }

        Ok(Self {
            preflight,
            declarations,
            rules,
            views,
            sources,
            manifests,
        })
    }

    /// 导出当前已校验的包集合为可随存档冻结的内存定义（不含目录路径）。
    pub fn frozen(&self) -> FrozenPackageSet {
        let mut files_by_path = BTreeMap::new();
        for file in self
            .declarations
            .iter()
            .chain(self.rules.iter())
            .chain(self.views.iter())
        {
            files_by_path.insert(
                (file.package.as_str(), file.file.as_str()),
                file.source.as_str(),
            );
        }
        let mut packages = Vec::with_capacity(self.preflight.order().len());
        for id in self.preflight.order() {
            let manifest = self
                .preflight
                .manifest(id)
                .expect("preflight order contains manifest");
            let trusted = if manifest.trusted_engine {
                Some(TrustedPackageKind::Engine)
            } else if manifest.trusted_core {
                Some(TrustedPackageKind::Core)
            } else {
                None
            };
            let mut files = Vec::new();
            for (kind, paths) in [
                (FrozenSourceKind::Declaration, &manifest.declarations),
                (FrozenSourceKind::Rule, &manifest.rules),
                (FrozenSourceKind::View, &manifest.views),
            ] {
                for path in paths {
                    let source = files_by_path
                        .get(&(id.as_str(), path.as_str()))
                        .expect("validated package source file");
                    files.push(FrozenPackageFile {
                        kind,
                        path: path.clone(),
                        source: (*source).to_owned(),
                    });
                }
            }
            packages.push(FrozenPackage {
                trusted,
                manifest: self
                    .manifests
                    .get(id)
                    .expect("validated package manifest")
                    .clone(),
                files,
            });
        }
        FrozenPackageSet { packages }
    }

    /// 预检结果。
    pub fn preflight(&self) -> &Api4Preflight {
        &self.preflight
    }

    /// 按稳定顺序读取的声明文件。
    pub fn declarations(&self) -> &[DeclarationFile] {
        &self.declarations
    }

    /// 按稳定顺序读取的规则文件。
    pub fn rules(&self) -> &[DeclarationFile] {
        &self.rules
    }

    /// 按稳定顺序读取的视图文件。
    pub fn views(&self) -> &[DeclarationFile] {
        &self.views
    }

    /// 某包的诊断来源标签。
    pub fn source_of(&self, id: &str) -> Option<&str> {
        self.sources.get(id).map(String::as_str)
    }

    /// 通过已有 [`Api4Preflight::compile_simulation`] 冻结模拟。
    pub fn compile_simulation(
        &self,
        host: &HostAuthorization,
        capabilities: &RuleCapabilities,
    ) -> Result<CompiledSimulation, PackageSourceError> {
        self.preflight
            .compile_simulation(
                &self.declarations,
                &self.rules,
                &self.views,
                host,
                capabilities,
            )
            .map_err(PackageSourceError::Compile)
    }

    /// [`Self::compile_simulation`] 的短别名。
    pub fn compile(
        &self,
        host: &HostAuthorization,
        capabilities: &RuleCapabilities,
    ) -> Result<CompiledSimulation, PackageSourceError> {
        self.compile_simulation(host, capabilities)
    }
}

/// 便捷入口：按任意路径迭代器加载普通包目录与宿主可信包。
pub fn load_packages<I, P>(
    directories: I,
    trusted: &[TrustedPackage],
) -> Result<PackageSet, PackageSourceError>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    let directories: Vec<PathBuf> = directories
        .into_iter()
        .map(|path| path.as_ref().to_path_buf())
        .collect();
    PackageSet::load(&directories, trusted)
}

enum Origin {
    Directory { root: PathBuf },
    Trusted { index: usize },
}

struct PendingInput {
    origin: Origin,
    source: String,
    manifest_text: String,
    manifest_bytes: usize,
}

fn collect_directory_inputs(
    directories: &[PathBuf],
    seen_sources: &mut BTreeSet<String>,
    load_used: &mut usize,
    pending: &mut Vec<PendingInput>,
) -> Result<(), PackageSourceError> {
    let mut seen_roots = BTreeSet::new();
    for root in directories {
        let canonical = validate_package_root(root)?;
        if !seen_roots.insert(canonical.clone()) {
            return Err(PackageSourceError::DuplicatePackage {
                package: String::new(),
                source: root.display().to_string(),
            });
        }
        let source = format!("{}/mod.json", root.display());
        if !seen_sources.insert(source.clone()) {
            return Err(PackageSourceError::DuplicatePackage {
                package: String::new(),
                source,
            });
        }
        let label = root.display().to_string();
        let mut package_used = 0usize;
        let manifest_text = read_regular_file(
            &label,
            &canonical,
            "mod.json",
            MAX_MANIFEST_BYTES,
            &mut package_used,
            load_used,
        )?;
        pending.push(PendingInput {
            origin: Origin::Directory { root: canonical },
            source,
            manifest_text,
            manifest_bytes: package_used,
        });
    }
    Ok(())
}

fn collect_trusted_inputs(
    trusted: &[TrustedPackage],
    seen_sources: &mut BTreeSet<String>,
    load_used: &mut usize,
    pending: &mut Vec<PendingInput>,
) -> Result<(), PackageSourceError> {
    for (index, package) in trusted.iter().enumerate() {
        let source = if package.source.is_empty() {
            format!("trusted[{index}]")
        } else {
            package.source.clone()
        };
        if !seen_sources.insert(source.clone()) {
            return Err(PackageSourceError::DuplicatePackage {
                package: String::new(),
                source,
            });
        }
        let manifest = package.manifest.clone();
        if manifest.len() > MAX_MANIFEST_BYTES {
            return Err(PackageSourceError::FileTooLarge {
                package: source,
                path: "mod.json".to_string(),
                size: manifest.len() as u64,
                limit: MAX_MANIFEST_BYTES,
            });
        }
        let mut package_used = 0usize;
        charge_budget(
            &source,
            "mod.json",
            manifest.len(),
            &mut package_used,
            load_used,
        )?;
        pending.push(PendingInput {
            origin: Origin::Trusted { index },
            source,
            manifest_text: manifest,
            manifest_bytes: package_used,
        });
    }
    Ok(())
}

fn extract_manifest_id(entry: &PendingInput) -> Result<String, PackageSourceError> {
    let value: serde_json::Value = serde_json::from_str(&entry.manifest_text).map_err(|error| {
        PackageSourceError::InvalidSource {
            package: entry.source.clone(),
            path: "mod.json".to_string(),
            message: error.to_string(),
        }
    })?;
    value
        .get("id")
        .and_then(serde_json::Value::as_str)
        .map(ToOwned::to_owned)
        .ok_or_else(|| PackageSourceError::InvalidSource {
            package: entry.source.clone(),
            path: "mod.json".to_string(),
            message: "清单缺少字符串 id".to_string(),
        })
}

fn ensure_origin_trust(
    origin: &Origin,
    manifest: &Api4Manifest,
    package: &str,
    trusted: &[TrustedPackage],
) -> Result<(), PackageSourceError> {
    match origin {
        Origin::Directory { .. } => {
            if manifest.trusted_engine || manifest.trusted_core {
                return Err(PackageSourceError::SourceMismatch {
                    package: package.to_string(),
                    message: "普通目录来源不能被标记为宿主可信包".to_string(),
                });
            }
            Ok(())
        }
        Origin::Trusted { index } => match trusted[*index].kind {
            TrustedPackageKind::Engine if manifest.trusted_engine && !manifest.trusted_core => {
                Ok(())
            }
            TrustedPackageKind::Core if manifest.trusted_core && !manifest.trusted_engine => Ok(()),
            TrustedPackageKind::Engine => Err(PackageSourceError::SourceMismatch {
                package: package.to_string(),
                message: "可信 engine 来源与清单可信标记不一致".to_string(),
            }),
            TrustedPackageKind::Core => Err(PackageSourceError::SourceMismatch {
                package: package.to_string(),
                message: "可信 core 来源与清单可信标记不一致".to_string(),
            }),
        },
    }
}

fn verify_frozen_trusted_package(
    source: &str,
    frozen: &FrozenPackage,
    trusted: &[TrustedPackage],
) -> Result<(), PackageSourceError> {
    let Some(kind) = frozen.trusted else {
        return Ok(());
    };
    let mut found_kind = false;
    let mut reasons = Vec::new();
    for candidate in trusted.iter().filter(|candidate| candidate.kind == kind) {
        found_kind = true;
        match compare_trusted_package(frozen, candidate) {
            Ok(()) => return Ok(()),
            Err(reason) => reasons.push(format!("{}：{reason}", candidate.source_label())),
        }
    }
    let message = if found_kind {
        format!("冻结可信包与宿主内置内容不一致（{}）", reasons.join("；"))
    } else {
        format!("宿主未提供可信 {kind:?} 内置包")
    };
    Err(PackageSourceError::TrustedDefinitionMismatch {
        package: source.to_string(),
        message,
    })
}

fn compare_trusted_package(
    frozen: &FrozenPackage,
    expected: &TrustedPackage,
) -> Result<(), String> {
    if frozen.manifest != expected.manifest {
        return Err("清单原文不一致".to_string());
    }
    let expected_kinds = manifest_source_kinds(&expected.manifest)?;
    let mut expected_files = BTreeMap::new();
    for file in &expected.files {
        if expected_files
            .insert(file.path.as_str(), file.source.as_str())
            .is_some()
        {
            return Err(format!("宿主内置包文件重复：{}", file.path));
        }
    }
    let mut frozen_files = BTreeMap::new();
    for file in &frozen.files {
        if frozen_files.insert(file.path.as_str(), file).is_some() {
            return Err(format!("冻结包文件重复：{}", file.path));
        }
    }
    for (path, source) in &expected_files {
        let Some(expected_kind) = expected_kinds.get(*path) else {
            return Err(format!("宿主内置包包含清单未声明的文件 {path}"));
        };
        let Some(frozen_file) = frozen_files.get(*path) else {
            return Err(format!("缺少宿主内置文件 {path}"));
        };
        if frozen_file.kind != *expected_kind {
            return Err(format!("文件 {path} 类别不一致"));
        }
        if frozen_file.source.as_str() != *source {
            return Err(format!("文件 {path} 内容不一致"));
        }
    }
    for path in frozen_files.keys() {
        if !expected_files.contains_key(*path) {
            return Err(format!("冻结包多出宿主内置未提供的文件 {path}"));
        }
    }
    for path in expected_kinds.keys() {
        if !expected_files.contains_key(path.as_str()) {
            return Err(format!("宿主内置包缺少清单声明的文件 {path}"));
        }
    }
    Ok(())
}

fn manifest_source_kinds(manifest: &str) -> Result<BTreeMap<String, FrozenSourceKind>, String> {
    let value: serde_json::Value =
        serde_json::from_str(manifest).map_err(|_| "宿主内置清单不是合法 JSON".to_string())?;
    let mut kinds = BTreeMap::new();
    for (field, kind) in [
        ("declarations", FrozenSourceKind::Declaration),
        ("rules", FrozenSourceKind::Rule),
        ("views", FrozenSourceKind::View),
    ] {
        let Some(items) = value.get(field).and_then(serde_json::Value::as_array) else {
            continue;
        };
        for item in items {
            let Some(path) = item.as_str() else {
                return Err(format!("宿主内置清单 {field} 含非字符串路径"));
            };
            kinds.insert(path.to_string(), kind);
        }
    }
    Ok(kinds)
}

fn validate_package_root(root: &Path) -> Result<PathBuf, PackageSourceError> {
    let label = root.display().to_string();
    let metadata = fs::symlink_metadata(root).map_err(|error| PackageSourceError::Io {
        package: String::new(),
        path: label.clone(),
        message: error.to_string(),
    })?;
    if metadata.file_type().is_symlink() {
        return Err(PackageSourceError::Symlink {
            package: String::new(),
            path: label,
        });
    }
    if !metadata.is_dir() {
        return Err(PackageSourceError::NotDirectory {
            package: String::new(),
            path: label,
        });
    }
    fs::canonicalize(root).map_err(|error| PackageSourceError::Io {
        package: String::new(),
        path: label,
        message: error.to_string(),
    })
}

fn validate_source_path(package: &str, path: &str) -> Result<(), PackageSourceError> {
    let invalid = |message: &str| PackageSourceError::UnsafePath {
        package: package.to_string(),
        path: path.to_string(),
        message: message.to_string(),
    };
    if path.is_empty() {
        return Err(invalid("路径不能为空"));
    }
    if path.len() > MAX_PATH_BYTES {
        return Err(invalid("路径超过长度上限"));
    }
    if path.chars().any(char::is_control) {
        return Err(invalid("路径含控制字符"));
    }
    if path.contains('\\') {
        return Err(invalid("路径不能包含反斜杠"));
    }
    if path.starts_with('/') || path.contains(':') {
        return Err(invalid("路径必须是包内相对路径，不能越界"));
    }
    if path
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(invalid("路径不能包含空段、\".\" 或 \"..\"，不能越界"));
    }
    Ok(())
}

fn read_regular_file(
    package: &str,
    root: &Path,
    relative: &str,
    limit: usize,
    package_used: &mut usize,
    load_used: &mut usize,
) -> Result<String, PackageSourceError> {
    validate_source_path(package, relative)?;
    let parts: Vec<&str> = relative.split('/').collect();
    let mut current = root.to_path_buf();
    let mut final_metadata = None;
    for (index, part) in parts.iter().enumerate() {
        current.push(part);
        let metadata = fs::symlink_metadata(&current).map_err(|error| PackageSourceError::Io {
            package: package.to_string(),
            path: relative.to_string(),
            message: error.to_string(),
        })?;
        if metadata.file_type().is_symlink() {
            return Err(PackageSourceError::Symlink {
                package: package.to_string(),
                path: relative.to_string(),
            });
        }
        if index + 1 == parts.len() {
            if !metadata.file_type().is_file() {
                return Err(PackageSourceError::NotRegularFile {
                    package: package.to_string(),
                    path: relative.to_string(),
                });
            }
            final_metadata = Some(metadata);
        } else if !metadata.is_dir() {
            return Err(PackageSourceError::NotDirectory {
                package: package.to_string(),
                path: relative.to_string(),
            });
        }
    }
    let metadata = final_metadata.ok_or_else(|| PackageSourceError::UnsafePath {
        package: package.to_string(),
        path: relative.to_string(),
        message: "路径为空".to_string(),
    })?;
    if metadata.len() > limit as u64 {
        return Err(PackageSourceError::FileTooLarge {
            package: package.to_string(),
            path: relative.to_string(),
            size: metadata.len(),
            limit,
        });
    }
    let file = File::open(&current).map_err(|error| PackageSourceError::Io {
        package: package.to_string(),
        path: relative.to_string(),
        message: error.to_string(),
    })?;
    let opened_metadata = file.metadata().map_err(|error| PackageSourceError::Io {
        package: package.to_string(),
        path: relative.to_string(),
        message: error.to_string(),
    })?;
    if !opened_metadata.file_type().is_file() {
        return Err(PackageSourceError::NotRegularFile {
            package: package.to_string(),
            path: relative.to_string(),
        });
    }
    let mut bytes = Vec::with_capacity(metadata.len().min(limit as u64) as usize);
    let mut limited = file.take(limit as u64 + 1);
    limited
        .read_to_end(&mut bytes)
        .map_err(|error| PackageSourceError::Io {
            package: package.to_string(),
            path: relative.to_string(),
            message: error.to_string(),
        })?;
    if bytes.len() > limit {
        return Err(PackageSourceError::FileTooLarge {
            package: package.to_string(),
            path: relative.to_string(),
            size: bytes.len() as u64,
            limit,
        });
    }
    let text = String::from_utf8(bytes).map_err(|error| PackageSourceError::InvalidUtf8 {
        package: package.to_string(),
        path: relative.to_string(),
        message: error.to_string(),
    })?;
    charge_budget(package, relative, text.len(), package_used, load_used)?;
    Ok(text)
}

fn load_directory_group(
    package: &str,
    root: &Path,
    paths: &[String],
    package_used: &mut usize,
    load_used: &mut usize,
    output: &mut Vec<DeclarationFile>,
) -> Result<(), PackageSourceError> {
    for path in paths {
        let text = read_regular_file(
            package,
            root,
            path,
            MAX_SOURCE_FILE_BYTES,
            package_used,
            load_used,
        )?;
        output.push(DeclarationFile::new(package, path.clone(), text));
    }
    Ok(())
}

fn prepare_frozen_files<'a>(
    package: &str,
    frozen: &'a FrozenPackage,
    package_used: &mut usize,
    load_used: &mut usize,
) -> Result<BTreeMap<String, (FrozenSourceKind, &'a str)>, PackageSourceError> {
    let mut remaining = BTreeMap::new();
    for file in &frozen.files {
        validate_source_path(package, &file.path)?;
        if remaining
            .insert(file.path.clone(), (file.kind, file.source.as_str()))
            .is_some()
        {
            return Err(PackageSourceError::DuplicateFile {
                package: package.to_string(),
                path: file.path.clone(),
            });
        }
        if file.source.len() > MAX_SOURCE_FILE_BYTES {
            return Err(PackageSourceError::FileTooLarge {
                package: package.to_string(),
                path: file.path.clone(),
                size: file.source.len() as u64,
                limit: MAX_SOURCE_FILE_BYTES,
            });
        }
        charge_budget(
            package,
            &file.path,
            file.source.len(),
            package_used,
            load_used,
        )?;
    }
    Ok(remaining)
}

fn consume_frozen_group(
    package: &str,
    expected: FrozenSourceKind,
    paths: &[String],
    remaining: &mut BTreeMap<String, (FrozenSourceKind, &str)>,
    output: &mut Vec<DeclarationFile>,
) -> Result<(), PackageSourceError> {
    for path in paths {
        let Some((kind, source)) = remaining.remove(path.as_str()) else {
            return Err(PackageSourceError::MissingFile {
                package: package.to_string(),
                path: path.clone(),
            });
        };
        if kind != expected {
            return Err(PackageSourceError::InvalidSource {
                package: package.to_string(),
                path: path.clone(),
                message: "文件类别与清单声明不一致".to_string(),
            });
        }
        output.push(DeclarationFile::new(
            package,
            path.clone(),
            source.to_string(),
        ));
    }
    Ok(())
}

fn prepare_trusted_files<'a>(
    package_id: &str,
    package: &'a TrustedPackage,
    package_used: &mut usize,
    load_used: &mut usize,
) -> Result<BTreeMap<&'a str, &'a str>, PackageSourceError> {
    let mut remaining = BTreeMap::new();
    for file in &package.files {
        validate_source_path(package_id, &file.path)?;
        if remaining
            .insert(file.path.as_str(), file.source.as_str())
            .is_some()
        {
            return Err(PackageSourceError::DuplicateFile {
                package: package_id.to_string(),
                path: file.path.clone(),
            });
        }
        if file.source.len() > MAX_SOURCE_FILE_BYTES {
            return Err(PackageSourceError::FileTooLarge {
                package: package_id.to_string(),
                path: file.path.clone(),
                size: file.source.len() as u64,
                limit: MAX_SOURCE_FILE_BYTES,
            });
        }
        charge_budget(
            package_id,
            &file.path,
            file.source.len(),
            package_used,
            load_used,
        )?;
    }
    Ok(remaining)
}

fn consume_trusted_group(
    package: &str,
    paths: &[String],
    remaining: &mut BTreeMap<&str, &str>,
    output: &mut Vec<DeclarationFile>,
) -> Result<(), PackageSourceError> {
    for path in paths {
        let Some(text) = remaining.remove(path.as_str()) else {
            return Err(PackageSourceError::MissingFile {
                package: package.to_string(),
                path: path.clone(),
            });
        };
        output.push(DeclarationFile::new(
            package,
            path.clone(),
            text.to_string(),
        ));
    }
    Ok(())
}

fn charge_budget(
    package: &str,
    path: &str,
    bytes: usize,
    package_used: &mut usize,
    load_used: &mut usize,
) -> Result<(), PackageSourceError> {
    *package_used = package_used.checked_add(bytes).ok_or_else(|| {
        PackageSourceError::PackageBudgetExceeded {
            package: package.to_string(),
            path: path.to_string(),
            used: usize::MAX,
            limit: MAX_SOURCE_TOTAL_BYTES,
        }
    })?;
    if *package_used > MAX_SOURCE_TOTAL_BYTES {
        return Err(PackageSourceError::PackageBudgetExceeded {
            package: package.to_string(),
            path: path.to_string(),
            used: *package_used,
            limit: MAX_SOURCE_TOTAL_BYTES,
        });
    }
    *load_used =
        load_used
            .checked_add(bytes)
            .ok_or_else(|| PackageSourceError::LoadBudgetExceeded {
                package: package.to_string(),
                path: path.to_string(),
                used: usize::MAX,
                limit: MAX_SOURCE_TOTAL_BYTES,
            })?;
    if *load_used > MAX_SOURCE_TOTAL_BYTES {
        return Err(PackageSourceError::LoadBudgetExceeded {
            package: package.to_string(),
            path: path.to_string(),
            used: *load_used,
            limit: MAX_SOURCE_TOTAL_BYTES,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::RulePhase;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    const ENGINE_MANIFEST: &str = include_str!("../../tests/fixtures/incubator/engine/mod.json");
    const ENGINE_IDENTITY: &str =
        include_str!("../../tests/fixtures/incubator/engine/data/identity.jsonc");
    const LAB_MANIFEST: &str = include_str!("../../tests/fixtures/incubator/lab/mod.json");

    fn fixture_lab() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/incubator/lab")
    }

    fn embedded_engine() -> TrustedPackage {
        TrustedPackage::engine("embedded/engine/mod.json", ENGINE_MANIFEST)
            .with_file("data/identity.jsonc", ENGINE_IDENTITY)
    }

    fn simple_manifest(id: &str, extra: &str) -> String {
        format!(r#"{{"id":"{id}","version":1,"engine_api":4{extra}}}"#)
    }

    static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    struct TempPackage {
        path: PathBuf,
    }

    impl TempPackage {
        fn new(label: &str) -> Self {
            let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |duration| duration.as_nanos());
            let path = std::env::temp_dir().join(format!(
                "voxeldustry-package-source-{}-{label}-{nanos}-{sequence}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("创建临时包目录");
            Self { path }
        }

        fn path(&self) -> PathBuf {
            self.path.clone()
        }

        fn write(&self, relative: &str, text: &str) {
            let target = self.path.join(relative);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).expect("创建父目录");
            }
            fs::write(target, text).expect("写入临时包文件");
        }

        fn write_bytes(&self, relative: &str, bytes: &[u8]) {
            let target = self.path.join(relative);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).expect("创建父目录");
            }
            fs::write(target, bytes).expect("写入临时包文件");
        }
    }

    impl Drop for TempPackage {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn frozen_package_set_roundtrips_and_rejects_tampering() {
        let set = PackageSet::load(&[fixture_lab()], &[embedded_engine()]).unwrap();
        let frozen = set.frozen();
        let restored = PackageSet::load_frozen(&frozen, &[embedded_engine()]).unwrap();
        let host = HostAuthorization::with_stable_entity_id();
        let capabilities = RuleCapabilities::with_core_ops();
        let original = set.compile_simulation(&host, &capabilities).unwrap();
        let reloaded = restored.compile_simulation(&host, &capabilities).unwrap();
        assert_eq!(
            original.simulation_identity_bytes(),
            reloaded.simulation_identity_bytes()
        );
        assert_eq!(
            restored.declarations().len(),
            set.declarations().len(),
            "冻结定义的声明文件应完整往返"
        );
        assert_eq!(restored.rules().len(), set.rules().len());
        assert_eq!(restored.views().len(), set.views().len());

        let mut bad_path = frozen.clone();
        let lab = bad_path
            .packages
            .iter_mut()
            .find(|package| package.trusted.is_none())
            .expect("普通夹具包");
        lab.files[0].path = "../escape.jsonc".to_string();
        assert!(matches!(
            PackageSet::load_frozen(&bad_path, &[embedded_engine()]),
            Err(PackageSourceError::UnsafePath { .. })
        ));

        let mut missing = frozen.clone();
        let lab = missing
            .packages
            .iter_mut()
            .find(|package| package.trusted.is_none())
            .expect("普通夹具包");
        lab.files.pop();
        assert!(matches!(
            PackageSet::load_frozen(&missing, &[embedded_engine()]),
            Err(PackageSourceError::MissingFile { .. })
        ));

        let mut bad_trust = frozen.clone();
        let lab = bad_trust
            .packages
            .iter_mut()
            .find(|package| package.trusted.is_none())
            .expect("普通夹具包");
        lab.trusted = Some(TrustedPackageKind::Core);
        assert!(matches!(
            PackageSet::load_frozen(&bad_trust, &[embedded_engine()]),
            Err(PackageSourceError::TrustedDefinitionMismatch { .. })
        ));
    }

    #[test]
    fn frozen_trusted_packages_must_match_host_builtin_content() {
        let set = PackageSet::load(&[fixture_lab()], &[embedded_engine()]).unwrap();
        let frozen = set.frozen();
        let trusted = [embedded_engine()];
        let engine_index = frozen
            .packages
            .iter()
            .position(|package| package.trusted == Some(TrustedPackageKind::Engine))
            .expect("可信 engine 包");

        let mut tampered_file = frozen.clone();
        let identity = tampered_file.packages[engine_index]
            .files
            .iter_mut()
            .find(|file| file.path == "data/identity.jsonc")
            .expect("engine 声明文件");
        identity.source.push('\n');
        let error = PackageSet::load_frozen(&tampered_file, &trusted).unwrap_err();
        assert!(matches!(
            error,
            PackageSourceError::TrustedDefinitionMismatch { .. }
        ));
        assert!(error.to_string().contains("可信内置包定义不匹配"));

        let mut tampered_manifest = frozen.clone();
        let manifest = &mut tampered_manifest.packages[engine_index].manifest;
        let updated = manifest.replace("\"version\": 1", "\"version\": 2");
        assert_ne!(updated.as_str(), manifest.as_str(), "测试必须实际修改清单");
        *manifest = updated;
        assert!(matches!(
            PackageSet::load_frozen(&tampered_manifest, &trusted),
            Err(PackageSourceError::TrustedDefinitionMismatch { .. })
        ));

        let mut tampered_kind = frozen.clone();
        let identity = tampered_kind.packages[engine_index]
            .files
            .iter_mut()
            .find(|file| file.path == "data/identity.jsonc")
            .expect("engine 声明文件");
        identity.kind = FrozenSourceKind::Rule;
        assert!(matches!(
            PackageSet::load_frozen(&tampered_kind, &trusted),
            Err(PackageSourceError::TrustedDefinitionMismatch { .. })
        ));

        let altered_host = TrustedPackage::engine("embedded/engine/mod.json", ENGINE_MANIFEST)
            .with_file("data/identity.jsonc", "{}");
        assert!(matches!(
            PackageSet::load_frozen(&frozen, &[altered_host]),
            Err(PackageSourceError::TrustedDefinitionMismatch { .. })
        ));
        assert!(matches!(
            PackageSet::load_frozen(&frozen, &[]),
            Err(PackageSourceError::TrustedDefinitionMismatch { .. })
        ));

        let mut changed_external = frozen.clone();
        let lab = changed_external
            .packages
            .iter_mut()
            .find(|package| package.trusted.is_none())
            .expect("普通夹具包");
        lab.files[0].source.push('\n');
        let restored = PackageSet::load_frozen(&changed_external, &trusted).unwrap();
        assert_eq!(restored.declarations().len(), set.declarations().len());
    }

    #[test]
    fn loads_real_fixture_directory_and_trusted_embedded_engine() {
        let set = PackageSet::load(&[fixture_lab()], &[embedded_engine()]).unwrap();
        assert_eq!(set.preflight().order(), ["engine", "lab"]);
        assert!(set.preflight().trusted_engine_present());
        assert_eq!(set.source_of("engine"), Some("embedded/engine/mod.json"));
        assert_eq!(set.declarations().len(), 3);
        assert_eq!(set.rules().len(), 1);
        assert_eq!(set.views().len(), 1);

        let compiled = set
            .compile_simulation(
                &HostAuthorization::with_stable_entity_id(),
                &RuleCapabilities::with_core_ops(),
            )
            .unwrap();
        assert_eq!(compiled.definition().components().count(), 3);
        let thermal = compiled.definition().component("lab:thermal").unwrap();
        assert_eq!(thermal.field("current_mc").unwrap().id.get(), 1);
        assert_eq!(
            compiled.rules().rule("lab:heat").unwrap().phase,
            RulePhase::EngineSimulate
        );
        assert!(compiled.views().view("lab:thermal").is_some());
    }

    #[test]
    fn ordinary_directory_cannot_forge_engine_or_core() {
        let engine = TempPackage::new("forged-engine");
        engine.write("mod.json", ENGINE_MANIFEST);
        engine.write("data/identity.jsonc", ENGINE_IDENTITY);
        let error = PackageSet::load(&[engine.path()], &[]).unwrap_err();
        assert!(matches!(error, PackageSourceError::Preflight(_)));
        assert!(error.to_string().contains("宿主"));

        let core_manifest =
            r#"{"id":"core","version":1,"engine_api":4,"declarations":["data/survival.jsonc"]}"#;
        let core = TempPackage::new("forged-core");
        core.write("mod.json", core_manifest);
        core.write("data/survival.jsonc", r#"{"components":[]}"#);
        let error = PackageSet::load(&[core.path()], &[]).unwrap_err();
        assert!(matches!(error, PackageSourceError::Preflight(_)));
        assert!(error.to_string().contains("宿主"));
    }

    #[test]
    fn trusted_namespace_requires_matching_host_kind_and_files() {
        let wrong_kind = TrustedPackage::engine("embedded/lab/mod.json", LAB_MANIFEST);
        let error = PackageSet::load(&[], &[wrong_kind]).unwrap_err();
        assert!(matches!(error, PackageSourceError::Preflight(_)));
        assert!(error.to_string().contains("宿主可信"));

        let missing = TrustedPackage::engine("embedded/engine/mod.json", ENGINE_MANIFEST);
        let error = PackageSet::load(&[], &[missing]).unwrap_err();
        assert!(matches!(error, PackageSourceError::MissingFile { .. }));

        let extra = embedded_engine().with_file("data/extra.jsonc", "{}");
        let error = PackageSet::load(&[], &[extra]).unwrap_err();
        assert!(matches!(error, PackageSourceError::UndeclaredFile { .. }));

        let duplicate = embedded_engine().with_file("data/identity.jsonc", ENGINE_IDENTITY);
        let error = PackageSet::load(&[], &[duplicate]).unwrap_err();
        assert!(matches!(error, PackageSourceError::DuplicateFile { .. }));

        let core_manifest =
            r#"{"id":"core","version":1,"engine_api":4,"declarations":["data/survival.jsonc"]}"#;
        let core = TrustedPackage::core("embedded/core/mod.json", core_manifest)
            .with_file("data/survival.jsonc", r#"{"components":[]}"#);
        let set = PackageSet::load(&[], &[core]).unwrap();
        assert!(set.preflight().trusted_core_present());
        assert_eq!(set.preflight().order(), ["core"]);
    }

    #[test]
    fn duplicate_packages_and_sources_are_rejected() {
        let lab = fixture_lab();
        let error = PackageSet::load(&[lab.clone(), lab], &[embedded_engine()]).unwrap_err();
        assert!(matches!(error, PackageSourceError::DuplicatePackage { .. }));

        let first = TempPackage::new("dup-a");
        first.write("mod.json", &simple_manifest("lab", ""));
        let second = TempPackage::new("dup-b");
        second.write("mod.json", &simple_manifest("lab", ""));
        let error = PackageSet::load(&[first.path(), second.path()], &[]).unwrap_err();
        assert!(matches!(error, PackageSourceError::Preflight(_)));
        assert!(error.to_string().contains("重复"));

        let same_source = TempPackage::new("dup-source");
        same_source.write("mod.json", &simple_manifest("lab", ""));
        let source_label = format!("{}/mod.json", same_source.path().display());
        let trusted = TrustedPackage::engine(source_label, ENGINE_MANIFEST);
        let error = PackageSet::load(&[same_source.path()], &[trusted]).unwrap_err();
        assert!(matches!(error, PackageSourceError::DuplicatePackage { .. }));
    }

    #[test]
    fn traversal_and_unsafe_paths_are_rejected_before_io() {
        let dir = TempPackage::new("traversal");
        dir.write(
            "mod.json",
            r#"{"id":"lab","version":1,"engine_api":4,"declarations":["../escape.jsonc"]}"#,
        );
        let error = PackageSet::load(&[dir.path()], &[]).unwrap_err();
        assert!(matches!(error, PackageSourceError::Preflight(_)));
        assert!(error.to_string().contains("路径"));

        let trusted = embedded_engine().with_file("../escape.jsonc", "{}");
        let error = PackageSet::load(&[], &[trusted]).unwrap_err();
        assert!(matches!(error, PackageSourceError::UnsafePath { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_rejected_everywhere() {
        use std::os::unix::fs::symlink;

        let manifest_link = TempPackage::new("symlink-manifest");
        manifest_link.write("real.json", LAB_MANIFEST);
        symlink(
            manifest_link.path().join("real.json"),
            manifest_link.path().join("mod.json"),
        )
        .unwrap();
        let error = PackageSet::load(&[manifest_link.path()], &[]).unwrap_err();
        assert!(matches!(error, PackageSourceError::Symlink { .. }));

        let file_link = TempPackage::new("symlink-file");
        file_link.write(
            "mod.json",
            &simple_manifest("lab", r#","declarations":["data/x.jsonc"]"#),
        );
        file_link.write("real.jsonc", r#"{"components":[]}"#);
        fs::create_dir_all(file_link.path().join("data")).unwrap();
        symlink(
            file_link.path().join("real.jsonc"),
            file_link.path().join("data/x.jsonc"),
        )
        .unwrap();
        let error = PackageSet::load(&[file_link.path()], &[]).unwrap_err();
        assert!(matches!(error, PackageSourceError::Symlink { .. }));

        let dir_link = TempPackage::new("symlink-dir");
        dir_link.write(
            "mod.json",
            &simple_manifest("lab", r#","declarations":["data/x.jsonc"]"#),
        );
        let outside = TempPackage::new("symlink-outside");
        outside.write("x.jsonc", r#"{"components":[]}"#);
        symlink(outside.path(), dir_link.path().join("data")).unwrap();
        let error = PackageSet::load(&[dir_link.path()], &[]).unwrap_err();
        assert!(matches!(error, PackageSourceError::Symlink { .. }));

        let root_link_parent = TempPackage::new("symlink-root");
        let target = TempPackage::new("symlink-root-target");
        target.write("mod.json", &simple_manifest("lab", ""));
        let link = root_link_parent.path().join("linked");
        symlink(target.path(), &link).unwrap();
        let error = PackageSet::load(&[link], &[]).unwrap_err();
        assert!(matches!(error, PackageSourceError::Symlink { .. }));
    }

    #[test]
    fn non_regular_files_are_rejected() {
        let dir = TempPackage::new("non-regular");
        dir.write(
            "mod.json",
            &simple_manifest("lab", r#","declarations":["data/x.jsonc"]"#),
        );
        fs::create_dir_all(dir.path().join("data/x.jsonc")).unwrap();
        let error = PackageSet::load(&[dir.path()], &[]).unwrap_err();
        assert!(matches!(error, PackageSourceError::NotRegularFile { .. }));
    }

    #[test]
    fn per_file_and_cumulative_budgets_are_enforced() {
        let oversized = TempPackage::new("oversized");
        oversized.write(
            "mod.json",
            &simple_manifest("lab", r#","declarations":["data/big.jsonc"]"#),
        );
        oversized.write_bytes("data/big.jsonc", &vec![b' '; MAX_SOURCE_FILE_BYTES + 1]);
        let error = PackageSet::load(&[oversized.path()], &[]).unwrap_err();
        assert!(matches!(error, PackageSourceError::FileTooLarge { .. }));

        let oversized_trusted = TrustedPackage::engine("embedded/engine/mod.json", ENGINE_MANIFEST)
            .with_file("data/identity.jsonc", "x".repeat(MAX_SOURCE_FILE_BYTES + 1));
        let error = PackageSet::load(&[], &[oversized_trusted]).unwrap_err();
        assert!(matches!(error, PackageSourceError::FileTooLarge { .. }));

        let cumulative = TempPackage::new("cumulative");
        let files: Vec<String> = (0..9).map(|index| format!("data/f{index}.jsonc")).collect();
        let quoted = files
            .iter()
            .map(|path| format!("\"{path}\""))
            .collect::<Vec<_>>()
            .join(",");
        cumulative.write(
            "mod.json",
            &simple_manifest("lab", &format!(r#","declarations":[{quoted}]"#)),
        );
        let big = vec![b' '; MAX_SOURCE_FILE_BYTES];
        for path in &files {
            cumulative.write_bytes(path, &big);
        }
        let error = PackageSet::load(&[cumulative.path()], &[]).unwrap_err();
        assert!(matches!(
            error,
            PackageSourceError::PackageBudgetExceeded { .. }
                | PackageSourceError::LoadBudgetExceeded { .. }
        ));

        let first = TempPackage::new("global-a");
        let second = TempPackage::new("global-b");
        let five = (0..5)
            .map(|index| format!("\"data/f{index}.jsonc\""))
            .collect::<Vec<_>>()
            .join(",");
        for package in [&first, &second] {
            package.write("mod.json", &simple_manifest("lab", ""));
        }
        first.write(
            "mod.json",
            &simple_manifest("lab", &format!(r#","declarations":[{five}]"#)),
        );
        second.write(
            "mod.json",
            &simple_manifest("other", &format!(r#","declarations":[{five}]"#)),
        );
        for package in [&first, &second] {
            for index in 0..5 {
                package.write_bytes(&format!("data/f{index}.jsonc"), &big);
            }
        }
        let error = PackageSet::load(&[first.path(), second.path()], &[]).unwrap_err();
        assert!(matches!(
            error,
            PackageSourceError::LoadBudgetExceeded { .. }
        ));
    }
}
