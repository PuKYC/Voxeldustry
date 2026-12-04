---
title: Godot UI 方案
type: 架构文档
status: active
created: 2026-10-21
updated: 2026-11-24
tags:
  - 项目架构
  - UI
  - 输入
  - 移动端
source: "代码阅读 @ 本次 UI 适配；参数面板 ParamPanel 契约 @ 2026-11-12；只读差异面板 ReadOnlyDiffPanel @ 2026-11-12"
---

# Godot UI 方案

桌面、手机、平板、手柄共用一套 UI 树。**Godot 游戏客户端是宿主**：它分开处理 `platform`（缩放与安全区）、`scheme`（输入呈现）、`compact_level`（精简级别），用 HudSlot、触控避让和局部排布保护核心操作。玩家选布局、改键、固定快捷动作并触发；玩法侧仍决定能力和执行状态。物理输入与触屏经过同一个 `BevyInput` 提交原有语义动作，Rust 不认键位。

## 目标与边界

| 目标 | 做法 |
| --- | --- |
| 一套 UI 适配桌面 / 手机 / 平板 / 手柄 | 单 UI 树 + 输入方案位掩码显隐，不维护两套界面 |
| 分辨率与刘海屏自适应 | HudSlot 区域层 + 断点 + 移动端目标逻辑宽度 + 安全区内缩 + 触控区域避让 |
| 元素不写坐标 | HudWidget 只声明 tray / align / priority / schemes / compact_level，可按方案覆盖（scheme_overrides）与同组互斥（group_id） |
| 普通 Mod 不写设备分支 | 当前本机世界启用的包可提供 `ui.json`，由宿主生成状态条和动作；`register_external(scene, meta)` 仅给可信客户端场景 |
| 触屏不新增后端输入链路 | 控件按来源写入 `BevyInput` 的虚拟输入区；物理、虚拟分源采集，再走同一个 `submit_input_frame()` |
| 暂停与玩法输入互斥 | `UiState.menu_depth` 门控采集，后端暂停走 `pause_bevy()`；Mod 面板不暂停，只屏蔽物理玩法输入及旧 HUD 触控 |

明确不做（本次边界）：

- 不做布局求解器、约束系统、绝对坐标布局；复杂排列由容器嵌套解决。
- 不做 desktop / mobile 两套场景或两套 HUD。
- 不在 HudWidget 里判断分辨率、写坐标、算安全区。
- 不在 Rust 侧识别触屏设备；Rust 只看到合并后的语义动作、移动轴和视角输入。

## 目录与文件

| 路径 | 作用 | 状态 |
| --- | --- | --- |
| `godot-project/ui/ui_root.gd` / `ui_root.tscn` | UI 根（CanvasLayer）：9 个 SafeArea HudSlot、视口中心、缩放与输入方案、避让、暂停 / Mod 面板、F3 调试层 | 已实现 |
| `godot-project/ui/hud_slot.gd` | 自绘区域层容器：最小尺寸只取 reserve、主轴对齐 / 自动换行、inset 避让、边缘预留带 | 本轮新增 |
| `godot-project/ui/touch_regions.gd` | 触控区域登记表：摇杆 / 动作簇 / 视角区的矩形与槽位 inset 汇总 | 本轮新增 |
| `godot-project/ui/ui_state.gd` | UI 全局静态状态，无 Autoload；期 3 设置字段 + `load_settings` / `save_settings`（user://ui_settings.cfg） | 已实现 |
| `godot-project/ui/hud_widget.gd` | HudWidget 契约基类（Control）；`scheme_overrides` 按方案覆盖 tray / align / priority / min_size | 已实现 |
| `godot-project/ui/hud_registry.gd` | 槽位注册表 + priority 排序（不再依赖 BoxContainer）+ `relocate()` + 同组互斥 + mod 注册校验 | 已实现 |
| `godot-project/ui/input/input_bindings.gd` | 输入绑定层（纯 static）：槽位 → 语义动作、上下文解析、预设、键位提示、KBM 提交前重映射 | 本轮新增 |
| `godot-project/ui/input/action_cluster.gd` | 触屏动作簇：矩形命中区不相交，核心优先、可选 Mod 固定项溢出回面板，支持大小 / 透明度 / 左手镜像 | 已实现 |
| `godot-project/ui/input/action_button_host.gd` | 动作簇宿主：读语义通道表 / 能力位 / INTERACTION 目标，刷新动作簇与键鼠提示，统一释放 | 本轮新增 |
| `godot-project/ui/input/button_specs.gd` | 旧通道 → 按钮映射表，已废弃（保留空壳避免旧脚本解析失败） | 已废弃 |
| `godot-project/ui/widgets/action_button.gd` | 自绘动作按钮（`Control`，由 ActionCluster 管理），按触摸 index 产生按下 / 释放 | 本轮重写 |
| `godot-project/ui/widgets/action_hints.gd` | 键鼠 / 手柄动作提示（仅 KBM / GAMEPAD 显示） | 本轮新增 |
| `godot-project/ui/debug/hud_debug_overlay.gd` | F3 只读调试层（尺寸 / 缩放 / 安全区 / 断点 / 元素矩形 / 重叠告警） | 已实现 |
| `godot-project/ui/widgets/` | 内置 HUD：准星、血条、交互提示、触屏暂停按钮 | 已实现 |
| `godot-project/ui/widgets/touch_slider.gd` | 触摸可拖动的 `HSlider`（原生 HSlider 只认鼠标事件） | 已实现 |
| `godot-project/ui/widgets/pause_button.gd` / `.tscn` | 触屏暂停按钮（仅 TOUCH 方案显示，落 TOP / END 槽位） | 已实现 |
| `godot-project/ui/touch/touch_controls.gd` / `.tscn` | 触屏控件层：虚拟摇杆 + 视角区 + 浮动摇杆区；左手镜像、避让登记 | 已实现 |
| `godot-project/ui/touch/touch_joystick.gd` | 单指虚拟摇杆，写 `move_*` 动作强度；推到边缘自动 `sprint` | 已实现 |
| `godot-project/ui/screens/pause_menu.gd` / `.tscn` | 暂停菜单：安全区内可滚动内容和固定继续 / 返回，不修改世界配置 | 已实现 |
| `godot-project/ui/mod/` | `ModUiCatalog` 校验声明，`ModUiHost` 管理当前世界，`ModUiBadge` / `ModUiDrawer` 生成紧凑 HUD 与滚动面板 | 已实现 |
| `godot-project/ui/widgets/touch_scroll_container.gd` | 暂停与 Mod 面板共用触摸滚动；竖向拖动取消子按钮点按 | 已实现 |
| `godot-project/ui/screens/readonly_diff_panel.gd` | 只读差异面板（纯代码构建）：mod / 插件 / 动作 / 参数四区，空差异显示「装配完全一致」；`continue_requested` / `close_requested` | 本轮新增 |
| `godot-project/ui/screens/param_panel.gd` | 通用 mod 参数面板（纯代码构建）：按 group 分节，Bool / Int / Fixed / Enum 控件，`visible_if` 联动，World 参数「建档后不可改」标记；`load_schema` / `collect_values` / `reset_defaults` / `set_value` / `close_requested`；`apply_button()` 由建档面板改文案后复用 | 本轮新增 |
| `godot-project/bevy_client/camera/camera_rig.gd` | 相机：`camera_rig` 组、`set_ui_blocked()`、触屏 / 菜单不捕获鼠标 | 已实现 |
| `godot-project/test/ui_smoke_test.gd` | UI headless 冒烟（`extends SceneTree`），按 P0-P6 分阶段覆盖 | 已实现 |
| `godot-project/test/gen_class_cache.gd` | 无编辑器时生成 `class_name` 缓存 | 已实现 |
| `tools/ui_check.sh` | 一步跑完类名缓存 + UI 冒烟 | 已实现 |

`UiRoot` 的场景文件只挂脚本，整棵布局树在 `_build_layout()` 里用代码构建，避免场景文件与适配逻辑两头维护。

