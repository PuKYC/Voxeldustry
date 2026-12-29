//! 输出普通数据包 schema 2 规则 JSON Schema、算子签名与字段补全的 CLI 示例。
//!
//! 默认读取真实普通包 `tests/fixtures/incubator/lab`，并从内嵌宿主清单/文件提供
//! 可信 `engine` 身份包。普通包只接受目录路径参数；没有把路径标记为可信
//! `engine` / `core` 的选项，传入 `engine` 夹具目录会被普通来源预检拒绝。
//!
//! 输出只是内容工具的第一轮提示；字段引用是否位于 query.all、类型/单位/步长
//! 约束与跨文件授权仍由 `compile_simulation` 的二次语义检查决定。

use std::path::{Path, PathBuf};

use game_engine::definition::{
    authoring_document, HostAuthorization, RuleCapabilities, RULE_SCHEMA_VERSION,
    SECOND_PASS_LIMITATION,
};
use game_engine::modding::{load_packages, PackageSourceError, TrustedPackage};
use serde_json::json;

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
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        if matches!(argument.as_str(), "-h" | "--help") {
            print_usage();
            return Ok(());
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
    let host = HostAuthorization::with_stable_entity_id();
    let capabilities = RuleCapabilities::with_core_ops();
    let catalog = set
        .preflight()
        .compile_declarations(set.declarations(), &host)
        .map_err(|error| error.to_string())?;

    let packages: Vec<_> = set
        .preflight()
        .ordered()
        .filter(|manifest| !manifest.trusted_engine && !manifest.trusted_core)
        .map(|manifest| authoring_document(set.preflight(), &catalog, &manifest.id, &capabilities))
        .collect();
    let output = json!({
        "schema_version": RULE_SCHEMA_VERSION,
        "limitations": [SECOND_PASS_LIMITATION],
        "packages": packages,
    });
    let text = serde_json::to_string_pretty(&output)
        .map_err(|error| format!("序列化规则编写辅助文档失败: {error}"))?;
    println!("{text}");
    Ok(())
}

fn display_source_error(error: PackageSourceError) -> String {
    error.to_string()
}

fn print_usage() {
    println!(
        "用法: simulation_schema [普通数据包目录 ...]\n\
         \n\
         输出每个普通包的 schema {RULE_SCHEMA_VERSION} 规则 JSON Schema、\
         当前 RuleCapabilities 允许的算子参数类型与字段补全。\n\
         默认读取 tests/fixtures/incubator/lab；可信 engine 身份包来自示例内嵌文件，\
         不接受任何 trusted/core 路径参数。\n\
         注意: 输出只反映结构与 API4 可见范围，动态字段引用、类型/单位/步长约束与\
         跨文件授权仍由 compile_simulation 的二次语义检查验证。"
    );
}
