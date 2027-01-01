#!/usr/bin/env python3
"""Lightweight static checks for task 1.4 / E11, E14, E17.

Only reads repository files with Python stdlib. It does not invoke Cargo,
Rust tooling, Godot, or any build script, so it is safe for docs-only CI runs
and local static verification.
"""

from __future__ import annotations

import re
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


class CheckFailure(Exception):
    pass


def require(condition: bool, message: str) -> None:
    if not condition:
        raise CheckFailure(message)


def load_toml(relative: str) -> dict:
    path = ROOT / relative
    with path.open("rb") as handle:
        return tomllib.load(handle)


def check_manifests() -> list[str]:
    messages: list[str] = []
    workspace = load_toml("Cargo.toml")
    members = set(workspace["workspace"]["members"])
    require(
        members
        == {"crates/voxel", "game-engine", "game-core", "godot-client-ext"},
        f"unexpected workspace members: {sorted(members)}",
    )
    messages.append("workspace members match support matrix")

    engine = load_toml("game-engine/Cargo.toml")
    features = engine.get("features", {})
    require(features.get("default") == ["jit"], "game-engine default must be jit")
    require(
        {"jit", "actor", "net", "voxel", "physics"} <= set(features),
        "game-engine feature set changed",
    )
    deps = engine.get("dependencies", {})
    for name in ("actor_runtime", "bevy_replicon", "voxel", "avian3d"):
        require(
            deps.get(name, {}).get("optional") is True,
            f"game-engine {name} must stay optional",
        )
    require(
        "cranelift-codegen" not in deps,
        "cranelift must remain target/optional gated in game-engine",
    )
    cranelift_gated = any(
        "cranelift-codegen" in target_section.get("dependencies", {})
        and target_section["dependencies"]["cranelift-codegen"].get("optional") is True
        and "linux" in cfg
        and "windows" in cfg
        and "macos" in cfg
        for cfg, target_section in engine.get("target", {}).items()
    )
    require(
        cranelift_gated,
        "cranelift must be limited to 64-bit Linux/Windows/macOS target deps",
    )
    messages.append("game-engine feature/default/target gates match matrix")

    core = load_toml("game-core/Cargo.toml")
    core_features = core.get("features", {})
    require(
        not core_features,
        "game-core must not define its own Cargo features",
    )
    core_deps = core.get("dependencies", {})
    require("godot" not in core_deps, "game-core must not depend on godot")
    engine_dep = core_deps.get("game-engine", {})
    require(
        {"physics", "voxel", "actor", "net"} <= set(engine_dep.get("features", [])),
        "game-core must keep fixed physics/net plus voxel/actor engine features",
    )
    for path in sorted((ROOT / "game-core").rglob("*.rs")):
        text = path.read_text(encoding="utf-8")
        require(
            re.search(r'feature\s*=\s*"physics"', text) is None,
            f"game-core must not branch on a physics feature: {path.relative_to(ROOT)}",
        )
        require(
            re.search(r'feature\s*=\s*"net"', text) is None,
            f"game-core must not branch on a net feature: {path.relative_to(ROOT)}",
        )
    require(
        "bevy_replicon" in core_deps
        and core_deps["bevy_replicon"].get("optional") is not True,
        "game-core net dependency must be fixed on",
    )
    require(
        "bevy_mod_scripting" not in core_deps,
        "game-core must not depend on bevy_mod_scripting",
    )
    messages.append("game-core fixed physics/net match matrix")

    ext = load_toml("godot-client-ext/Cargo.toml")
    ext_deps = ext.get("dependencies", {})
    require("game-core" in ext_deps, "godot-client-ext must depend on game-core")
    require(
        "api-4-2" in ext_deps.get("godot", {}).get("features", []),
        "godot-client-ext must keep api-4-2",
    )
    require(
        ext.get("lib", {}).get("crate-type") == ["cdylib"],
        "godot-client-ext must remain cdylib",
    )
    messages.append("godot-client-ext dependency contract matches matrix")
    return messages