参数面板只用于新建存档。宽屏建档页左侧勾选玩法插件，右侧调整所选组合的 World 参数；安全区内的可用宽度不足时，参数区排在插件列表下方，整个表单共用一个竖向触摸滚动区。确认和取消都在两区之后。修改留在本次建档草稿，切换布局不清空，取消即丢弃。创建时一次性提交选择和参数。普通加载不显示配置表，暂停菜单也不提供编辑入口。


只读差异面板同样由 `UiRoot` 在 `_instantiate_optional()` 里实例化。`bevy_client.gd` 在只读启动后轮询 `streaming_diagnostics()`，读到 `world` 快照才取一次 `get_world_load_diff()` 并发 `world_load_diff_ready(diff)`；`UiRoot` 接住后打开面板。面板的 Continue 收起菜单回到只读世界，Back 回到暂停面板。


可选子场景按“存在才加载”处理（`ResourceLoader.exists`）：触屏控件、暂停菜单、内置 HUD 场景缺失时 UiRoot 照常启动，只是少对应部件。这让 UI 骨架与具体控件可以分开落地。`ActionButtonHost` 不是场景：`enable_touch_controls` 为真时由 UiRoot 在代码里创建，它再创建 `ActionCluster`（触屏）与 `ActionHints`（键鼠 / 手柄）；无 client 时按钮数为 0。

## 布局树

```text
UiRoot (CanvasLayer, layer=10, PROCESS_MODE_ALWAYS)
└ UiTree (Control, 全屏, MOUSE_FILTER_IGNORE, 内置 Theme)
  ├ ViewportCenter (HudSlot, CENTER)   ← 准星跟随完整视口，不跟安全区移动
  ├ TouchControls / PauseMenu / ReadOnlyDiffPanel / ModDrawer / 调试层
  └ SafeArea (MarginContainer)          ← HUD 安全区 + 基础边距
    ├ TopBegin (HudSlot, TOP/BEGIN)     ┐
    ├ TopCenter (HudSlot, TOP/CENTER)   │ 9 个区域层全部铺满 SafeArea，
    ├ TopEnd (HudSlot, TOP/END)         │ 互相叠放、各自只对一个边缘负责。
    ├ MidBegin (HudSlot, LEFT/CENTER)   │ 最小尺寸只取 reserve，
    ├ MidCenter (HudSlot, CENTER)       │ 不取子元素之和。
    ├ MidEnd (HudSlot, RIGHT/CENTER)    │
    ├ BottomBegin (HudSlot, BOTTOM/BEGIN)│
    ├ BottomCenter (HudSlot, BOTTOM/CENTER, reserve 72 = 快捷栏预留带)
    └ BottomEnd (HudSlot, BOTTOM/END)   ┘
```

主体是「9 个独立叠放的安全区域层」，另外给准星一个全视口 `viewport_center` 槽：

| 问题（旧布局） | 新布局 |
| --- | --- |
| 槽位是 HBox / VBox，最小尺寸 = 子元素之和；元素一多就把 MidTray 撑出屏幕 | HudSlot 最小尺寸只取 reserve；子元素再多也只在自己的内容区里换行 / 夹取，不改变槽位尺寸 |
| 子元素少 / 隐藏时槽位塌成 0，上下托盘高度变化推动中间区域，准星漂移 | 九个槽都铺满 SafeArea，不共享高度；`mid_center` 居中于安全区，准星独立居中于完整视口 |
| 元素增减导致其它元素位移 | 跨槽位完全独立；同槽位内的重排只影响该槽位 |

各槽位用 `MOUSE_FILTER_IGNORE`，不拦输入，真正可交互的控件自己打开鼠标过滤。

### HudSlot 行为

- 主轴：top / bottom 水平，mid 垂直；主轴放不下自动换行 / 换列（`wrap`），交叉轴由 `edge` 决定（TOP 贴顶、BOTTOM 贴底、LEFT 贴左、RIGHT 贴右、CENTER 居中）。
- 主轴对齐 `align`：BEGIN 从头排、END 贴端、CENTER 整体居中；换行 / 换列朝远离该边缘的方向展开。
- `inset: Vector4` 给槽位划避让区；`reserve: Vector2` 是边缘预留带（bottom_center 的 72 就是快捷栏占位，现在没有元素也保留）。
- 隐藏的子元素不占位、不参与排布（可见性变化会触发 deferred 重排）。
- 子元素请求尺寸取 `get_combined_minimum_size()` 并夹到内容区；若引擎最小尺寸拒绝缩小，记录 `debug_warnings`，只把分配 footprint 夹进内容区。布局测试检查 footprint，F3 显示实际元素矩形；不替任意自定义控件保证实际尺寸。
- 槽位直接设置子元素 `position/size`，因此子元素必须保持默认 anchors。

### 避让层（TouchRegionRegistry）

摇杆与视角层在 SafeArea 之外，动作簇在槽位里；它们向区域层登记占用矩形：

```text
VirtualJoystick / JoystickZone ─┐
ActionCluster ────────────────┼─→ UiRoot.update_touch_region(name, rect, reserves)
LookArea（只登记不避让）──────┘        └→ TouchRegionRegistry.slot_insets()
                                          └→ HudSlot.set_inset()
```

- `reserves` 形如 `{"bottom_begin": Vector4(left, top, right, bottom)}`，单位是设计单位；同一槽位每边取 max。
- 摇杆：右手登记 `bottom_begin` 左避让（宽度 + 边距），左手登记 `bottom_end` 右避让；浮动摇杆未激活时释放登记。
- 动作簇：登记自身矩形，给 `bottom_center` 的对应侧留出空间，不给自己所在的槽位避让。
- 视角区：只登记矩形不避让——HUD 在它上层且按钮先吃触摸。
- 平板触屏额外把底部槽位往里收（`TABLET_EXTRA_EDGE`），让动作簇离边缘更远。

## 托盘与槽位契约

`HudWidget` 用两个枚举声明位置：

| 枚举 | 取值 |
| --- | --- |
| `Tray` | `TOP` / `BOTTOM` / `LEFT` / `RIGHT` / `CENTER` / `VIEWPORT_CENTER` |
| `Align` | `BEGIN` / `CENTER` / `END` |

注册表据此落到以下槽位：

| Tray | Align | 槽位 key |
| --- | --- | --- |
| TOP | BEGIN / CENTER / END | `top_begin` / `top_center` / `top_end` |
| BOTTOM | BEGIN / CENTER / END | `bottom_begin` / `bottom_center` / `bottom_end` |
| LEFT | 忽略 | `mid_begin` |
| RIGHT | 忽略 | `mid_end` |
| CENTER | 忽略 | `mid_center` |
| VIEWPORT_CENTER | 忽略 | `viewport_center`（仅需和相机视口对齐的控件使用） |

LEFT / RIGHT 的 Align 不改变落点，只影响同槽内的排序。

槽内顺序由 `HudRegistry._insert` 在插入时按 `effective_priority()` 算 index（任意 Control 槽位都适用，不再要求 BoxContainer）：BEGIN 槽里 priority 越大越靠屏幕边缘，其余槽相反。

注册规则（`HudRegistry.register`）：

1. `widget_id` 为空时退回节点名；为空且无节点名直接拒绝。
2. 重复 id 拒绝，不静默覆盖。
3. `tray` 取 `CENTER` 或未知值时都落 `mid_center`；只有注册表还没 `setup()`（槽位不存在）时才因取不到槽位而拒绝。
4. 插入槽位后调 `attach(ui_root)`，再按当前方案 `relocate()`（槽位 / 排序 / min_size）并重算同组激活，最后广播 `scheme` / `compact_level` / 菜单状态；随后对 HudSlot 调 `mark_dirty()`。`refresh_scheme()` / `refresh_compact()` / `refresh_menu()` 同样在末尾重排。

**角色 → 区域映射**（本期只落状态条与动作按钮）：血条键鼠 / 手柄落 `bottom_begin`、触屏用 `scheme_overrides` 落 `top_begin`；暂停按钮仅触屏、落 `top_end`；动作簇仅触屏、落 `bottom_end`（左手模式改 `bottom_begin`）。

元素不写任何坐标；要新位置就声明 tray + align，要次序就调 priority。

