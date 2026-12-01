class_name UiRoot
extends CanvasLayer
## UI 根：9 个 HudSlot 区域层 + 安全区 + 缩放 + 输入方案 + 避让层 + 菜单/暂停 + F3 调试层。
##
## 布局树（全部代码构建，场景文件只挂脚本）：
##   UiTree(Control, IGNORE)
##   └ SafeArea(MarginContainer)          ← 安全区 / 边距只在这里加
##      └ 9 × HudSlot（铺满 SafeArea、互相叠放、各自负责一个边缘）
##         top_begin / top_center / top_end
##         mid_begin / mid_center / mid_end
##         bottom_begin / bottom_center / bottom_end
##
## 槽位最小尺寸只取 reserve（占位），不取子元素之和：任何数量的元素都不会
## 把布局撑出屏幕，元素增减不会推动其它槽位。准星另挂在视口中心，不受安全区影响。
## 触控区域（摇杆 / 动作簇 / 视角区）通过 update_touch_region() 登记矩形，
## 区域层据此给对应槽位设置 inset（避让层），HUD 元素不再盖住摇杆或按钮。

signal scheme_changed(scheme: int)
signal compact_changed(level: int)
signal menu_changed(open: bool)

const BASE_WIDTH := 1920.0
const BASE_HEIGHT := 1080.0
## 逻辑宽度断点（设计单位）。
const COMPACT_WIDTH := 1000.0
const TIGHT_WIDTH := 760.0
const EDGE_PAD := 24.0
const TOUCH_PAD := 16.0
## 移动端目标逻辑宽度：手机 / 平板。
const PHONE_TARGET_WIDTH := 900.0
const TABLET_TARGET_WIDTH := 1280.0
const TABLET_MIN_INCHES := 7.0
## 平板触屏：动作簇 / 底部槽位离屏幕边缘更远（设计单位）。
const TABLET_EXTRA_EDGE := 16.0

const BUILTIN_WIDGET_PATHS: Array[String] = [
	"res://ui/widgets/crosshair.tscn",
	"res://ui/widgets/health_bar.tscn",
	"res://ui/widgets/interact_prompt.tscn",
	"res://ui/widgets/pause_button.tscn",
]
const TOUCH_CONTROLS_SCENE := "res://ui/touch/touch_controls.tscn"
const PAUSE_MENU_SCENE := "res://ui/screens/pause_menu.tscn"
const READONLY_DIFF_PANEL_SCRIPT := preload("res://ui/screens/readonly_diff_panel.gd")
const DEBUG_OVERLAY_SCRIPT := preload("res://ui/debug/hud_debug_overlay.gd")

@export var manager_path: NodePath = ^"../BevyAppManager"
@export var auto_detect_scheme: bool = true
@export var enable_touch_controls: bool = true
@export var enable_pause_menu: bool = true
## 仅测试用：在桌面 headless 下强制走移动端缩放公式（验证 900/1280 逻辑宽）。
@export var debug_force_mobile: bool = false
## 仅测试用：关掉 user://ui_settings.cfg 的读取（冒烟测试可复现默认值）。
@export var load_persisted_settings: bool = true
## 混合设备防抖：输入事件驱动的方案切换最小间隔（秒）。0 = 关闭冷却。
@export var scheme_switch_cooldown: float = 0.5
## 手柄摇杆漂移阈值：轴值绝对值低于它不算「用了手柄」。
@export var joypad_motion_threshold: float = 0.35
## 鼠标微动阈值（逻辑像素）：低于它的 MouseMotion 不算「用了键鼠」。
@export var mouse_motion_threshold: float = 2.0

## 当前 BevyClient（可能为 null：纯 UI 预览 / 后端未启动）。
var client: Node = null
var registry := HudRegistry.new()
var action_host: ActionButtonHost = null
var mod_ui: ModUiHost
var pause_menu: Control = null
var readonly_diff_panel: Control = null
var touch_controls: Control = null
var debug_overlay: Control = null

