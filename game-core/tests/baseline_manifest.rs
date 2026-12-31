//! 实施计划 1.2 基线清单完整性：引用文件存在、字节数与 SHA256SUMS 记录一致、场景覆盖完整。
//!
//! 本 Rust 测试仅比对清单与 `SHA256SUMS` 的记录，不计算文件内容哈希；实际 hash
//! 由 `sha256sum -c game-core/tests/fixtures/baseline/SHA256SUMS` 验证。

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path};

#[test]
fn regression_scenarios_manifest_stays_repo_local_and_complete() {
    let manifest: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/baseline/regression_scenarios.json"))
            .expect("基线清单必须是合法 JSON");
    assert_eq!(manifest["schema"], 1);
    assert_eq!(manifest["task"], "1.2");

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let checksums: BTreeSet<&str> = include_str!("fixtures/baseline/SHA256SUMS")
        .lines()
        .collect();
    let references = manifest["content_references"]
        .as_array()
        .expect("content_references 必须是数组");
    let mut known = BTreeSet::new();
    for entry in references {
        let path = entry["path"].as_str().expect("引用 path");
        let relative = Path::new(path);
        assert!(!relative.is_absolute(), "引用必须使用仓库相对路径: {path}");
        assert!(
            !relative
                .components()
                .any(|component| matches!(component, Component::ParentDir)),
            "引用路径不得包含 ..: {path}"
        );
        let expected_bytes = usize::try_from(entry["bytes"].as_u64().expect("引用 bytes"))
            .expect("引用 bytes 超出 usize");
        let sha = entry["sha256"].as_str().expect("引用 sha256");
        assert_eq!(sha.len(), 64, "sha256 长度: {path}");
        assert!(
            sha.bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            "sha256 必须是小写十六进制: {path}"
        );
        let file = root.join(path);
        let metadata =
            fs::metadata(&file).unwrap_or_else(|error| panic!("缺少基线内容引用 {path}: {error}"));
        assert!(metadata.is_file(), "基线内容引用不是文件: {path}");
        let bytes =
            fs::read(&file).unwrap_or_else(|error| panic!("无法读取基线内容 {path}: {error}"));
        // 允许 Windows 检出把 LF 转为 CRLF；按 LF 口径核对清单记录字节数。
        let normalized_bytes = bytes.len()
            - bytes
                .windows(2)
                .filter(|pair| pair[0] == b'\r' && pair[1] == b'\n')
                .count();
        assert_eq!(
            normalized_bytes, expected_bytes,
            "基线字节数漂移（如属有意更新请同步清单与 SHA256SUMS）: {path}"
        );
        // 这里仅核对 SHA256SUMS 与清单中的记录一致，不重复计算 SHA-256；
        // 实际 hash 由 `sha256sum -c game-core/tests/fixtures/baseline/SHA256SUMS` 验证。
        let checksum_line = format!("{sha}  {path}");
        assert!(
            checksums.contains(checksum_line.as_str()),
            "SHA256SUMS 缺少与清单一致的记录: {path}"
        );
        assert!(
            known.insert(path.to_owned()),
            "重复 content_reference: {path}"
        );
    }

    let required: BTreeSet<&str> = [
        "new_world",
        "movement_collision",
        "chunk_unload_reload",
        "save_restore",
        "world_switch",
        "shutdown",
    ]
    .into_iter()
    .collect();
    let scenarios = manifest["scenarios"].as_array().expect("scenarios 数组");
    let actual: BTreeSet<&str> = scenarios
        .iter()
        .map(|scenario| scenario["id"].as_str().expect("scenario id"))
        .collect();
    assert_eq!(actual, required, "必须覆盖计划场景");

    for scenario in scenarios {
        let cases = scenario["cases"].as_array().expect("cases 数组");
        assert!(
            !cases.is_empty(),
            "场景至少需要一个用例: {}",
            scenario["id"]
        );
        for case in cases {
            let name = case["name"].as_str().expect("case name");
            assert!(
                case["test"].as_str().is_some_and(|test| !test.is_empty()),
                "{name} 缺少 test"
            );
            assert!(
                case["command"]
                    .as_str()
                    .is_some_and(|command| !command.is_empty()),
                "{name} 缺少 command"
            );
            assert!(
                case["inputs"]
                    .as_array()
                    .is_some_and(|inputs| !inputs.is_empty()),
                "{name} 缺少逐步输入"
            );
            assert!(
                case["expected"]
                    .as_array()
                    .is_some_and(|expected| !expected.is_empty()),
                "{name} 缺少预期状态摘要"
            );
            for key in ["jsonc_refs", "fixture_refs"] {
                if let Some(values) = case.get(key).and_then(|value| value.as_array()) {
                    for value in values {
                        let path = value.as_str().expect("引用路径");
                        assert!(known.contains(path), "{name} 引用了未登记内容: {path}");
                    }
                }
            }
        }
    }
}