## 自适应：platform / scheme / compact_level 三量分离

三个量各管一段，互不替代，也**不互相反推**：

| 量 | 取值 | 静态 / 动态 | 决定什么 |
| --- | --- | --- | --- |
| `platform` | `DESKTOP` / `PHONE` / `TABLET` | 静态（启动与缩放重算时写一次） | 缩放目标、安全区计算、基础边距 |
| `scheme` | `TOUCH` = 1 / `KBM` = 2 / `GAMEPAD` = 4（位掩码） | 动态（输入事件） | 元素显隐（`schemes`）、`scheme_overrides` 重排、动作按钮映射 |
| `compact_level` | `0` / `1` / `2` | 动态（逻辑宽度） | 哪些元素因太窄而隐藏 |

铁律：**边距与缩放看 `platform`，不看 `scheme`。** 平板接键盘时 `platform` 仍是 `TABLET`、`scheme` 变成 `KBM`，界面不该因为输入方案抖动而跳边距或跳缩放。`UiRoot._update_platform()` 在 `_apply_scale()` 开头写 `UiState.platform`：

| 判定 | platform |
| --- | --- |
| 桌面（非 mobile） | `DESKTOP` |
| mobile 且屏幕对角线 >= 7 英寸 | `TABLET` |
| mobile 且更小 | `PHONE` |
| `debug_force_mobile` | `PHONE`（它模拟手机缩放公式） |

### 1. 缩放：content_scale_factor

`project.godot` 的基准视口是 1920×1080，窗口覆盖 1280×720，拉伸模式 `canvas_items` + `expand`；逻辑尺寸随窗口变化，不由拉伸裁切。移动端固定横屏（`window/handheld/orientation=0`），所以“手机目标逻辑宽 900”按横屏宽度算。

| 场景 | 计算 |
| --- | --- |
| `platform == DESKTOP` | `_base_factor = 1.0`，只有用户缩放生效 |
| `platform == PHONE` / `TABLET` | `stretch = min(win.x / 1920, win.y / 1080)`；`target` 手机 900 / 平板 1280；`base = clamp(win.x / (target * stretch), 1, 8)` |
| 用户缩放 | `set_ui_scale(v)`，`v` 夹在 0.8–1.3 |
| 最终值 | `factor = clamp(base * user, 0.5, 8)`，写入 `Window.content_scale_factor` 与 `UiState.ui_scale` |

手机 / 平板按屏幕对角线长度判定：`screen.length() / screen_get_dpi() >= 7 英寸` 走平板目标宽度 1280，否则 900。目标是把逻辑宽收敛到 900（手机）/ 1280（平板）附近：屏幕比 16:9 更宽时 `stretch` 由高度决定、正好命中目标；更高的比例会按 `stretch` 略放大。HUD 元素用“设计单位”写尺寸，就能在两种设备上观感接近。

桌面不套 `content_scale_factor`，改窗口大小只改变逻辑宽高（由断点接管）。

`@export var debug_force_mobile` 强制走移动端公式：headless 冒烟用它验证“900 逻辑宽 → 紧凑等级 1”，桌面调它也能预览移动端断点与安全区行为（安全区仍由平台给值，桌面为 0）。

### 2. 断点：compact_level

断点看逻辑宽度（设计单位），不是物理像素：

| 逻辑宽度 | compact_level | 含义 |
| --- | --- | --- |
| `>= 1000` | 0 | 正常 |
| `760 <= w < 1000` | 1 | 紧凑 |
| `w < 760` | 2 | 极窄 |

逻辑尺寸从 `get_viewport().get_visible_rect().size` 取，且**延迟一帧再读**：`content_scale_factor` 生效是延迟的，尺寸变化当帧读到的还是旧值。变化时写 `UiState.compact_level`、调 `registry.refresh_compact(level)` 并发 `compact_changed`。

元素用 `compact_level` 声明“紧凑到几级就隐藏”：`0` 表示永不因紧凑隐藏，`1` 表示 level >= 1 时隐藏，依此类推。隐藏而不是缩小，避免挤成不可读的小字。

### 3. 安全区：safe_insets

只在移动端内缩（Android edge-to-edge 下必须做，否则刘海、挖孔、手势条会盖住 HUD）：

1. `DisplayServer.get_display_safe_area()` 拿到物理像素安全矩形，`DisplayServer.window_get_size()` 拿窗口物理尺寸。
2. 视口逻辑尺寸逐轴除以窗口物理尺寸，得到把安全区像素换回设计单位的比例。
3. 四边内缩 `insets = (left, top, right, bottom)`，各夹到 `>= 0`，写 `UiState.safe_insets`。
4. HUD 的 `SafeArea` 四边 margin = 基础边距 + 对应 inset；暂停和 Mod 面板拿同一份 inset，独立约束滚动框与固定退出按钮。准星不套 inset。
5. 触屏控件挂在 `SafeArea` 之外（贴屏幕物理边缘），所以它的 layout 自己读 `UiState.safe_insets` 避让：摇杆避开左 / 下 insets（视角区是拖拽区、不承载按钮）。触控区域再通过 `update_touch_region()` 向避让层登记矩形，给 `bottom_begin` / `bottom_end` 设置 inset；动作簇作为 HudWidget 进 `bottom_end`，安全区由 `SafeArea` 统一处理。安全区更新后 UiRoot 调 `touch_controls.refresh_layout()` 重排一次；移动端 insets 要延迟一帧才准，所以重排不能省。

基础边距看 `platform`：非 `DESKTOP`（手机 / 平板）`TOUCH_PAD = 16`，`DESKTOP` `EDGE_PAD = 24`（设计单位）。桌面恒 `safe_insets = 0`。

缩放定义设计单位大小，安全区定义可交互范围，断点决定哪些元素精简。HUD 元素从槽位开始排，不逐个计算刘海边距。

## HudWidget 契约

```gdscript
class_name HudWidget
extends Control

@export var widget_id: StringName = &""
@export var tray: Tray = Tray.TOP
@export var align: Align = Align.END
@export var priority: int = 0
@export_flags("Touch:1", "KBM:2", "Gamepad:4") var schemes: int = 7
@export var compact_level: int = 0
## 同组互斥：同组里命中当前 scheme 的元素只激活 priority 最高者。
@export var group_id: StringName = &""
## 按方案覆盖位置：key 是 Scheme 的值（1/2/4），value 可含
## tray / align / priority / min_size（Vector2）。
@export var scheme_overrides: Dictionary = {}
```

生命周期钩子：

| 时机 | 回调 | 用途 |
| --- | --- | --- |
| 注册进槽位 | `attach(ui_root)` → `_on_attach()` | 连接 client 信号、拿 `ui_root` |
| 输入方案变化 | `refresh_scheme(current)` → `_on_scheme_changed()` | 应用 `effective_min_size()`、换图标 / 文案 |
| 同组竞争结果 | `set_group_active(bool)` | 只改显隐，不影响业务数据 |
| 紧凑等级变化 | `apply_compact(level)` → `_on_compact_changed()` | 换布局或提示 |
| 业务数据有无 | `set_data_visible(v)` | 没有 HEALTH 载荷就隐藏血条 |
| 菜单开 / 关 | `refresh_menu()` | 统一隐藏 / 恢复 |

可见性由基类统一算，子类不各写一套：

```text
visible = 业务数据可见 and 当前方案命中 schemes and 未达 compact_level and 同组激活 and 菜单未打开
```

`schemes` 是位掩码：`1` 触屏、`2` 键鼠、`4` 手柄，默认 `7` 全方案可见。

### scheme_overrides：按输入方案覆盖位置

同一个元素在不同方案下可以换槽位、换对齐、换次序、换最小尺寸，而不需要维护多份场景或让元素自己判断设备。覆盖只影响**放置**，不改变 `schemes` 的显隐语义（方案不在 `schemes` 里仍然整体隐藏）。

| key | 类型 | 说明 |
| --- | --- | --- |
| `tray` | `HudWidget.Tray` | 覆盖托盘 |
| `align` | `HudWidget.Align` | 覆盖对齐 |
| `priority` | int | 覆盖槽内排序 |
| `min_size` | Vector2 | 覆盖 `custom_minimum_size`；切回无覆盖方案时恢复默认值 |