var _root: Control = null
var _safe: MarginContainer = null
var _slots: Dictionary[String, Control] = {}
## 触控区域 → 槽位 inset 的登记表（摇杆 / 动作簇 / 视角区共用）。
var _touch_regions := TouchRegionRegistry.new()
var _manager: Node = null
var _base_factor := 1.0
var _applying_scale := false
var _metrics_pending := false
var _debug_visible := false
var _debug_t := 0.0
var _initialized := false
var _press_echo_guard := false
## 上一次真正发生方案切换的时刻（毫秒，Time.get_ticks_msec）。
var _last_scheme_switch_ms: int = 0


func _ready() -> void:
	layer = 10
	process_mode = Node.PROCESS_MODE_ALWAYS
	_initialized = false
	if load_persisted_settings:
		UiState.load_settings()

	_resolve_client()
	_build_layout()
	_detect_initial_scheme()
	_apply_scale()
	_update_safe_area()
	_instantiate_optional()
	_connect_readonly_diff()
	_register_builtin_widgets()
	_setup_action_buttons()
	_setup_mod_ui()
	_connect_viewport()
	_sync_play_overlay()
	_initialized = true
	_schedule_metrics()


func _process(delta: float) -> void:
	# 这里只负责按 0.25s 节流 F3 调试层刷新；
	# 尺寸变化后「延迟一帧再读视口」的逻辑在 _schedule_metrics() / _refresh_metrics()。
	if not _initialized:
		return
	if debug_overlay == null or not _debug_visible:
		return
	_debug_t += delta
	if _debug_t < 0.25:
		return
	_debug_t = 0.0
	debug_overlay.refresh()


# ───────────────────────── 布局 ─────────────────────────

func _build_layout() -> void:
	_root = Control.new()
	_root.name = "UiTree"
	_root.set_anchors_and_offsets_preset(Control.PRESET_FULL_RECT)
	_root.mouse_filter = Control.MOUSE_FILTER_IGNORE
	_root.theme = _build_theme()
	add_child(_root)

	_safe = MarginContainer.new()
	_safe.name = "SafeArea"
	_safe.set_anchors_and_offsets_preset(Control.PRESET_FULL_RECT)
	_safe.mouse_filter = Control.MOUSE_FILTER_IGNORE
	_root.add_child(_safe)

	# 9 个区域层铺满 SafeArea、互相叠放；每个槽位只对自己的边缘负责。
	_slots.clear()
	var built := HudSlot.build_standard(_safe)
	for key: String in built:
		var slot: Variant = built[key]
		if slot is Control:
			_slots[key] = slot as Control
	var aim := CenterContainer.new()
	aim.name = "AimCenter"
	aim.mouse_filter = Control.MOUSE_FILTER_IGNORE
	_root.add_child(aim)
	aim.set_anchors_and_offsets_preset(Control.PRESET_FULL_RECT)
	var registry_slots := _slots.duplicate()
	registry_slots["aim_center"] = aim
	registry.setup(self, registry_slots)


func _build_theme() -> Theme:
	var theme := Theme.new()
	theme.default_font_size = 22
	theme.set_color("font_color", "Label", Color(1.0, 1.0, 1.0))
	theme.set_color("font_outline_color", "Label", Color(0.0, 0.0, 0.0, 0.9))
	theme.set_constant("outline_size", "Label", 4)
	return theme


# ───────────────────────── 避让层 ─────────────────────────

## 触控区域登记 / 更新占用矩形，reverses 形如 {"bottom_begin": Vector4(...)}。
## HUD 只想让开某些槽位时用 reserves；只登记不避让就传空字典（例如视角区）。
func register_touch_region(name: StringName, rect: Rect2, reserves: Dictionary = {}) -> void:
	_touch_regions.register(name, rect, reserves)
	_apply_slot_insets()


func update_touch_region(name: StringName, rect: Rect2, reserves: Dictionary = {}) -> void:
	_touch_regions.update(name, rect, reserves)
	_apply_slot_insets()


func release_touch_region(name: StringName) -> void:
	_touch_regions.release(name)
	_apply_slot_insets()


func touch_regions() -> Dictionary:
	return _touch_regions.regions()


