#!/usr/bin/env bash
# 无空间最小测试宿主入口：先独立检查依赖树，再运行无坐标固定步测试。
#
# 用法:
#   tools/spatial_free_host.sh              # 依赖检查 + 运行宿主测试
#   tools/spatial_free_host.sh --deps-only  # 只检查 cargo tree（不编译）
#
# 依赖检查按 game-engine 包关闭默认特性解析，避免与整个工作区联编时特性合并。
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

DEPS_ONLY=0
case "${1:-}" in
    "") ;;
    --deps-only) DEPS_ONLY=1 ;;
    *)
        echo "用法: $0 [--deps-only]" >&2
        exit 2
        ;;
esac
if [ "$#" -gt 1 ]; then
    echo "用法: $0 [--deps-only]" >&2
    exit 2
fi

# 禁止拉入体素、Godot、网络、Actor、物理，以及反向依赖应用宿主 game-core。
FORBIDDEN_RE='^(voxel|godot|gdext|gdextension|actor_runtime|plusthree|avian|parry|rapier|bevy_replicon|bevy_renet|renet|game-core)[a-zA-Z0-9_-]*( |$)'

# 包含 dev 边：cargo test 编译本测试时也会解析 game-engine 的 dev-dependencies。
tree="$(cargo tree --locked -p game-engine --no-default-features --edges normal,build,dev --prefix none)"
if ! grep -Eq '^game-engine v' <<<"$tree" || ! grep -Eq '^bevy v' <<<"$tree"; then
    echo "[spatial_free_host] 依赖树未找到 game-engine / bevy，解析结果异常" >&2
    exit 1
fi
if matches="$(grep -E "$FORBIDDEN_RE" <<<"$tree")"; then
    echo "[spatial_free_host] game-engine 无默认特性拉入了禁止依赖：" >&2
    echo "$matches" >&2
    exit 1
fi
echo "[spatial_free_host] 依赖树检查通过：无体素、Godot、网络、Actor、物理或 game-core"

if [ "$DEPS_ONLY" -eq 1 ]; then
    exit 0
fi

cargo test --locked -p game-engine --no-default-features --features jit --test spatial_free_host --test incubator