key 先按精确值匹配（`{1: ...}`），找不到再找**位掩码相交**的 key（例如 `{3: ...}` 同时命中 TOUCH | KBM），因此组合方案也能共享一份覆盖。位掩码相交这条路径已实现，但冒烟只覆盖精确 key，未单独断言。

元素不直接读字典，而是通过基类方法取**当前方案生效后**的值：

| 方法 | 返回 |
| --- | --- |
| `effective_tray(scheme)` | 覆盖后的 tray，无覆盖用 `tray` |
| `effective_align(scheme)` | 覆盖后的 align |
| `effective_priority(scheme)` | 覆盖后的 priority |
| `effective_min_size(scheme)` | 覆盖后的最小尺寸；默认值在首次需要时记下（不放在 `_ready()`，避免子类覆写 `_ready()` 时跳过） |

`HudRegistry.refresh_scheme()` 里先对每个元素调 `relocate(widget, current)`：按新方案算 `effective_tray()` / `effective_align()` / `effective_priority()`，从当前父容器移除后按新落点重新插入（**同槽也会移除再插一次**，否则新 priority 不会重排），返回父容器是否真的变了；随后元素的 `refresh_scheme()` 把 `effective_min_size()` 写回 `custom_minimum_size` 并触发 `_on_scheme_changed()`；最后 `_apply_groups()` 重算同组激活。顺序不能反：元素在 `_on_scheme_changed()` 里读到的布局必须已经是新方案的。

示例（血条在桌面贴左上、触屏挪到右下并缩小）：

```gdscript
scheme_overrides = {
    UiState.Scheme.TOUCH: {
        "tray": HudWidget.Tray.RIGHT,
        "align": HudWidget.Align.END,
        "priority": 10,
        "min_size": Vector2(180.0, 24.0),
    },
}
```

`register_external()` 的 meta 也接受 `scheme_overrides`；640×480 的尺寸上限对**每个方案**的 `min_size` 都生效，任一方案超限即拒绝注册。

### 同组互斥：group_id（P4）

多个元素声明同一个 `group_id` 时，它们竞争同一个"激活位"：每次注册 / 注销 / 方案变化后，注册表按组统计**命中当前 scheme** 的元素，只让 `effective_priority` 最高的那个 `set_group_active(true)`，其余 `set_group_active(false)` 直接隐藏（不是置灰）；`group_id` 为空不参与。用途是让同一功能在不同方案下准备不同形态的控件，又不至于同时出现两份。

## UiState 静态状态

`ui/ui_state.gd` 是纯静态状态（`class_name UiState extends RefCounted`），**不用 Autoload**：任何场景挂上 UiRoot 就能用，不依赖 `project.godot` 的 autoload 顺序，headless 冒烟也不必初始化引擎单例。

| 字段 | 类型 | 默认 | 含义 |
| --- | --- | --- | --- |
| `platform` | int | DESKTOP | 静态设备类别：DESKTOP / PHONE / TABLET；决定缩放目标、安全区、基础边距 |
| `scheme` | int | KBM | 输入方案位掩码：TOUCH=1 / KBM=2 / GAMEPAD=4 |
| `menu_depth` | int | 0 | 菜单栈深度，> 0 表示暂停中 |
| `backend_paused` | bool | false | 是否已经向后端发过 pause |
| `ui_scale` | float | 1.0 | 当前 `Window.content_scale_factor` |
| `safe_insets` | Vector4 | 0 | 安全区内缩，设计单位 (left, top, right, bottom) |
| `logical_width` / `logical_height` | float | 1920×1080 | 逻辑可用尺寸（设计单位） |
| `compact_level` | int | 0 | 0 正常 / 1 紧凑 / 2 极窄 |
| `action_layout` | int | CONTEXT | 操作布局预设：CONTEXT（精简）/ SPLIT（分开） |
| `button_scale` | float | 1.0 | 动作按钮大小系数 0.8–1.3 |
| `button_opacity` | float | 0.75 | 动作按钮空闲透明度 0.35–1.0 |
| `left_handed` | bool | false | 左手模式：动作簇 / 摇杆 / 视角区镜像 |
| `joystick_mode` | int | FIXED | 摇杆模式：FIXED / FLOATING（左半屏按下处浮起） |

写方只有 UiRoot（`platform` 在 `_apply_scale()` 开头写，`scheme` 在方案检测 / 切换时写）；读方是 HUD 元素、CameraRig、BevyClient。辅助方法：

| 方法 | 用途 |
| --- | --- |
| `has_scheme(v)` | 方案位命中 |
| `set_scheme(v)` | 写方案，返回“是否真的变了”供调用方决定刷新 |
| `is_menu_open()` / `set_menu_open(b)` | 菜单深度 |
| `accepts_gameplay_input()` | `menu_depth == 0`，BevyClient 每帧据此决定是否提交输入 |
| `mouse_look_allowed()` | 菜单未开且非触屏方案 |
| `physical_units(mm)` / `action_button_units(role)` | 毫米 → 设计单位（DPI / content_scale_factor 换算，带下限与回退） |
| `load_settings()` / `save_settings()` | 读写 `user://ui_settings.cfg`（`SETTINGS_VERSION=1`） |
| `reset()` | 全部归默认（测试 / 退出场景用；不删设置文件） |

## 输入方案检测

`UiState.scheme` 是位掩码（`TOUCH = 1`、`KBM = 2`、`GAMEPAD = 4`），当前实现一次只记录一个来源，切换时整体覆盖。

`UiRoot` 在 `_input` 里看事件类型判定：

| 事件 | 判定 |
| --- | --- |
| `InputEventScreenTouch` / `InputEventScreenDrag` | TOUCH |
| `InputEventJoypadButton` / `InputEventJoypadMotion` | GAMEPAD；摇杆轴值低于 `joypad_motion_threshold` 不算（P5 防抖） |
| `InputEventKey` / `InputEventMouseButton` | KBM |
| `InputEventMouseMotion` | KBM，但 `device == DEVICE_ID_EMULATION` 的合成鼠标事件、以及位移小于 `mouse_motion_threshold` 的微动直接忽略（P5 防抖） |

初始方案：`OS.has_feature("mobile")` 或 `DisplayServer.is_touchscreen_available()` 为 TOUCH，否则 KBM。

忽略“触屏模拟鼠标”很关键：`project.godot` 已设 `pointing/emulate_mouse_from_touch=false`，但部分平台 / 系统仍可能发合成事件；一旦把合成鼠标当真鼠标，触屏上会瞬间跳回键鼠方案，触屏控件消失。

方案真的变化时（`UiState.set_scheme` 返回 true 才继续）：

1. 重算缩放与安全区（两者都只看 `platform`，不看 scheme）。
2. 触屏控件显隐。
3. 相机是否被 UI 挡住（触屏方案恒 true）。
4. `registry.refresh_scheme(scheme)`：先 `relocate()` 重排，再广播给所有元素。
5. 发 `scheme_changed(scheme)`。

### 混合设备防抖（P5）

手机 / 平板接鼠标键盘、带触摸屏的笔记本、手柄 + 键鼠同时在线时，多个设备的事件会来回抢 `scheme`：手还在触屏上，鼠标微动一下就把方案切回 KBM，触屏控件消失再闪回来。本轮加三道防抖：

| 防抖 | 行为 |
| --- | --- |
| 方案切换冷却 | `@export var scheme_switch_cooldown: float = 0.5`。**只对来自输入事件的切换生效**（`_set_scheme(next, true)`）：初始化 / 代码显式 `_set_scheme()` 不受冷却限制，否则冒烟与菜单联动会被卡住 |
| 摇杆阈值 | `@export var joypad_motion_threshold: float = 0.35`：`InputEventJoypadMotion` 的 `abs(axis_value)` 低于它不算「用了手柄」，避免漂移反复触发 |
| 鼠标微动忽略 | `@export var mouse_motion_threshold: float = 2.0`（逻辑像素）：`InputEventMouseMotion.relative.length()` 低于它直接忽略；`DEVICE_ID_EMULATION` 的合成鼠标事件本来就忽略 |