## 把登记表里的 inset 落到 9 个槽位上；平板触屏额外把底部槽位往里收一点。
func _apply_slot_insets() -> void:
	var insets: Dictionary = _touch_regions.slot_insets()
	for key: String in _slots:
		var value := Vector4.ZERO
		var raw: Variant = insets.get(key, null)
		if raw is Vector4:
			value = raw
		if UiState.platform == UiState.Platform.TABLET:
			if key.begins_with("bottom_"):
				value.w = maxf(value.w, TABLET_EXTRA_EDGE)
				if key == "bottom_end":
					value.z = maxf(value.z, TABLET_EXTRA_EDGE)
				elif key == "bottom_begin":
					value.x = maxf(value.x, TABLET_EXTRA_EDGE)
		var slot := _slots[key] as HudSlot
		if slot != null:
			slot.set_inset(value)


# ───────────────────────── 可选子场景 ─────────────────────────

func _instantiate_optional() -> void:
	if enable_touch_controls:
		touch_controls = _load_scene_instance(TOUCH_CONTROLS_SCENE) as Control
		if touch_controls != null:
			touch_controls.name = "TouchControls"
			_root.add_child(touch_controls)
			# 触屏控件位于 HUD 之下，避免盖住血条 / 提示。
			_root.move_child(touch_controls, 0)
			touch_controls.visible = UiState.has_scheme(UiState.Scheme.TOUCH)

	if enable_pause_menu:
		pause_menu = _load_scene_instance(PAUSE_MENU_SCENE) as Control
		if pause_menu != null:
			pause_menu.name = "PauseMenu"
			_root.add_child(pause_menu)
			pause_menu.visible = false
			if pause_menu.has_signal("resume_requested"):
				pause_menu.resume_requested.connect(close_pause_menu)
			if pause_menu.has_signal("ui_scale_changed"):
				pause_menu.ui_scale_changed.connect(_on_ui_scale_changed)
			if pause_menu.has_signal("debug_overlay_requested"):
				pause_menu.debug_overlay_requested.connect(_on_debug_overlay_requested)
			if pause_menu.has_signal("debug_scheme_requested"):
				pause_menu.debug_scheme_requested.connect(_on_debug_scheme_requested)
			if pause_menu.has_signal("reload_object_tables_requested"):
				pause_menu.reload_object_tables_requested.connect(_on_reload_object_tables_requested)
			_connect_pause_settings()

	readonly_diff_panel = READONLY_DIFF_PANEL_SCRIPT.new() as Control
	readonly_diff_panel.name = "ReadOnlyDiffPanel"
	_root.add_child(readonly_diff_panel)
	readonly_diff_panel.set_anchors_and_offsets_preset(Control.PRESET_FULL_RECT)
	readonly_diff_panel.visible = false
	if readonly_diff_panel.has_signal("continue_requested"):
		readonly_diff_panel.continue_requested.connect(_on_readonly_continue)
	if readonly_diff_panel.has_signal("close_requested"):
		readonly_diff_panel.close_requested.connect(close_readonly_diff)

	debug_overlay = DEBUG_OVERLAY_SCRIPT.new()
	debug_overlay.name = "HudDebugOverlay"
	_root.add_child(debug_overlay)
	debug_overlay.setup(self)
	debug_overlay.visible = false


## 期 3 设置区信号 → UiState + 落盘 + 立即生效。
func _connect_pause_settings() -> void:
	if pause_menu.has_signal("action_layout_changed"):
		pause_menu.action_layout_changed.connect(_on_action_layout_changed)
	if pause_menu.has_signal("button_scale_changed"):
		pause_menu.button_scale_changed.connect(_on_button_scale_changed)
	if pause_menu.has_signal("button_opacity_changed"):
		pause_menu.button_opacity_changed.connect(_on_button_opacity_changed)
	if pause_menu.has_signal("left_handed_changed"):
		pause_menu.left_handed_changed.connect(_on_left_handed_changed)
	if pause_menu.has_signal("joystick_mode_changed"):
		pause_menu.joystick_mode_changed.connect(_on_joystick_mode_changed)


