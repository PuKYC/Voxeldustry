#!/bin/bash
# UI 静态检查 / headless 冒烟（无需编辑器）。
#
# 用法:
#   tools/ui_check.sh               # 静态 UI / Mod 功能检查（秒级）
#   tools/ui_check.sh --gameplay    # 追加场景游玩探针（需已构建扩展）
#   tools/ui_check.sh --streaming   # 追加纯内存流式 / 驻留 / 压力探针（需优化版扩展）
#   tools/ui_check.sh --snapshot    # 追加规则跟踪 / 编译生存快照集成探针（需已构建扩展）
#   GODOT_BIN=/path/to/godot tools/ui_check.sh
#
# 做的事情：
#   1. 生成 .godot/global_script_class_cache.cfg（无编辑器时的 class_name 缓存）；
#   2. 依次运行 UI 相关 headless 测试，任一失败即非零退出：
#      - ui_smoke_test.gd        HUD / 方案 / 槽位 / 动作按钮 / 暂停菜单
#      - ui_layout_test.gd       HudSlot 区域层多视口布局（844x390 / 1280x800 / 1920x1080）
#      - input_bindings_test.gd  语义绑定层 + 动作簇互斥排布
#      - ui_settings_test.gd     UiState 设置落盘 / 左手 / 浮动摇杆 / 暂停菜单设置区
#      - virtual_gameplay_input_test.gd  物理与虚拟输入来源 / 边沿 / 转场
#      - mod_ui_test.gd          数据声明 / 宿主动作 / 窄屏面板
#      - presentation_access_test.gd   接收端授权 / 撤权 / 重进和合并后清理
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
GODOT_BIN="${GODOT_BIN:-godot}"
PROJECT_DIR="$REPO_ROOT/godot-project"

if ! command -v "$GODOT_BIN" >/dev/null 2>&1 && [ ! -x "$GODOT_BIN" ]; then
    echo "找不到 Godot：GODOT_BIN=$GODOT_BIN" >&2
    exit 127
fi

# Some checks intentionally replace ui_settings.cfg. Never point them at a real profile.
TMP_ROOT="$(cd -- "${TMPDIR:-/tmp}" && pwd -P)"
USER_DATA_TMP="$(mktemp -d "$TMP_ROOT/dsh-ui-check.XXXXXXXX")"
if [ "$USER_DATA_TMP" != "$(cd -- "$USER_DATA_TMP" && pwd -P)" ] ||
        [ "$(dirname -- "$USER_DATA_TMP")" != "$TMP_ROOT" ]; then
    echo "[ui_check] 无法隔离用户数据：$USER_DATA_TMP" >&2
    exit 1
fi
trap 'rm -rf -- "${USER_DATA_TMP:?}"' EXIT
case "$(uname -s)" in
    Darwin) export HOME="$USER_DATA_TMP" ;;
    MINGW*|MSYS*|CYGWIN*) export APPDATA="$(cygpath -aw "$USER_DATA_TMP")" ;;
    *) export XDG_DATA_HOME="$USER_DATA_TMP" ;;
esac

run_test() {
    local script_path="res://test/$1"
    if [ ! -f "$PROJECT_DIR/test/$1" ]; then
        echo "[ui_check] 缺少测试：$1" >&2
        return 1
    fi
    echo "[ui_check] ==== $1 ===="
    "$GODOT_BIN" --headless --path "$PROJECT_DIR" --script "$script_path"
}

"$GODOT_BIN" --headless --path "$PROJECT_DIR" --script res://test/gen_class_cache.gd
run_test ui_smoke_test.gd
run_test ui_layout_test.gd
run_test input_bindings_test.gd
run_test ui_settings_test.gd
run_test virtual_gameplay_input_test.gd
run_test mod_ui_test.gd
run_test presentation_access_test.gd
run_test payload_codec_test.gd
run_test voxel_group_test.gd
run_test param_panel_check.gd
run_test world_launcher_check.gd

# 可选：真实场景集成探针（需要 godot-project/bin/debug 下已构建 GDExtension，会启动 Bevy 后端）。
if [ "${1:-}" = "--gameplay" ]; then
    run_test ui_gameplay_probe.gd
fi

# 流式探针的时限需要优化版扩展；编辑器可执行文件仍从 debug 槽位加载。
if [ "${1:-}" = "--streaming" ]; then
    echo "[ui_check] ==== streaming_check.tscn ===="
    "$GODOT_BIN" --headless --path "$PROJECT_DIR" res://test/streaming_check.tscn
fi

# 可选：真实扩展运行时探针（规则跟踪 + 编译生存快照保存 / 恢复，需已构建扩展）。
if [ "${1:-}" = "--snapshot" ]; then
    run_test rule_trace_check.gd
    run_test compiled_survival_snapshot_test.gd
fi