def check_toolchain() -> list[str]:
    root = load_toml("Cargo.toml")
    expected = root["workspace"]["package"]["rust-version"]
    toolchain = load_toml("rust-toolchain.toml")["toolchain"]["channel"]
    require(toolchain == expected, f"toolchain {toolchain} != rust-version {expected}")
    for workflow in sorted((ROOT / ".github/workflows").glob("*.yml")):
        text = workflow.read_text(encoding="utf-8")
        for value in re.findall(r'RUST_TOOLCHAIN:\s*"([^"]+)"', text):
            require(
                value == toolchain,
                f"{workflow.name} RUST_TOOLCHAIN {value} != {toolchain}",
            )
    return [f"Rust toolchain pinned to {toolchain} across manifests/workflows"]


def extract_path_blocks(text: str) -> list[list[str]]:
    blocks: list[list[str]] = []
    lines = text.splitlines()
    index = 0
    while index < len(lines):
        match = re.match(r"^(\s*)paths:\s*$", lines[index])
        if not match:
            index += 1
            continue
        indent = len(match.group(1))
        values: list[str] = []
        index += 1
        while index < len(lines):
            line = lines[index]
            if not line.strip() or line.lstrip().startswith("#"):
                index += 1
                continue
            current_indent = len(line) - len(line.lstrip())
            if current_indent <= indent:
                break
            item = re.match(r"^\s*-\s*(.+?)\s*$", line)
            if item:
                values.append(item.group(1).strip().strip("\"'"))
            index += 1
        blocks.append(values)
    return blocks


