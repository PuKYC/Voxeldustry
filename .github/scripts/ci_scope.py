#!/usr/bin/env python3
"""Classify changed paths for layered CI triggers (E14).

The classification is deliberately conservative: documentation-only changes are
the only case that skips build jobs, and every shared build dependency maps to
all relevant scopes. Unknown/empty change sets are treated as a full run.
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path
from typing import Iterable, Sequence

# Paths shared by every Rust build/rebuild. Keep this list in sync with
# docs/开发指南/支持矩阵.md and tools/support_matrix_check.py.
SHARED_PATHS: set[str] = {
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain",
    "rust-toolchain.toml",
    "build.sh",
    ".github/workflows/ci.yml",
    ".github/scripts/ci_scope.py",
    "tools/support_matrix_check.py",
}
SHARED_PREFIXES: tuple[str, ...] = (".cargo/", "vendor/")

EXTENSION_PATHS: set[str] = SHARED_PATHS | {
    "tools/ui_check.sh",
}
EXTENSION_PREFIXES: tuple[str, ...] = SHARED_PREFIXES + (
    "crates/",
    "game-core/",
    "game-engine/",
    "godot-client-ext/",
    "godot-project/",
)

SIMULATION_PATHS: set[str] = SHARED_PATHS | {
    "tools/spatial_free_host.sh",
}
SIMULATION_PREFIXES: tuple[str, ...] = SHARED_PREFIXES + (
    "crates/",
    "game-core/",
    "game-engine/",
)

STREAMING_PATHS: set[str] = EXTENSION_PATHS
STREAMING_PREFIXES: tuple[str, ...] = EXTENSION_PREFIXES

OUTPUT_KEYS = ("docs_only", "code", "simulation", "extension", "streaming")


def _normalize(path: str) -> str:
    path = path.strip().replace("\\", "/")
    while path.startswith("./"):
        path = path[2:]
    return path


def _matches(path: str, exact: set[str], prefixes: Sequence[str]) -> bool:
    if path in exact:
        return True
    return any(path.startswith(prefix) for prefix in prefixes)


def is_doc(path: str) -> bool:
    return path.startswith("docs/") or path.lower().endswith(".md")


def full_scope() -> dict[str, bool]:
    return {
        "docs_only": False,
        "code": True,
        "simulation": True,
        "extension": True,
        "streaming": True,
    }


def classify(paths: Iterable[str]) -> dict[str, bool]:
    cleaned = [_normalize(path) for path in paths if _normalize(path)]
    if not cleaned:
        return full_scope()
    if all(is_doc(path) for path in cleaned):
        return {
            "docs_only": True,
            "code": False,
            "simulation": False,
            "extension": False,
            "streaming": False,
        }
    return {
        "docs_only": False,
        "code": True,
        "simulation": any(
            _matches(path, SIMULATION_PATHS, SIMULATION_PREFIXES)
            for path in cleaned
        ),
        "extension": any(
            _matches(path, EXTENSION_PATHS, EXTENSION_PREFIXES) for path in cleaned
        ),
        "streaming": any(
            _matches(path, STREAMING_PATHS, STREAMING_PREFIXES) for path in cleaned
        ),
    }


def as_env(scope: dict[str, bool]) -> str:
    return "\n".join(
        f"{key}={'true' if scope[key] else 'false'}" for key in OUTPUT_KEYS
    ) + "\n"


def _self_test() -> None:
    docs = classify(["docs/ci.md", "CONTRIBUTING.md"])
    assert docs["docs_only"] and not docs["code"]
    assert not docs["simulation"] and not docs["extension"] and not docs["streaming"]

    shared = classify(["rust-toolchain.toml"])
    assert shared == {key: key != "docs_only" for key in OUTPUT_KEYS}

    vendor = classify(["vendor/plusthree-0.1.9/src/lib.rs"])
    assert vendor["code"] and vendor["simulation"] and vendor["extension"]

    engine = classify(["game-engine/src/lib.rs"])
    assert engine["simulation"] and engine["extension"] and engine["streaming"]

    godot = classify(["godot-project/bevy_client/bevy_client.gd"])
    assert godot["code"] and godot["extension"] and godot["streaming"]
    assert not godot["simulation"]

    ui = classify(["tools/ui_check.sh"])
    assert ui["extension"] and ui["streaming"] and not ui["simulation"]

    report = classify(["tools/simulation_report.py"])
    assert report["code"] and not report["extension"] and not report["simulation"]

    mixed = classify(["docs/ci.md", "game-core/src/lib.rs"])
    assert not mixed["docs_only"] and mixed["code"] and mixed["simulation"]

    chinese_docs = classify(["docs/开发指南/支持矩阵.md"])
    assert chinese_docs["docs_only"] and not chinese_docs["code"]

    # git diff --no-renames 将代码移入 docs 的重命名拆成删除 + 新增两行。
    moved_into_docs = classify(["game-core/src/moved.rs", "docs/moved.md"])
    assert not moved_into_docs["docs_only"]
    assert moved_into_docs["code"] and moved_into_docs["simulation"]
    assert moved_into_docs["extension"] and moved_into_docs["streaming"]

    assert classify([]) == full_scope()
    print("ci_scope self-test ok")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--full", action="store_true", help="treat as a full run")
    parser.add_argument("--paths-from", type=Path, help="file with one path per line")
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument(
        "--format",
        choices=("env", "json"),
        default="env",
        help="output format (default: GitHub env key=value lines)",
    )
    args = parser.parse_args()

    if args.self_test:
        _self_test()
        return 0

    if args.full:
        scope = full_scope()
    elif args.paths_from:
        scope = classify(args.paths_from.read_text(encoding="utf-8").splitlines())
    else:
        parser.error("one of --full, --paths-from or --self-test is required")

    if args.format == "json":
        print(json.dumps(scope, ensure_ascii=False, sort_keys=True))
    else:
        print(as_env(scope), end="")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
