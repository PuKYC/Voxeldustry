//! 轻量检查现有 `tests/fixtures/incubator` 数据包的 CLI 示例。
//!
//! 默认从真实目录 `tests/fixtures/incubator/lab` 读取普通包，并从内嵌宿主清单/文件
//! 提供可信 `engine` 身份包。普通包只接受目录路径参数；不存在把路径标记为可信
//! `engine` / `core` 的选项，传入 `engine` 夹具目录会被普通来源预检拒绝。
//!
//! 可选参数 `--layout-report` 输出 M8 动态布局分析报告（固定 `reference` 模式，
//! 不更改运行布局或权威身份）；`--layout-input <文件>` 读取显式运行观测 JSON 并
//! 同时输出布局报告，未提供的运行数据在报告中明确标为未知。
//! `--execution-plan` 输出 RFC §14.3 执行计划报告，分别标注安装默认策略与候选策略
//! （候选仅报告，不切换默认）。

use std::fs;
use std::path::{Path, PathBuf};

use game_engine::definition::{CompiledSimulation, HostAuthorization, RuleCapabilities};
use game_engine::layout_report::{
    build_layout_report, read_layout_input_bounded, render_layout_report, LayoutRuntimeInput,
    MAX_LAYOUT_INPUT_BYTES,
};
use game_engine::modding::{load_packages, PackageSet, PackageSourceError, TrustedPackage};
use game_engine::simulation::runtime::{
    build_execution_plan_report, collect_rule_access_set, render_execution_plan_report,
    ExecutionPlanPolicy,
};

const EMBEDDED_ENGINE_MANIFEST: &str = include_str!("../tests/fixtures/incubator/engine/mod.json");
const EMBEDDED_ENGINE_IDENTITY: &str =
    include_str!("../tests/fixtures/incubator/engine/data/identity.jsonc");