func _load_scene_instance(path: String) -> Node:
	if not ResourceLoader.exists(path):
		return null
	var resource := load(path)
	if not (resource is PackedScene):
		push_warning("[UiRoot] 无法加载场景：%s" % path)
		return null
	return (resource as PackedScene).instantiate()


## 只读打开的差异结果由 BevyClient 轮询后发出；UiRoot 只负责展示。
func _connect_readonly_diff() -> void:
	if client == null or not client.has_signal("world_load_diff_ready"):
		return
	if not client.world_load_diff_ready.is_connected(_on_world_load_diff_ready):
		client.world_load_diff_ready.connect(_on_world_load_diff_ready)


func _on_world_load_diff_ready(diff: Dictionary) -> void:
	open_readonly_diff(diff)


## 动作按钮宿主：绑定层把语义动作解析成触屏动作簇 + 键鼠/手柄键位提示。
func _setup_action_buttons() -> void:
	if not enable_touch_controls:
		return
	action_host = ActionButtonHost.new()
	action_host.name = "ActionButtonHost"
	add_child(action_host)
	action_host.setup(self, registry)
	# UiRoot._ready 可能早于 BevyClient.bind：客户端能力位变化时补一次刷新。
	if client != null and client.has_signal("input_capabilities_changed"):
		if not client.input_capabilities_changed.is_connected(_on_input_capabilities_changed):
			client.input_capabilities_changed.connect(_on_input_capabilities_changed)


func _setup_mod_ui() -> void:
	if client == null or not client.has_signal("mod_ui_changed") or not client.has_method("mod_ui_snapshot"):
		return
	mod_ui = ModUiHost.new()
	mod_ui.name = "ModUiHost"
	add_child(mod_ui)
	mod_ui.open_changed.connect(_on_mod_drawer_changed)
	if pause_menu != null:
		mod_ui.availability_changed.connect(pause_menu.set_mods_available)
		pause_menu.mods_requested.connect(_open_mods_from_pause)
	mod_ui.setup(self, _root, registry, action_host, _slots["top_end"] as HudSlot, client)


func _open_mods_from_pause() -> void:
	if mod_ui.has_entries() and UiState.is_menu_open():
		close_pause_menu()
		mod_ui.open()


func _on_mod_drawer_changed(open: bool) -> void:
	if open and action_host != null:
		action_host.release_all()
	_sync_play_overlay()


func _on_input_capabilities_changed(_present: int, _available: int) -> void:
	if action_host != null:
		action_host.refresh()


func _register_builtin_widgets() -> void:
	for path in BUILTIN_WIDGET_PATHS:
		var instance := _load_scene_instance(path)
		if instance == null:
			continue
		if not (instance is HudWidget):
			push_warning("[UiRoot] HUD 场景根节点不是 HudWidget：%s" % path)
			instance.queue_free()
			continue
		if not registry.register(instance as HudWidget):
			instance.queue_free()


# ───────────────────────── 缩放 / 安全区 / 断点 ─────────────────────────

func _resolve_client() -> void:
	client = get_tree().get_first_node_in_group("bevy_client")
	if client != null:
		return
	var node := get_parent()
	while node != null:
		if node.has_signal("input_capabilities_changed") and node.has_method("listen_component"):
			client = node
			return
		node = node.get_parent()


func _detect_initial_scheme() -> void:
	if OS.has_feature("mobile") or DisplayServer.is_touchscreen_available():
		UiState.set_scheme(UiState.Scheme.TOUCH)
	else:
		UiState.set_scheme(UiState.Scheme.KBM)


## 设备类别只看静态特征（是否移动端 / 屏幕对角线），不看输入事件。
## debug_force_mobile 视为 PHONE：它模拟的是手机缩放公式。
func _update_platform() -> void:
	if debug_force_mobile:
		UiState.platform = UiState.Platform.PHONE
	elif not _is_mobile():
		UiState.platform = UiState.Platform.DESKTOP
	elif is_equal_approx(_mobile_target_width(), TABLET_TARGET_WIDTH):
		UiState.platform = UiState.Platform.TABLET
	else:
		UiState.platform = UiState.Platform.PHONE