def check_workflows() -> list[str]:
    messages: list[str] = []
    workflow_dir = ROOT / ".github/workflows"
    ci_text = (workflow_dir / "ci.yml").read_text(encoding="utf-8")

    require(
        not extract_path_blocks(ci_text),
        "ci.yml must not use workflow-level paths filters (required checks would stay pending)",
    )
    require(
        re.search(r"^\s{2}scope:\s*$", ci_text, re.MULTILINE) is not None,
        "ci.yml is missing the scope job",
    )
    for key in ("docs_only", "code", "simulation", "extension", "streaming"):
        require(
            re.search(rf"^\s+{key}:\s*\$\{{\{{", ci_text, re.MULTILINE) is not None,
            f"ci.yml scope output {key} is missing",
        )
    for key in ("code", "simulation", "extension", "streaming"):
        require(
            f"needs.scope.outputs.{key}" in ci_text,
            f"ci.yml does not consume scope output {key}",
        )
    require(
        ".github/scripts/ci_scope.py" in ci_text
        and "tools/support_matrix_check.py" in ci_text,
        "ci.yml scope job must run static checks",
    )
    require(
        re.search(r"^\s{4}name:\s*Streaming probe gate\s*$", ci_text, re.MULTILINE)
        is not None,
        "ci.yml must keep the Streaming probe gate check name for required checks",
    )
    require(
        "core.quotepath=false" in ci_text,
        "ci.yml classification must disable git path quoting for non-ASCII paths",
    )
    require(
        "-p game-core --all-features" not in ci_text
        and "-p game-core --no-default-features" not in ci_text
        and "-p game-core --features net" not in ci_text,
        "ci.yml must not run duplicate game-core feature combinations",
    )
    require(
        "-p game-engine --no-default-features --features net,jit" in ci_text,
        "ci.yml must keep the explicit game-engine net,jit projection loopback test",
    )
    require(
        "--no-renames" in ci_text,
        "ci.yml classification must keep deletion side of renames",
    )
    require(
        ci_text.count(
            "github.ref == 'refs/heads/main' || startsWith(github.ref, 'refs/heads/ci/')"
        )
        >= 4,
        "ci.yml Test/gdext/godot/streaming must run by scope on ci/* pushes like PRs",
    )
    messages.append("ci.yml keeps workflow triggers unfiltered and gates jobs via scope")

    # Shared build dependencies must trigger the path-filtered workflows too.
    shared_paths = {
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
        "vendor/**",
        ".cargo/**",
    }
    for name in ("perf.yml", "rule-matrix.yml"):
        blocks = extract_path_blocks((workflow_dir / name).read_text(encoding="utf-8"))
        require(blocks, f"{name} has no paths filters")
        for block in blocks:
            missing = sorted(shared_paths - set(block))
            require(
                not missing,
                f"{name} paths filter misses shared dependencies: {missing}",
            )
    perf_blocks = extract_path_blocks((workflow_dir / "perf.yml").read_text(encoding="utf-8"))
    for block in perf_blocks:
        require(
            {"crates/**", "game-core/**", "game-engine/**"} <= set(block),
            "perf.yml paths filter misses Rust workspace crates",
        )
    rule_blocks = extract_path_blocks(
        (workflow_dir / "rule-matrix.yml").read_text(encoding="utf-8")
    )
    for block in rule_blocks:
        require(
            {"game-core/**", "game-engine/**"} <= set(block),
            "rule-matrix.yml paths filter misses game-core/game-engine",
        )
    messages.append("perf.yml and rule-matrix.yml include shared dependency paths")

    # All Cargo invocations in CI/build scripts must stay locked (cargo fmt exempt).
    cargo_verb = re.compile(
        r'(?<![\w-])(?:cargo|"\$CARGO_CMD"|\$CARGO_CMD)\s+'
        r'(?:ndk\s+-t\s+\S+\s+)?'
        r"(build|test|check|clippy|bench|run|tree|install)\b"
    )
    files = list(sorted(workflow_dir.glob("*.yml"))) + [
        ROOT / "build.sh",
        ROOT / ".github/scripts/perf/ab.sh",
        ROOT / "tools/spatial_free_host.sh",
    ]
    unlocked: list[str] = []
    for path in files:
        for lineno, line in enumerate(
            path.read_text(encoding="utf-8").splitlines(), start=1
        ):
            stripped = line.lstrip()
            if stripped.startswith("#"):
                continue
            match = cargo_verb.search(line)
            if match and "--locked" not in line:
                unlocked.append(f"{path.relative_to(ROOT)}:{lineno}:{line.strip()}")
    require(not unlocked, "Cargo commands missing --locked:\n" + "\n".join(unlocked))
    messages.append("CI/build/helper Cargo commands all carry --locked")
    return messages


def check_docs() -> list[str]:
    matrix = ROOT / "docs/开发指南/支持矩阵.md"
    require(matrix.is_file(), "docs/开发指南/支持矩阵.md is missing")
    text = matrix.read_text(encoding="utf-8")
    required = [
        "Minimal",
        "Client",
        "Server",
        "Full",
        "Mobile",
        "当前支持",
        "目标",
        "缺口",
        "依赖",
        "平台",
        "命令",
        "检查项",
        "E11",
        "E14",
        "E17",
    ]
    for token in required:
        require(token in text, f"support matrix missing {token!r}")
    ci_doc = (ROOT / "docs/ci.md").read_text(encoding="utf-8")
    require("支持矩阵" in ci_doc, "docs/ci.md must link the support matrix")
    require("scope" in ci_doc, "docs/ci.md must describe the scope gate")
    require("ci/*" in ci_doc, "docs/ci.md must document ci/* acceptance branch pushes")
    require("ci/*" in text, "support matrix must document ci/* acceptance branch pushes")
    return ["support matrix and docs/ci.md mention required configurations"]


def main() -> int:
    try:
        messages: list[str] = []
        for check in (check_manifests, check_toolchain, check_workflows, check_docs):
            messages.extend(check())
    except (CheckFailure, OSError, tomllib.TOMLDecodeError, KeyError) as error:
        print(f"support_matrix_check: FAIL: {error}", file=sys.stderr)
        return 1
    for message in messages:
        print(f"support_matrix_check: ok: {message}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
