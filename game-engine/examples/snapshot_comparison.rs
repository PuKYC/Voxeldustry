//! §13.3 / §14.3 只读快照比较与兼容性诊断 CLI。
//!
//! 只通过 `inspect_slot_read_only` 打开两个已有专用槽位的当前代，不创建目录、
//! 标记、锁或临时文件；随后按规范次序报告首处分歧，并基于当前数据包编译出的
//! 真实模拟身份、规则、wire 协议版本与表现目录分别给出续跑、只读、迁移延期、
//! 网络和表现兼容性结论。输出只包含稳定 ID、版本、长度与指纹，不打印字段值、
//! 模块负载或定义字节；未提供的对端 wire/表现信息对应结论为“未知”。本示例
//! 不构造对端 `CompiledSimulation` 或固定步长证据，因此仅填写 wire 版本时网络
//! 结论仍为未知；网络比对也不包含运输层其他插件。

use std::path::{Path, PathBuf};

use game_engine::definition::{CompiledSimulation, HostAuthorization, RuleCapabilities};
use game_engine::modding::{load_packages, PackageSourceError, TrustedPackage};
use game_engine::snapshot::{
    assess_compatibility, compare_snapshots, inspect_slot_read_only, CompatibilityContext,
    InspectedSlot, InspectionExpectations, ModuleExpectation,
};

const EMBEDDED_ENGINE_MANIFEST: &str = include_str!("../tests/fixtures/incubator/engine/mod.json");
const EMBEDDED_ENGINE_IDENTITY: &str =
    include_str!("../tests/fixtures/incubator/engine/data/identity.jsonc");

#[derive(Default)]
struct Options {
    require_modules: Vec<ModuleExpectation>,
    peer_wire_protocol: Option<u16>,
    baseline: Option<PathBuf>,
    candidate: Option<PathBuf>,
    packages: Vec<PathBuf>,
}