func _apply_scale() -> void:
	_update_platform()
	_base_factor = _compute_base_scale()
	var factor := _base_factor * UiState.user_scale
	factor = clampf(factor, 0.5, 8.0)
	var win := get_window()
	if win == null:
		return
	if is_equal_approx(win.content_scale_factor, factor):
		UiState.ui_scale = factor
		return
	_applying_scale = true
	win.content_scale_factor = factor
	UiState.ui_scale = factor
	_applying_scale = false
	# 物理尺寸（按钮 / 摇杆）随 content_scale_factor 变化，重算一次。
	if _initialized:
		_apply_ui_settings()


func _is_mobile() -> bool:
	return debug_force_mobile or OS.has_feature("mobile")


func _compute_base_scale() -> float:
	if not _is_mobile():
		return 1.0
	var win := Vector2(get_window().size)
	if win.x <= 0.0 or win.y <= 0.0:
		win = Vector2(BASE_WIDTH, BASE_HEIGHT)
	var stretch := minf(win.x / BASE_WIDTH, win.y / BASE_HEIGHT)
	if stretch <= 0.0:
		stretch = 1.0
	var target := _mobile_target_width()
	return clampf(win.x / (target * stretch), 1.0, 8.0)


func _mobile_target_width() -> float:
	var screen := Vector2(DisplayServer.screen_get_size())
	var dpi := float(DisplayServer.screen_get_dpi())
	if screen.x > 0.0 and screen.y > 0.0 and dpi > 0.0:
		var inches := screen.length() / dpi
		if inches >= TABLET_MIN_INCHES:
			return TABLET_TARGET_WIDTH
	return PHONE_TARGET_WIDTH


func _display_safe_insets() -> Vector4:
	if not _is_mobile():
		return Vector4.ZERO
	var win_size := Vector2(DisplayServer.window_get_size())
	if win_size.x <= 0.0 or win_size.y <= 0.0:
		win_size = Vector2(get_window().size)
	var safe := Rect2(DisplayServer.get_display_safe_area()).intersection(Rect2(Vector2.ZERO, win_size))
	# 后端没有有效安全区时（例如 headless），按无内缩处理。
	if not safe.has_area():
		return Vector4.ZERO
	var units_per_px := get_viewport().get_visible_rect().size / win_size
	var begin := safe.position * units_per_px
	var end := (win_size - safe.end) * units_per_px
	return Vector4(begin.x, begin.y, end.x, end.y)


func _update_safe_area() -> void:
	var insets := _display_safe_insets()
	UiState.safe_insets = insets
	if pause_menu != null:
		pause_menu.set_safe_insets(insets)
	if mod_ui != null:
		mod_ui.refresh_insets()
	if _safe == null:
		return
	# 边距看平台不看方案：平板接键盘时界面不该因为 scheme 抖动而跳变。
	var pad := TOUCH_PAD if UiState.platform != UiState.Platform.DESKTOP else EDGE_PAD
	_safe.add_theme_constant_override("margin_left", int(round(pad + insets.x)))
	_safe.add_theme_constant_override("margin_top", int(round(pad + insets.y)))
	_safe.add_theme_constant_override("margin_right", int(round(pad + insets.z)))
	_safe.add_theme_constant_override("margin_bottom", int(round(pad + insets.w)))
	# 平板 / 安全区变化会影响底部槽位 inset；区域层再对齐一次。
	_apply_slot_insets()
	# 触屏控件在 SafeArea 之外，安全区更新后要重新排一次（移动端 insets 延迟一帧才准）。
	if touch_controls != null and touch_controls.has_method("refresh_layout"):
		touch_controls.refresh_layout()


func _connect_viewport() -> void:
	var viewport := get_viewport()
	if viewport != null and not viewport.size_changed.is_connected(_on_viewport_size_changed):
		viewport.size_changed.connect(_on_viewport_size_changed)


func _on_viewport_size_changed() -> void:
	if _applying_scale:
		return
	_apply_scale()
	_schedule_metrics()


func _schedule_metrics() -> void:
	if _metrics_pending or not is_inside_tree():
		return
	_metrics_pending = true
	await get_tree().process_frame
	_metrics_pending = false
	_refresh_metrics()