触摸（`ScreenTouch` / `ScreenDrag`）、按键、鼠标按键、手柄按键不受幅度阈值限制，只受冷却限制。

防抖不改变「`scheme` 单值覆盖」模型：多个来源同时输入时仍是最近的事件获胜，只是加了时间与幅度门槛。真机上的阈值属于未验证项（见「待办与风险」）。

## 触屏输入映射

触屏不造第二套后端输入。物理键鼠 / 手柄仍用 InputMap，虚拟摇杆、动作按钮和 Mod 面板则以控件为来源在 `BevyInput` 登记。

```text
物理 InputMap ──────────────────────────┐
触屏 / 面板 ActionButton ─┐              │
虚拟摇杆 move_* / sprint ─┴─ 按来源记录 ──┴→ BevyInput.collect_and_submit()
触屏视角与鼠标 Δ ─────────────────────────→ look_delta
 → 同一 submit_input_frame() → InputStaging → 量化 / 能力过滤 / 事件派生
```

- 物理输入仍走按目标重映射；触屏按钮已是语义动作，不再重映射。移动方向取各来源强度最大值合成轴，单个控件释放不清空物理键和其它虚拟控件。
- `emulate_mouse_from_touch=false`；各控件用 `ScreenTouch` / `ScreenDrag` 的 `index` 跟踪所属触点。浮动摇杆视觉中心可夹在屏内，但输入零点始终是实际按下位置；边沿贴近屏幕时不会因视觉偏移而反向满速。
- 隐藏、切换预设、不可用、失焦或卸载时释放对应虚拟动作。打开暂停 / Mod 面板时丢弃过渡边沿；跨转场仍被按住的物理动作先回到中立才重入。
- 动作按钮的矩形先消费触摸，不在按钮区的滑动才交给下层视角区域。摇杆、动作簇与视角区按布局登记避让。


## 输入绑定层与动作簇

### 三层分工

```text
物理输入（键盘 / 触屏 / 手柄）
  → Godot InputBindings（绑定层，可配置）
      物理槽位 → 语义动作（直连 / 上下文解析）
  → Rust 语义动作 + 能力（present / available，确定性不变）
  → INPUTCAPS 回传
  → UI 按钮 / 键位提示 / 显隐（全部由语义能力生成）
```

Rust 只认语义动作与能力，不知道键位；绑定解析在提交前完成，预测回滚与 `InputBuffer` 重演不受影响。

### 语义动作表（Rust）

| 动作 | 通道 | 能力组件 | 说明 |
| --- | --- | --- | --- |
| `attack` | `attack` | `AttackChannel` | 攻击 / 主操作 |
| `break_block` | `break_block` | `BreakBlockChannel` | 破坏方块 |
| `place_block` | `place_block` | `PlaceBlockChannel` | 放置方块 |
| `jump` / `glide` / `flight_toggle` / `interact` / `sprint` | 同名 | 同名 Channel | 已是语义命名 |

`tool` 通道与 `primary_tool` / `secondary_tool` 已删除。眩晕（`Stunned`）削减 move / jump / attack / break_block / place_block 的 `available`，但 `present` 不变，因此按钮只置灰、不消失、不位移；interact 不受眩晕影响。动作位布局随动作表变化（attack bit8、break_block bit9、place_block bit14），`INPUTCAPS` 字段 `present` / `available` 形状不变，只是位域内容变了。

`INTERACTION` 载荷新增 `target: u8`（0=none / 1=entity / 2=block），供绑定层在 context 预设下决定主操作解析成 attack 还是 break_block。

### InputBindings：槽位 → 语义动作

一个物理槽位有两种绑定：

- **直连**：槽位 → 一个语义动作（split 预设：attack / break_block / place_block 各一个按钮）。
- **上下文**：槽位 → 有序候选列表，取第一个 present 且 available 的动作；都不可用时取第一个 present 的并置灰（不位移）。context 主槽位候选 `[attack, break_block]`，target=block 时反转为 `[break_block, attack]`。

| 预设 | 触屏右下角 | 键鼠 / 手柄 |
| --- | --- | --- |
| 精简 Context（默认） | 主按钮（attack / break_block 上下文）、副按钮（place_block）、跳跃；Interact 仅在有可交互目标时出现 | 无按钮；左键主、右键副、中键 break，提交前按 target 重映射 |
| 分开 Split | attack、break_block、place_block、跳跃各一个按钮 | 三个动作各绑一个键，不做上下文重映射 |

槽位显隐规则：任一候选动作的通道 `present` 才显示；全无则隐藏；Interact 额外要求 `INTERACTION.enabled`。按钮文案取当前解析出的动作，目标变化时跟着变。`glide` / `flight` 仅在能力 present 时占位；sprint 不再出按钮，由摇杆推到边缘自动触发。

键鼠 / 手柄提示（`ActionHints`）由 `InputBindings.hint_text()` 从 InputMap 真实绑定生成（例：`[LMB] Attack  [RMB] Place  [Space] Jump`），触屏返回空串、整行隐藏。

### ActionCluster：触屏动作簇

整个簇是一个 `HudWidget`（`widget_id=action_cluster`、`tray=BOTTOM`、`align=END`、`priority=10`、`schemes=TOUCH`）。左手模式镜像到 `bottom_begin`、摇杆换到对侧。核心列表内优先保持主按钮，候选位置只有边界与已放按钮的边，按实际矩形拒绝相交。

- 尺寸由物理尺寸估算（主约 10 mm、副约 9 mm、跳约 9.5 mm）、用户倍率与平台倍率给出。空间不足先缩小，最小 44 设计单位；矮屏在避开上侧核心控件后可给核心按钮多一行。超出当前屏幕容纳能力时按核心角色顺序保留。
- 可选 Mod 固定项只占常规区域剩余空位，不推移核心按钮，不挤它们的尺寸；放不下时仍可在 Mod 面板使用。
- 预设换掉的角色清空动作、释放并隐藏，禁用但仍 present 的角色保留位置。簇的实际矩形也为 `bottom_center` 预留避让。
- `InputBindings.resolve_touch()` 把命中动作和 Rust 通道的 `mode` 一起交给 `ActionButton`。核心 `button` 保持原按下 / 抬手（支持既有持续玩法），`hold` 按住保持、取消释放，`toggle` 点按发一次脉冲，不锁输入、不自行翻转玩法状态。`CONTEXT` / `SPLIT` 是玩家选择的布局，不是动作触发模式。

### 客户端设置（落盘）

设置存于 `user://ui_settings.cfg`（`ConfigFile`，`[ui]`，版本 1）；旧文件没有 `user_scale` 时仍按 1.0 读。

| 设置 | 字段 | 取值 | 生效点 |
| --- | --- | --- | --- |
| UI 缩放 | `user_scale` | 0.8–1.3 | 用户倍率乘设备基础倍率；滑条不显示合成值 |
| 操作布局 | `action_layout` | CONTEXT / SPLIT | 槽位重新解析、角色显隐 |
| 按钮大小 | `button_scale` | 0.8–1.3 | 动作簇目标边长 |
| 按钮透明度 | `button_opacity` | 0.35–1.0 | ActionButton 空闲 alpha |
| 左手模式 | `left_handed` | bool | 动作簇 / 摇杆 / 视角区镜像 |
| 摇杆模式 | `joystick_mode` | FIXED / FLOATING | 固定摇杆或手指按下处浮起 |

暂停菜单只发信号；`UiRoot` 写 `UiState`、落盘并立即应用。`UiRoot.load_persisted_settings` 仅供测试和预览关闭读取。


### 快捷栏预留（本期不实现）

`bottom_center` 槽位 `reserve=(0,72)`：现在没有快捷栏元素也保留这条底部带，其它元素不会挤进去。动作簇总宽度受常驻上限约束，中间留给未来的快捷栏。期 4 再实现快捷栏本体。

## 交互意图抽象（设计，未实现）