fn main() {
    if let Err(error) = run() {
        eprintln!("诊断: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let options = parse_args(std::env::args().skip(1))?;
    let Some(baseline_root) = options.baseline else {
        return Err("缺少基线槽位路径；使用 --help 查看用法".to_string());
    };
    let Some(candidate_root) = options.candidate else {
        return Err("缺少候选槽位路径；使用 --help 查看用法".to_string());
    };
    let mut package_dirs = options.packages;
    if package_dirs.is_empty() {
        package_dirs
            .push(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/incubator/lab"));
    }
    let compiled = compile_packages(package_dirs)?;

    let baseline = load_slot_read_only(&baseline_root, &compiled)?;
    let candidate = load_slot_read_only(&candidate_root, &compiled)?;
    let comparison = compare_snapshots(&baseline.report.snapshot, &candidate.report.snapshot)
        .map_err(|error| format!("比较快照失败: {error}"))?;

    let mut expectations = InspectionExpectations::new();
    for module in options.require_modules {
        expectations.modules.push(module);
    }
    let mut context = CompatibilityContext::new(&compiled, &expectations);
    if let Some(version) = options.peer_wire_protocol {
        context = context.with_peer_wire_protocol(version);
    }
    let compatibility = assess_compatibility(&candidate.report.snapshot, &context)
        .map_err(|error| format!("评估兼容性失败: {error}"))?;

    println!("只读快照比较（不写入任一槽位）");
    println!(
        "基线槽位: {} 当前代={} 上代={:?}",
        baseline_root.display(),
        baseline.info.generation,
        baseline.info.previous_generation
    );
    println!(
        "候选槽位: {} 当前代={} 上代={:?}",
        candidate_root.display(),
        candidate.info.generation,
        candidate.info.previous_generation
    );
    println!("{comparison}");
    print!("{compatibility}");
    println!(
        "网络说明: 仅覆盖 wire 版本、对端编译模拟定义+规则身份、冻结视图与固定步长；\
         本示例未提供对端 CompiledSimulation/固定步长，缺失时网络结论为未知；\
         不包含授权/AOI、Replicon 认证与插件顺序、旧插件混用或运输层其他插件。"
    );
    Ok(())
}

fn parse_args(arguments: impl Iterator<Item = String>) -> Result<Options, String> {
    let mut options = Options::default();
    let mut positional = Vec::new();
    let mut arguments = arguments.peekable();
    while let Some(argument) = arguments.next() {
        if matches!(argument.as_str(), "-h" | "--help") {
            print_usage();
            std::process::exit(0);
        }
        if argument == "--require-module" {
            let value = arguments
                .next()
                .ok_or_else(|| "--require-module 缺少 <模块ID@版本>".to_string())?;
            options
                .require_modules
                .push(parse_module_requirement(&value)?);
            continue;
        }
        if let Some(value) = argument.strip_prefix("--require-module=") {
            options
                .require_modules
                .push(parse_module_requirement(value)?);
            continue;
        }
        if argument == "--peer-wire-protocol" {
            let value = arguments
                .next()
                .ok_or_else(|| "--peer-wire-protocol 缺少协议版本号".to_string())?;
            options.peer_wire_protocol = Some(parse_wire_protocol(&value)?);
            continue;
        }
        if let Some(value) = argument.strip_prefix("--peer-wire-protocol=") {
            options.peer_wire_protocol = Some(parse_wire_protocol(value)?);
            continue;
        }
        if argument.starts_with('-') {
            return Err(format!("未知选项 {argument}；使用 --help 查看用法"));
        }
        positional.push(PathBuf::from(argument));
    }
    let mut positional = positional.into_iter();
    options.baseline = positional.next();
    options.candidate = positional.next();
    options.packages.extend(positional);
    Ok(options)
}

fn parse_module_requirement(value: &str) -> Result<ModuleExpectation, String> {
    let (id, version) = value
        .rsplit_once('@')
        .ok_or_else(|| format!("无效模块预期 {value}，格式应为 <模块ID@版本>"))?;
    if id.is_empty() || id.chars().any(char::is_control) {
        return Err(format!("无效模块 ID {id}"));
    }
    let version: u32 = version
        .parse()
        .map_err(|_| format!("无效模块版本 {version}，必须为正整数"))?;
    if version == 0 {
        return Err("模块版本必须大于 0".to_string());
    }
    Ok(ModuleExpectation::required(id, version))
}

fn parse_wire_protocol(value: &str) -> Result<u16, String> {
    let version: u16 = value
        .parse()
        .map_err(|_| format!("无效 wire 协议版本 {value}，必须为正整数"))?;
    if version == 0 {
        return Err("wire 协议版本必须大于 0".to_string());
    }
    Ok(version)
}

fn compile_packages(directories: Vec<PathBuf>) -> Result<CompiledSimulation, String> {
    let trusted_engine = TrustedPackage::engine(
        "embedded/tests/fixtures/incubator/engine/mod.json",
        EMBEDDED_ENGINE_MANIFEST,
    )
    .with_file("data/identity.jsonc", EMBEDDED_ENGINE_IDENTITY);
    let set = load_packages(directories, std::slice::from_ref(&trusted_engine))
        .map_err(display_source_error)?;
    set.compile_simulation(
        &HostAuthorization::with_stable_entity_id(),
        &RuleCapabilities::with_core_ops(),
    )
    .map_err(display_source_error)
}

fn display_source_error(error: PackageSourceError) -> String {
    error.to_string()
}

fn load_slot_read_only(
    root: &Path,
    compiled: &CompiledSimulation,
) -> Result<InspectedSlot, String> {
    let expectations = InspectionExpectations::new();
    inspect_slot_read_only(root, compiled.definition(), &expectations)
        .map_err(|error| format!("只读打开槽位 {} 失败: {error}", root.display()))?
        .ok_or_else(|| format!("槽位 {} 没有当前快照", root.display()))
}

fn print_usage() {
    println!(
        "用法: snapshot_comparison [选项] <基线槽位> <候选槽位> [普通数据包目录 ...]\n\
         选项:\n\
           -h, --help                       显示本帮助\n\
           --require-module <模块@版本>     声明候选快照的已知必需模块（可重复）\n\
           --peer-wire-protocol <版本>      仅提供 wire 协议版本；缺少对端 CompiledSimulation/固定步长时网络结论仍为未知\n\
         默认编译 tests/fixtures/incubator/lab 提供当前模拟身份与表现目录；\
         可信 engine 身份包来自示例内嵌文件。两个槽位只读打开，不写入、不迁移、\
         不执行规则；未提供对端表现目录时表现结论为“未知（信息不足）”。\
         示例不伪造对端 CompiledSimulation/固定步长或运输层其他插件证据。"
    );
}