func _refresh_metrics() -> void:
	var viewport := get_viewport()
	if viewport == null:
		return
	var size := viewport.get_visible_rect().size
	if size.x < 1.0 or size.y < 1.0:
		size = Vector2(BASE_WIDTH, BASE_HEIGHT)
	UiState.logical_width = size.x
	UiState.logical_height = size.y

	var level := 0
	if size.x < TIGHT_WIDTH:
		level = 2
	elif size.x < COMPACT_WIDTH:
		level = 1
	if level != UiState.compact_level:
		UiState.compact_level = level
		registry.refresh_compact(level)
		compact_changed.emit(level)
	# 高度、旋转或缩放都可能改变内缩，即使逻辑宽度不变。
	_update_safe_area()


# ───────────────────────── 输入方案 ─────────────────────────

func _input(event: InputEvent) -> void:
	if not auto_detect_scheme:
		return
	var next := 0
	if event is InputEventScreenTouch or event is InputEventScreenDrag:
		next = UiState.Scheme.TOUCH
	elif event is InputEventJoypadButton:
		next = UiState.Scheme.GAMEPAD
	elif event is InputEventJoypadMotion:
		# 摇杆漂移不该把方案抢成 GAMEPAD：超过阈值才算「真的在用手柄」。
		if absf((event as InputEventJoypadMotion).axis_value) < joypad_motion_threshold:
			return
		next = UiState.Scheme.GAMEPAD
	elif event is InputEventKey or event is InputEventMouseButton:
		next = UiState.Scheme.KBM
	elif event is InputEventMouseMotion:
		var motion := event as InputEventMouseMotion
		if motion.device == InputEvent.DEVICE_ID_EMULATION:
			return
		# 手在触控板上微动一下不该把触屏 / 手柄方案抢走。
		if motion.relative.length() < mouse_motion_threshold:
			return
		next = UiState.Scheme.KBM
	if next != 0:
		_set_scheme(next, true)


## 写方案。from_input = true 时受切换冷却约束（混合设备防抖）；
## 程序化设置（测试 / 外部 API）不受冷却限制。
func _set_scheme(next: int, from_input: bool = false) -> void:
	if from_input and scheme_switch_cooldown > 0.0:
		var now := Time.get_ticks_msec()
		if now - _last_scheme_switch_ms < int(scheme_switch_cooldown * 1000.0):
			return
	if not UiState.set_scheme(next):
		return
	_last_scheme_switch_ms = Time.get_ticks_msec()
	_apply_scale()
	_update_safe_area()
	registry.refresh_scheme(next)
	scheme_changed.emit(next)
	_sync_play_overlay()
	_schedule_metrics()


# ───────────────────────── 菜单 / 暂停 ─────────────────────────

func _unhandled_input(event: InputEvent) -> void:
	if event.is_action_pressed("ui_cancel"):
		get_viewport().set_input_as_handled()
		_handle_menu_back()
		return
	if mod_ui != null and _is_mods_shortcut(event) and mod_ui.toggle():
		get_viewport().set_input_as_handled()
		return
	if event is InputEventKey:
		var key_event := event as InputEventKey
		if key_event.pressed and not key_event.echo and key_event.physical_keycode == KEY_F3:
			_toggle_debug_overlay()
			get_viewport().set_input_as_handled()


func _is_mods_shortcut(event: InputEvent) -> bool:
	if not event.is_pressed() or event.is_echo():
		return false
	if event is InputEventKey:
		return event.physical_keycode == KEY_F4 or (event.physical_keycode == 0 and event.keycode == KEY_F4)
	return event is InputEventJoypadButton and event.button_index == JOY_BUTTON_Y


func _notification(what: int) -> void:
	if what == NOTIFICATION_WM_GO_BACK_REQUEST:
		_handle_menu_back()


## Esc / 手柄取消 / Android 返回共用同一层级，先返回上页再恢复游戏。
func _handle_menu_back() -> void:
	if mod_ui != null and mod_ui.is_open():
		mod_ui.close()
		return
	if readonly_diff_panel != null and readonly_diff_panel.visible:
		close_readonly_diff()
	elif not UiState.is_menu_open():
		open_pause_menu()
	elif pause_menu == null or not pause_menu.handle_back():
		close_pause_menu()