一句话：把「鼠标悬停 / 长按 / 手柄焦点」这类设备差异收进方案层，元素只声明并响应意图 **hint / select / confirm / context**，不判断设备。本节是设计说明，**本轮不实现**；已落地的 `scheme` / `scheme_overrides` / `ButtonSpecs` 见本文对应章节。

### 问题

元素现在能声明「在哪些方案下可见」（`schemes` 位掩码）和「在不同方案下怎么摆」（`scheme_overrides`），但**交互仍绑定具体事件**：

- 桌面：鼠标悬停高亮、左键确认、右键上下文；
- 触屏：没有悬停，用按下 / 长按 / 抬手；
- 手柄：没有指针，用焦点移动 + 确认键。

如果每个元素自己判 `UiState.scheme`、自己监听 `InputEventMouse` / `InputEventScreenTouch`，就会出现 N 份设备分支，和「元素不判断设备」的边界冲突，mod 也没法复用交互元素。

### 意图模型

四个意图，语义与触发方式解耦：

| 意图 | 含义 | 桌面（KBM） | 触屏（TOUCH） | 手柄（GAMEPAD） |
| --- | --- | --- | --- | --- |
| `hint` | 用户「看向 / 指向」某元素，元素可展示可操作性 | 鼠标悬停 | 手指按下（落在元素上） | 焦点移入 |
| `select` | 明确选中目标（可以无副作用） | 左键按下 | 手指按下 | 焦点移入后确认前 |
| `confirm` | 执行主动作 | 左键释放 / Enter | 抬手（短按） | 确认键（A） |
| `context` | 执行次要 / 上下文动作 | 右键 | 长按 | 上下文键（X） |

触发方式是**方案层配置**，不是元素逻辑：长按多少毫秒、按下是否先发 `select`、抬手是否要求仍在元素内，都由方案表决定；元素只看到意图。

### 元素契约

元素只实现意图回调（伪代码，未落地）：`on_intent(intent, payload) -> bool`（返回 true 表示消费），或拆成 `_on_hint() / _on_select() / _on_confirm() / _on_context()`。约束：

- 回调里只改自身视觉、只发游戏语义请求（例如 `Input.action_press`）；
- 不读 `UiState.scheme`、不判断 `InputEvent` 子类、不写坐标；
- 不消费的意图返回 false，由路由层继续路由或丢弃。

### 与 scheme / scheme_overrides 的关系

| 层 | 管什么 | 索引 | 现状 |
| --- | --- | --- | --- |
| `scheme`（位掩码 1/2/4） | 当前输入方案、可见性（`schemes`） | 位与 | 已实现 |
| `scheme_overrides` | 同一元素在不同方案下的**放置**：tray / align / priority / min_size | scheme 值 | 已实现 |
| 意图路由（本节） | 同一元素在不同方案下**如何被触发** | scheme 值 | 未实现 |

边界：

- `scheme_overrides` 是布局维度，意图抽象是交互维度；`scheme_overrides` 不会让元素知道该监听什么事件。
- `platform`（DESKTOP / PHONE / TABLET）不参与意图映射：它只决定缩放、安全区与基础边距。平板接键盘时 platform 仍是 TABLET、scheme 变成 KBM，意图按 scheme 表走。
- 意图不新增输入链路：最终仍落到 InputMap 动作 / `look_delta` / Rust 命令，Rust 侧零改动。

### 迁移路径

1. **现状（绑定层已落地）**：`ActionButton` 是自绘 `Control`（由 `ActionCluster` 管理，不再单独注册），自己按 `InputEventScreenTouch.index` 处理触摸；`ActionButtonHost` + `InputBindings` 负责语义动作解析、上下文显隐与释放。这不是因为「原生 Button 不支持触摸」——4.7.2 上原生 Button 支持触摸与多指，自绘是为了释放时机、per-index 语义与动作簇契约一致。
2. **抽路由**：把触摸 / 鼠标 / 焦点统一翻译成意图，元素实现意图回调。`ActionButton` 是第一个消费者（触摸按下 = `select`，抬手 = `confirm`，长按 = `context`）。
3. **P3b 是 hint 的轻量版**：交互提示元素只声明「要一个提示」，文案由方案给——键鼠取 InputMap 第一个键鼠事件（键盘 `OS.get_keycode_string(physical_keycode)`，鼠标 `as_text()`），触屏显示 `Tap`。提示元素不判断设备。
4. **手柄**：接焦点导航后，`focus_entered` / `focus_exited` 映射 `hint` / `select`，`ui_accept` 映射 `confirm`。
5. **mod API**：意图路由稳定后再公开，避免 mod 绑死设备事件；当前 mod UI 的鼠标过滤仍走 Godot 原生 `mouse_filter`。

### 未解决问题

- 焦点导航与意图模型如何合流（Godot focus 自带 select 语义，是否复用）。
- 长按阈值、按下后滑动容差（算取消还是算 context）没有定值。
- 意图消费与冒泡：上层已消费的意图是否阻止下层；菜单打开时意图如何短路。
- 多点触控同时命中多个元素时的意图排序：P3 已实测「两指各按一个按钮互不影响、同一按钮第二根手指被忽略」，但意图层的多指优先级、真实多指乱序 / 丢帧仍未定义。
- 触屏按下即 `select` 时，是否先给 `hint`（避免视觉闪动）。
- 提示文案的来源与本地化（当前无 CJK 字体，文案只能英文）。

## 暂停与输入互斥

Esc / 手柄 `ui_cancel` / Android 系统返回共用 `UiRoot._handle_menu_back()`：先关 Mod 面板或只读差异，再从 Settings / Debug 回暂停主页，最后恢复游戏。触屏可点 `PauseButton` 进入，也保留 `open_pause_menu()` / `close_pause_menu()`。

暂停面板是一层遮罩和一块受视口安全区约束的面板（`PROCESS_MODE_ALWAYS`，最大宽 544 设计单位）。内容可用触屏、鼠标滚轮或随键盘 / 手柄焦点滚动；**继续或返回固定在滚动区外**。竖向拖过按钮会取消点按，滑条上的滚轮只滚动内容、不顺便改倍率。Settings / Debug 打开时焦点落在 Back，返回后回到相应入口。

暂停时 `UiState.menu_depth = 1`，不采集玩法输入；后端 `pause_bevy()` 让 runner 停 tick 并挂起输入暂存。相机释放捕获，触屏和核心 HUD 隐藏。恢复前清掉转场输入，避免把暂停期间的点击留给玩法；键鼠仍需点击窗口再捕获。

暂停主页还可进入 Mods（仅有有效声明时）；进入时恢复后端，因为 Mod 面板里的动作需要正常执行。暂停及 Mods 都不修改世界参数；Save & Return 由真实世界场景负责，Quit 仍无二次确认。


## 移动端入口（P6）

手机 / 平板没有 Esc、没有 F3、也没有物理键盘，所以「进菜单」「调设置」「开调试层」三件事在触屏方案上都需要屏幕内入口：

| 需求 | 入口 | 设计要点 |
| --- | --- | --- |
| 暂停 | `PauseButton`（TOP/END，仅 TOUCH） | 与 HUD 同属 HudWidget，复用槽位 / 安全区 / 缩放；按下调 `open_pause_menu()`。Android 返回键同时保留 |
| 设置 | 暂停菜单 Settings 区 | `TouchSlider` 让 `HSlider` 支持 `ScreenTouch` / `ScreenDrag`；原生 HSlider 只认鼠标事件，`emulate_mouse_from_touch=false` 时触摸不会合成鼠标，所以不修就拖不动（实测确认） |
| 调试层 | 暂停菜单 Debug 区（仅 debug 构建） | `OS.is_debug_build()` 为真才显示：调试层开关、强制 TOUCH / KBM。F3 仍是键鼠快捷入口，两者共用 `UiRoot.set_debug_overlay()` |

实现约束：