fn main() {
    if let Err(error) = run() {
        eprintln!("诊断: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let mut directories = Vec::new();
    let mut layout_report = false;
    let mut layout_input_path: Option<PathBuf> = None;
    let mut execution_plan = false;
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        if matches!(argument.as_str(), "-h" | "--help") {
            print_usage();
            return Ok(());
        }
        if argument == "--layout-report" {
            layout_report = true;
            continue;
        }
        if argument == "--execution-plan" {
            execution_plan = true;
            continue;
        }
        if argument == "--layout-input" {
            let Some(path) = arguments.next() else {
                return Err("--layout-input 缺少 JSON 文件路径".to_string());
            };
            if layout_input_path.replace(PathBuf::from(path)).is_some() {
                return Err("--layout-input 只能指定一次".to_string());
            }
            layout_report = true;
            continue;
        }
        if let Some(path) = argument.strip_prefix("--layout-input=") {
            if path.is_empty() {
                return Err("--layout-input 缺少 JSON 文件路径".to_string());
            }
            if layout_input_path.replace(PathBuf::from(path)).is_some() {
                return Err("--layout-input 只能指定一次".to_string());
            }
            layout_report = true;
            continue;
        }
        if argument.starts_with('-') {
            return Err(format!(
                "未知选项 {argument}；普通数据包只接受目录路径参数，可信 engine/core 只能由宿主内嵌提供，不能用路径冒充"
            ));
        }
        directories.push(PathBuf::from(argument));
    }
    if directories.is_empty() {
        directories
            .push(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/incubator/lab"));
    }

    let trusted_engine = TrustedPackage::engine(
        "embedded/tests/fixtures/incubator/engine/mod.json",
        EMBEDDED_ENGINE_MANIFEST,
    )
    .with_file("data/identity.jsonc", EMBEDDED_ENGINE_IDENTITY);

    let set = load_packages(directories, std::slice::from_ref(&trusted_engine))
        .map_err(display_source_error)?;
    let compiled = set
        .compile_simulation(
            &HostAuthorization::with_stable_entity_id(),
            &RuleCapabilities::with_core_ops(),
        )
        .map_err(display_source_error)?;
    print_report(&set, &compiled);
    if execution_plan {
        for (title, policy) in [
            ("默认执行计划（安装默认策略）", ExecutionPlanPolicy::DEFAULT),
            (
                "候选执行计划（融合+预编译候选，仅报告未切换默认）",
                ExecutionPlanPolicy::CANDIDATE,
            ),
        ] {
            println!("\n===== {title} =====");
            let report = build_execution_plan_report(&compiled, policy);
            print!("{}", render_execution_plan_report(&report));
        }
    }
    if layout_report {
        let input = match layout_input_path {
            Some(path) => {
                let file = fs::File::open(&path).map_err(|error| {
                    format!("读取布局运行输入 {} 失败: {error}", path.display())
                })?;
                read_layout_input_bounded(file)
                    .map_err(|error| format!("处理布局运行输入 {} 失败: {error}", path.display()))?
            }
            None => LayoutRuntimeInput::default(),
        };
        let report = build_layout_report(&compiled, &input)
            .map_err(|error| format!("布局报告显式输入无效: {error}"))?;
        print!("{}", render_layout_report(&report));
    }
    Ok(())
}

fn display_source_error(error: PackageSourceError) -> String {
    error.to_string()
}

fn print_usage() {
    println!(
        "用法: check_simulation [选项] [普通数据包目录 ...]\n\
         选项:\n\
            -h, --help               显示本帮助\n\
            --layout-report          输出 M8 动态布局分析报告（固定 reference 模式，不应用布局）\n\
            --layout-input <文件>    有界读取显式运行观测 JSON（最多 {MAX_LAYOUT_INPUT_BYTES} 字节）并输出布局分析报告\n\
            --execution-plan         输出执行计划报告（分别标注默认与候选策略，候选仅报告）\n\
         默认检查 tests/fixtures/incubator/lab；可信 engine 身份包来自示例内嵌文件，\
         不接受任何 trusted/core 路径参数。未提供的运行数据在布局报告中标记为未知。"
    );
}

fn print_report(set: &PackageSet, compiled: &CompiledSimulation) {
    println!("trusted engine: 内嵌 fixture 身份包");
    println!("加载顺序:");
    for (index, id) in set.preflight().order().iter().enumerate() {
        let manifest = set
            .preflight()
            .manifest(id)
            .expect("预检顺序里的清单必须存在");
        let trust = if manifest.trusted_engine {
            "trusted_engine"
        } else if manifest.trusted_core {
            "trusted_core"
        } else {
            "untrusted_directory"
        };
        println!(
            "  {}. {} v{} [{}] source={}",
            index + 1,
            manifest.id,
            manifest.version,
            trust,
            set.source_of(id).unwrap_or("")
        );
    }

    println!("逻辑组件 / 字段:");
    for component in compiled.definition().components() {
        println!(
            "  {} type_id={} version={} persist={} access={:?}",
            component.id,
            component.type_id.get(),
            component.version,
            component.persist,
            component.access
        );
        for field in component.fields.values() {
            println!(
                "    #{} {} type={:?} default={:?} min={:?} max={:?} unit={:?} audience={:?}",
                field.id.get(),
                field.name,
                field.value_type,
                field.default,
                field.min,
                field.max,
                field.unit,
                field.audience
            );
        }
    }

    println!("原型:");
    for prototype in compiled.definition().prototypes() {
        let components = prototype
            .components
            .keys()
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        println!(
            "  {} residence={:?} components=[{}]",
            prototype.id, prototype.residence, components
        );
    }

    println!("规则计划阶段与读写:");
    for rule in compiled.rules().rules() {
        let query = rule
            .query
            .all
            .iter()
            .map(|component| component.id.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        println!(
            "  {} phase={} priority={} trigger={:?} query=[{}]",
            rule.id,
            rule.phase.name(),
            rule.priority,
            rule.trigger,
            query
        );
        let access = collect_rule_access_set(rule);
        for request in &access.host_requests {
            println!(
                "    host_request op={} version={} rule_id={} phase={} argument={:?}",
                request.op,
                request.version,
                request.rule_id,
                request.phase.name(),
                request.argument
            );
        }
        println!("    reads: {}", join_fields(&access.reads));
        println!("    writes: {}", join_fields(&access.writes));
    }

    println!("视图:");
    for view in compiled.views().views() {
        let replication = view
            .replication
            .as_ref()
            .map(|replication| {
                replication
                    .fields
                    .iter()
                    .map(|field| format!("{}:{:?}", field.name, field.audience))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_else(|| "无".to_string());
        let presentation = view
            .presentation
            .as_ref()
            .map(|presentation| {
                presentation
                    .fields
                    .iter()
                    .map(|field| format!("{}->{}:{:?}", field.source, field.alias, field.audience))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_else(|| "无".to_string());
        println!(
            "  {} replication=[{}] presentation=[{}]",
            view.component, replication, presentation
        );
    }

    println!("诊断: 无");
    println!(
        "冻结模拟身份字节数: {}",
        compiled.simulation_identity_bytes().len()
    );
}

fn join_fields(fields: &[String]) -> String {
    if fields.is_empty() {
        "无".to_string()
    } else {
        fields.join(", ")
    }
}