func open_pause_menu() -> void:
	if UiState.is_menu_open():
		return
	UiState.set_menu_open(true)
	if mod_ui != null:
		mod_ui.close()
	_discard_gameplay_input()
	if readonly_diff_panel != null:
		readonly_diff_panel.visible = false
	if not UiState.has_scheme(UiState.Scheme.TOUCH):
		Input.mouse_mode = Input.MOUSE_MODE_VISIBLE
	_set_backend_paused(true)
	registry.refresh_menu()
	if pause_menu != null:
		pause_menu.visible = true
		if pause_menu.has_method("set_debug_overlay_state"):
			pause_menu.set_debug_overlay_state(_debug_visible)
		if pause_menu.has_method("open"):
			pause_menu.open()
	menu_changed.emit(true)
	_sync_play_overlay()


func close_pause_menu() -> void:
	if not UiState.is_menu_open():
		return
	UiState.set_menu_open(false)
	_discard_gameplay_input()
	if readonly_diff_panel != null:
		readonly_diff_panel.visible = false
	if pause_menu != null:
		if pause_menu.has_method("close"):
			pause_menu.close()
		pause_menu.visible = false
	_set_backend_paused(false)
	registry.refresh_menu()
	menu_changed.emit(false)
	_sync_play_overlay()


# 进出菜单可能发生在同一渲染帧，不能只依赖 BevyClient 的逐帧检查。
func _discard_gameplay_input() -> void:
	if not is_instance_valid(client):
		return
	var input: Variant = client.get("input")
	if is_instance_valid(input) and input.has_method("discard_gameplay_input"):
		input.discard_gameplay_input()


func toggle_pause_menu() -> void:
	if UiState.is_menu_open():
		close_pause_menu()
	else:
		open_pause_menu()


## 打开只读差异面板。菜单保持打开、后端暂停，只是把暂停面板换成差异面板。
func open_readonly_diff(diff: Dictionary) -> void:
	if readonly_diff_panel == null:
		return
	if not UiState.is_menu_open():
		open_pause_menu()
	if pause_menu != null:
		pause_menu.visible = false
	readonly_diff_panel.call("load_diff", diff)
	readonly_diff_panel.visible = true


## 以只读方式继续：收起菜单回到游戏，但后端仍冻结输入/模拟，且拒绝写盘。
func _on_readonly_continue() -> void:
	if readonly_diff_panel != null:
		readonly_diff_panel.visible = false
	close_pause_menu()


## 关闭差异面板：菜单仍打开时回到暂停面板，而不是直接恢复游戏。
func close_readonly_diff() -> void:
	if readonly_diff_panel != null:
		readonly_diff_panel.visible = false
	if UiState.is_menu_open() and pause_menu != null:
		pause_menu.visible = true
		if pause_menu.has_method("open"):
			pause_menu.open()


func _set_backend_paused(paused: bool) -> void:
	# 后端没起来（纯 UI 预览 / headless 冒烟）时不要写 backend_paused：
	# 否则调试层会显示一个根本没发出去的暂停。
	var manager := _get_manager()
	if manager == null:
		return
	UiState.backend_paused = paused
	if paused:
		if manager.has_method("pause_bevy"):
			manager.pause_bevy()
	elif manager.has_method("resume_bevy"):
		manager.resume_bevy()


func _get_manager() -> Node:
	if _manager != null and is_instance_valid(_manager):
		return _manager
	_manager = get_node_or_null(manager_path)
	if _manager == null and is_inside_tree():
		_manager = get_tree().root.find_child("BevyAppManager", true, false)
	return _manager


func _sync_play_overlay() -> void:
	var obstructed := UiState.is_menu_open() or (is_instance_valid(mod_ui) and mod_ui.is_open())
	var touch := UiState.has_scheme(UiState.Scheme.TOUCH)
	if touch_controls != null:
		touch_controls.visible = touch and not obstructed
	_set_camera_blocked(touch or obstructed)