- `TouchSlider` 监听 `gui_input` 信号而不是覆写 `_gui_input`：内置控件的 C++ 输入处理不受 GDScript 覆写影响，信号方式能拿到触摸事件又不影响鼠标 / 键盘 / 手柄。
- 调试入口**只在 debug 构建显示**（`force_show_debug` 仅供测试 / 手工预览），release 包不暴露；调试层本身仍是只读浮层，不参与布局、不拦输入。
- 暂停按钮与 ActionButton 一样自绘并自己按 `event.index` 跟一根手指，按下即触发（不要求抬手）。
- 真机仍有未验证项：真实触摸事件分发、Android 返回手势 / 系统取消触摸、触屏滑条手感（见「待办与风险」）。

## 内置 HUD 元素

四个内置元素都在 `ui/widgets/`，由 `UiRoot.BUILTIN_WIDGET_PATHS` 逐个加载注册：

| 元素 | 槽位 | 尺寸 | 显示条件 / 数据源 |
| --- | --- | --- | --- |
| `Crosshair` | `tray=VIEWPORT_CENTER` | 24×24 | `input_look_changed` → `input_context.has_look()`；绘制中心锚定视口中心，单边刘海不改变瞄准方向 |
| `HealthBar` | 默认 `tray=BOTTOM, align=BEGIN, priority=20`；TOUCH 覆盖为 `TOP/BEGIN` | 260×30 | `listen_component(HEALTH)` + `controlled_entity_changed`；读 `current` / `max` 填 ProgressBar 与数值 Label |
| `ActionHints` | `tray=BOTTOM, align=BEGIN, priority=10`，`schemes=KBM|GAMEPAD` | 文本行 | 由 `ActionButtonHost` 创建；`InputBindings.hint_text()` 从 InputMap 生成键位提示，空串隐藏 |
| `ActionCluster` | `tray=BOTTOM, align=END, priority=10`，`schemes=TOUCH` | 动态 | 语义动作解析、互不重叠的按钮矩形、可选项溢出、避让登记 |
| `InteractPrompt` | `tray=BOTTOM, align=CENTER` | 180×40 | `listen_component(INTERACTION)`；`enabled` 且 `action != 0` 才显示；键位提示按方案生成（键鼠 `[E] Interact`（`OS.get_keycode_string(physical_keycode)`）/ 触屏 `Tap`） |
| `PauseButton` | `tray=TOP, align=END, priority=50`，`schemes=TOUCH` | 72×72 | 无数据源；自绘暂停图标，触摸 / 鼠标按下 → `open_pause_menu()`；键鼠方案不显示 |

共同约定：

- HUD 元素继承 `HudWidget`；只读元素 `mouse_filter = IGNORE`，PauseButton、触屏动作和 Mods 入口各自处理自己的命中。
- 全部信号驱动，不轮询；没有 client（纯 UI 预览 / headless 冒烟）时保持隐藏。
- 文案一律英文：`Interact`、`100 / 100`。原因是没有 CJK 字体资源，中文会显示方块（见风险）。

`InteractPrompt` 的键位提示已解决（P3b），**不改 Rust 动作表**：键鼠方案取 InputMap 的 `interact` 动作绑定的第一个键鼠事件——键盘事件用 `OS.get_keycode_string(physical_keycode)` 取干净键名（BevyInput 用 `physical_keycode` 注册动作，`InputEventKey.as_text()` 在 4.7 会返回 `E - Physical` 这类带后缀文本），鼠标按键用 `as_text()`——拼成 `[E] Interact`；触屏方案固定显示 `Tap`；取不到动作 / 事件时回落 `Interact`。

边界：提示固定绑定 `interact` 动作，**不按载荷里的 ActionId 反查动作名**（`INTERACTION` 载荷的 `action` 仍只用于 `action != 0` 的显示条件）；一个动作绑定多个键鼠事件时只取第一个，不做「E / Left Mouse」全量展示；触屏统一 `Tap`，不区分长按 / 点按；改键后提示跟随 InputMap（这是想要的行为）。

## 普通 Mod UI：`ui.json`（V1）

在 `mod.json` 同级放可选 `ui.json`，不新增清单字段。文件是 ≤ 64 KiB 的 UTF-8 普通文件（不跟随文件软链接），只从当前本机世界实际装配的目录包读取。建档使用显式选择，读档使用保存的包身份：已安装不代表启用。GDExtension 在后端 Started 后暴露 `{id, descriptor, actions}`，`BevyClient.mod_ui_snapshot()` 加上当局动作表和表现字段表；停止时清空。正在游玩时改文件不热加载。

结构见[示例包](../examples/mod-ui/jetpack_ui/README.md)：

| 字段 | 声明 | 宿主行为 |
| --- | --- | --- |
| `version` | 数字 `1` | 缺失或未知版本忽略整份侧车 |
| `status[]` | `{label, group, field, max}`；`max` 为正整数 | 同一 Mod `presentation` 的可见 CUSTOM 字段、当前受控实体的整数值。缺失显示 `—`，不当作 0 |
| `actions[]` | `{action, label?, mode?, state?}`；`state` 只用于 `toggle`，为 `{group, field}` | 动作必须由同一包声明且已实际注册，不能引用核心或其它 Mod 的动作。标签省略从动作名取；状态从该 Mod 的可见布尔字段读 |

每包每类读前 8 行，全局最多 24 个状态项和 48 个动作项；先按包 ID，包内按声明顺序。标签上限 48 字符。坏 JSON / 不支持的版本跳过整份声明，坏行逐条跳过并按包告警，不阻止其它行渲染或世界启动；`server_only` 字段不能引用。V1 不接收 Scene、脚本、物理按键、坐标、可写字段或新参数 schema。

### 谁决定、怎么触发

| 触发方式 | 普通 Mod 的宿主控件 |
| --- | --- |
| `button`（缺省） | 一次点按发送一次按下 + 释放边沿，不模拟连发 |
| `hold` | 按住期间保持，抬手 / 不可用 / 关闭 / 卸载时释放，不等长按阈值 |
| `toggle` | 一次点按发送一次切换请求；仅在同步的只读状态为 `true` 时高亮，不乐观地翻转 |

- **玩法侧**决定动作效果、`INPUTCAPS.present/available` 和真实开关状态。只声明 UI 不产生能力、数据或玩法；缺少状态时不猜测是否开启。`axis2d` 是核心移动通道，不是 Mod 动作按钮选项。
- **Godot 宿主**决定如何显示。宽裕时 HUD 预览最多两条状态，空间收紧降到一条或仅入口；再窄仍可从暂停主页打开。F4、手柄上方按钮（Xbox Y）或屏幕 Mods 入口打开安全区内的滚动面板，Back 固定。面板不暂停世界，只屏蔽物理玩法与旧触控；可用触碰、鼠标或聚焦后用 Enter / 手柄确认触发同一个控件。手柄下方按钮确认、右方按钮返回。
- **玩家**选择 Context / Split，或将一个动作固定到当局触屏 HUD；只在核心控件排完还有空间时出现，超出仍在面板中，不改玩法语义。实体键位沿用 InputMap，首版没有新增局内改键页。世界切换移除状态、动作、固定项和已按住的虚拟输入。

### 可信客户端场景入口

`UiRoot.register_external(scene, meta)` 仍可供可信客户端内置场景使用，**普通包不经过此入口**。根节点须为 `HudWidget`，注册表拒绝重复 id 以及任一 scheme 最小尺寸超过 640×480 的控件。`meta` 可覆盖 `id / tray / align / priority / schemes / compact_level / mouse_filter / scheme_overrides`；这是布局接口，不是沙箱。


## 调试层（F3）

`ui/debug/hud_debug_overlay.gd` 是只读浮层，由 UiRoot 创建并 `setup(self)`，F3 切换显隐，可见时每 0.25s 刷新一次：

| 行 | 内容 |
| --- | --- |
| 状态 | `scheme` / `compact_level` / `ui_scale` |
| 尺寸 | 逻辑宽高与窗口实际尺寸 |
| 安全区 | `safe_insets` 四边 |
| 菜单 | `menu_open` / `backend_paused` |
| 输入能力 | `present`、`available`、`look` |
| HUD | 已注册元素数 + 每个可见元素的全局矩形；两两相交时打 `WARN overlap` |

它 `PRESET_FULL_RECT` + `MOUSE_FILTER_IGNORE`，不参与布局也不拦输入。人工调断点 / 安全区 / 槽位时靠它核对“元素没越界、没互相压住”。