func _set_camera_blocked(blocked: bool) -> void:
	if not is_inside_tree():
		return
	var camera := get_tree().get_first_node_in_group("camera_rig")
	if camera != null and camera.has_method("set_ui_blocked"):
		camera.set_ui_blocked(blocked)


func set_ui_scale(value: float) -> void:
	if not is_finite(value):
		return
	UiState.user_scale = clampf(value, UiState.USER_SCALE_MIN, UiState.USER_SCALE_MAX)
	if pause_menu != null:
		pause_menu.set_scale_value(UiState.user_scale)
	_apply_scale()
	_schedule_metrics()


func _on_ui_scale_changed(value: float) -> void:
	var previous := UiState.user_scale
	set_ui_scale(value)
	if not is_equal_approx(previous, UiState.user_scale):
		UiState.save_settings()


# ───────────────────────── 期 3 设置（操作布局 / 按钮 / 触屏） ─────────────────────────

func _apply_ui_settings() -> void:
	if action_host != null and action_host.has_method("refresh_settings"):
		action_host.refresh_settings()
	if touch_controls != null and touch_controls.has_method("refresh_settings"):
		touch_controls.refresh_settings()
	_apply_slot_insets()


func _on_action_layout_changed(value: int) -> void:
	UiState.action_layout = clampi(value, UiState.ActionLayout.CONTEXT, UiState.ActionLayout.SPLIT)
	UiState.save_settings()
	_apply_ui_settings()


func _on_button_scale_changed(value: float) -> void:
	UiState.button_scale = clampf(value, 0.8, 1.3)
	UiState.save_settings()
	_apply_ui_settings()


func _on_button_opacity_changed(value: float) -> void:
	UiState.button_opacity = clampf(value, 0.35, 1.0)
	UiState.save_settings()
	_apply_ui_settings()


func _on_left_handed_changed(value: bool) -> void:
	UiState.left_handed = value
	UiState.save_settings()
	_apply_ui_settings()


func _on_joystick_mode_changed(value: int) -> void:
	UiState.joystick_mode = clampi(value, UiState.JoystickMode.FIXED, UiState.JoystickMode.FLOATING)
	UiState.save_settings()
	_apply_ui_settings()


# ───────────────────────── 调试层 ─────────────────────────

## 调试层开关：F3（键鼠）与暂停菜单 Debug 区（移动端 / 手柄）共用同一个入口。
func set_debug_overlay(value: bool) -> void:
	_debug_visible = value
	if debug_overlay != null:
		debug_overlay.visible = value
		if value:
			debug_overlay.refresh()


func _toggle_debug_overlay() -> void:
	set_debug_overlay(not _debug_visible)


func _on_debug_overlay_requested(enabled: bool) -> void:
	set_debug_overlay(enabled)


func _on_debug_scheme_requested(scheme: int) -> void:
	_set_scheme(scheme)


## 暂停菜单 Debug 区「Reload Static Tables」：调 BevyAppManager 重载静态表。
## 注意 reload_object_tables() 只是排队，generation 是本 tick 应用前的值（按钮文案不跟随它）。
func _on_reload_object_tables_requested() -> void:
	var manager := _get_manager()
	if manager == null or not manager.has_method("reload_object_tables"):
		push_warning("[UiRoot] BevyAppManager 不支持重载静态表")
		return
	var status: Dictionary = manager.reload_object_tables()
	var err := String(status.get("last_error", ""))
	if err.is_empty():
		print("[UiRoot] 静态表重载已排队，generation=%d" % int(status.get("generation", 0)))
	else:
		push_warning("[UiRoot] 静态表重载失败：%s" % err)


func _exit_tree() -> void:
	# 退出场景时按钮宿主先拆：释放按下中的动作，并从注册表移除。
	if action_host != null:
		action_host.destroy()
		action_host = null


## 供 mod / 外部代码注册 UI（见 HudRegistry.register_external）。
func register_external(scene: PackedScene, meta: Dictionary) -> HudWidget:
	return registry.register_external(scene, meta)


func get_client() -> Node:
	return client