## 测试矩阵

自动化（headless，无编辑器）：

| 脚本 | 覆盖 |
| --- | --- |
| `tools/ui_check.sh` | 使用独立用户数据目录，生成类名与扩展列表缓存并跑下列默认检查；`--mod-ui`、`--gameplay` 或 `--world` 可分别追加对应集成探针（需先构建扩展） |
| `test/ui_smoke_test.gd` / `test/ui_layout_test.gd` | UI 装配、HUD、方案切换；844×390 / 1280×800 / 1920×1080 的槽位 footprint、换行、reserve 和 inset |
| `test/input_bindings_test.gd` | Context / Split 解析、按通道模式触发、不留旧按钮、实际触摸矩形互不相交、超宽矮视口 / 镜像 / 固定项不挤占核心 |
| `test/ui_settings_test.gd` | 六项设置恢复、窄屏最大缩放下 Back 可达、触摸滚动不误触、焦点导航、浮动摇杆触点与底座分离 |
| `test/virtual_gameplay_input_test.gd` | 键鼠与虚拟来源独立、短按边沿、长按释放、按下后转场的清理、开关的一次触发 |
| [mod_ui_test.gd](../../godot-project/test/mod_ui_test.gd) | Mod 声明 / 状态、输入、窄屏与安全区；经 Godot 视口同时触发摇杆、视角拖动和固定的 Mod Hold，逐指取消不串扰；按住时卸载 Mod 只释放一次，迟到的抬手不重放 |
| `test/world_launcher_check.gd` | 建档 / 读档入口、参数 schema、列表及错误处理（不启动后端） |
| `test/mod_ui_world_probe.gd`（`--mod-ui`） | 真实 Bevy 本机建档 / 读档与 BevyClient → UiRoot：仅选中包的声明显示，停止清空，坏 UI 不拦读档 |
| [ui_gameplay_probe.gd](../../godot-project/test/ui_gameplay_probe.gd)（`--gameplay`） | 启动真实玩法场景，等待 Bevy 下发动作能力；触摸 Pause / Resume 与键盘 Esc 都等待 Bevy 确认。验证暂停时清空按住的摇杆、恢复后只有新触点生效，以及触屏与键鼠的相机捕获策略 |

在仓库根目录运行（Godot 4.7.2 不在 PATH 时，用 `GODOT_BIN` 指向可执行文件）：

```bash
bash ./build.sh                   # 首次运行或扩展变更后构建 GDExtension
bash tools/ui_check.sh --gameplay # 默认 UI 回归 + 真实玩法场景
bash tools/ui_check.sh --mod-ui   # 默认 UI 回归 + 真实存档 Mod UI 生命周期
```

桌面手测：在 Godot 编辑器打开 [gameplay_test.tscn](../../godot-project/test/gameplay_test.tscn)，按 F6。先用 WASD 和鼠标确认移动 / 视角，再用 Esc 暂停；可在 Debug → Force TOUCH 切换到触屏 HUD，点 Resume 预览布局。桌面不是多指输入验收环境。

布局验收口径：分别检查 HUD 实际点击区域与分配空间；不对称安全区不得移动准星；Pause 与 Mod 面板在最大缩放下仍可返回。headless 注入触摸事件验证的是 Godot 内的路由，不能代替 Android 的 DPI、安全区、系统手势与返回验证。

人工矩阵（Android 使用 debug APK 进入本地世界）：

| 环境 | 期望 |
| --- | --- |
| 1280×720 / 1920×1080 键鼠 | 断点正常，HUD 贴边不越界，键位提示可见、动作簇不可见 |
| 手机横屏（逻辑宽 ~900） | compact_level=1，触屏动作簇右下、摇杆左下、暂停右上、准星居中 |
| 平板（逻辑宽 ~1280，触屏） | 断点 0，动作簇离边缘更远、按钮略大 |
| Android 刘海 / 手势条 | 打开 Pause → Debug → Debug Overlay，恢复游戏后检查 HUD 不压刘海和手势条，且暂停 / 返回可用（**未真机验证**） |
| Android 真机多指 | 按住摇杆、拖动视角并按住一个可用动作按钮；松一指不影响其余两指。再试三指按住时由系统打断（如拉出通知栏），回到游戏后不继续移动、转向或执行旧动作，新触点仍有效（**未真机验证**） |
| 左手模式 / 浮动摇杆 / 按钮大小 / 透明度 | 切换后立即生效，重启保持（**手感未真机验证**） |

## 不做什么

- 不做布局求解器 / flex / 约束求解；HudSlot + 槽位就是全部布局能力。
- 不做 desktop 与 mobile 两套 UI 树。
- 不在 Rust 侧区分触屏输入源；触屏只是语义动作的另一个来源。
- 不在 HudWidget 子类里写坐标、分辨率判断、安全区计算。
- 不做 UI 动画、转场、UI 音效系统。
- 不做 CJK 字体与本地化（UI 文案一律英文）。
- 不实现交互意图路由：hint / select / confirm / context 仍只是设计。
- 期 4 快捷栏、期 5 拖动自定义布局不在本轮；只保留 `bottom_center` 的 72 预留带。
- 不在 release 构建暴露调试入口。

## 待办与风险

| 项 | 影响 | 处理 |
| --- | --- | --- |
| 无 CJK 字体资源 | 中文文案显示方块，UI 只能用英文 | 引入字体并挂 Theme 后再本地化；未做 |
| 真机安全区 / DPI 未验证 | headless 的 `safe_insets` / `screen_get_dpi` 是 stub，物理尺寸用回退 160 dpi | 真机回归；`physical_units` 已有下限与回退 |
| 真机触摸 / 多指未验证 | 摇杆、动作簇、暂停按钮、浮动摇杆只在 headless 用构造事件断言 | 真机回归 |
| 动作簇尺寸 / 排布手感未调 | 毫米估算、触控区域和间距仍需不同尺寸手机与平板验证 | 真机调参 |
| 同槽位隐藏元素会重排 | 隐藏子元素不占位，同槽位其余元素会前移（跨槽位不受影响） | 若产品要求严格不位移，可改为「隐藏也占位」；当前按「跨槽位不变」验收 |
| 单元素超尺寸被夹 | Godot 的 `size` 会被最小尺寸钳住，只能夹分配 footprint | `debug_warnings` 记录；跨槽位不受影响 |
| 破坏 / 放置已接最小闭环 | `gameplay::block_edit` 消费 `ResolvedInput` 的 break/place 边沿，每 tick 写 `InteractionHint.target`；CONTEXT 预设下主按钮已能按 target 切 Break | 真机验证按钮显隐 / 置灰与手感；粗 LOD 不跟随编辑（见 [[11-当前状态与风险]]） |
| 移动端 renderer 未定 | 仍是 Forward Plus | 与 UI 解耦，待性能测试 |
| Mod UI V1 仅本机目录包和公开同步字段 | 无联机远程分发，也不生成玩法能力或自动化安装卸载工具 | 独立于世界参数和 Mod 校验；普通包不加载客户端代码 |
| 手柄 | Mod 面板支持 Y 入口与手柄菜单导航；局内 HUD 没有完整焦点链和手柄图标 | 真机 / 实体手柄复测 |
| 暂停菜单 Quit 无确认 | 误触直接退出 | 后续 |
| 方案状态是单值覆盖 | 多设备同时输入仍是最近事件获胜（P5 已防抖） | 后续 |

## 维护约定

- 架构变化时改对应笔记，并在 [[11-当前状态与风险]] 更新状态表。
- 新增语义动作时同步改：`game-core/src/input/actions.rs` 的 `ACTION_TABLE` → `capability.rs` 的通道 / 能力组件 → `InputBindings` 的槽位配置 / 文案；不再单独维护 ButtonSpecs。
- 改 `scheme` / `platform` / `compact_level` / `action_layout` 的语义时，同步改「三量分离」「输入绑定层与动作簇」与测试矩阵。
- 调 HudSlot 布局规则时，必须同步跑 `ui_layout_test.gd`（多视口）。
