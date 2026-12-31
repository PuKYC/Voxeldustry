extends Control
## 暂停菜单：全屏半透明遮罩 + 中央面板。
##
## 对外契约（UiRoot 依赖）：
## - signal resume_requested：Resume 按钮 / 外部调用；
## - open() / close() / is_open()；
## - signal ui_scale_changed(value: float)：UI 缩放滑条（0.8 .. 1.3）；
## - signal debug_overlay_requested(enabled: bool)：调试层开关（仅 debug 构建显示）；
## - signal debug_scheme_requested(scheme: int)：强制输入方案（仅 debug 构建显示）；
## - signal reload_object_tables_requested：重载后端静态表（仅 debug 构建显示，
##   pause_menu 不自持 manager，由 UiRoot 调 BevyAppManager.reload_object_tables()）；
## - 期 3 设置区信号（UiRoot 负责写 UiState + 落盘 + 立即应用）：
##   action_layout_changed(value: int) / button_scale_changed(value: float) /
##   button_opacity_changed(value: float) / left_handed_changed(value: bool) /
##   joystick_mode_changed(value: int)；
## - refresh_settings_controls()：从 UiState 同步设置控件初值（不触发信号回环）。
##
## 各页面共享滚动区；Resume / Back 独立固定在安全区内的底部。
## Esc / Android 返回由 UiRoot 调用 handle_back()，先退回主页再恢复游戏。
## 进入页面时焦点落在 Resume / Back，返回时恢复到入口。
## 移动端没有 F3：调试入口只在 debug 构建的暂停面板里出现（release 包不显示）。

signal resume_requested
signal world_list_requested
signal quit_requested
signal mods_requested
signal ui_scale_changed(value: float)
signal debug_overlay_requested(enabled: bool)
signal debug_scheme_requested(scheme: int)
## 静态表重载：只发信号，Bevy 调用由 UiRoot 负责。
signal reload_object_tables_requested
## 快速重建隔离调试世界：由世界场景调用 BevyClient.rebuild_debug_world()。
signal rebuild_debug_world_requested
## 期 3 设置区信号。
signal action_layout_changed(value: int)
signal button_scale_changed(value: float)
signal button_opacity_changed(value: float)
signal left_handed_changed(value: bool)
signal joystick_mode_changed(value: int)

const TOUCH_SLIDER_SCRIPT := preload("res://ui/widgets/touch_slider.gd")
const PANEL_MAX_WIDTH := 544.0
const PANEL_MAX_PADDING := 14
const SETTINGS_BUTTON_HEIGHT := 50.0
const SETTINGS_SLIDER_HEIGHT := 64.0

## 仅测试 / 手工预览用：强制显示调试入口（默认跟随 OS.is_debug_build()）。
@export var force_show_debug: bool = false

@onready var _panel: PanelContainer = %Panel
@onready var _margin: MarginContainer = %Margin
@onready var _layout: VBoxContainer = %Layout
@onready var _scroll: TouchScrollContainer = %PageScroll
@onready var _scroll_content: MarginContainer = %ScrollGutter
@onready var _main_panel: VBoxContainer = %MainPanel
@onready var _resume_button: Button = %ResumeButton
@onready var _settings_button: Button = %SettingsButton
@onready var _mods_button: Button = %ModsButton
@onready var _quit_button: Button = %QuitButton
@onready var _settings_panel: VBoxContainer = %SettingsPanel
@onready var _back_button: Button = %BackButton
@onready var _scale_slider: HSlider = %ScaleSlider
@onready var _scale_value: Label = %ScaleValue
@onready var _hint: Label = %Hint
@onready var _debug_button: Button = %DebugButton
@onready var _debug_panel: VBoxContainer = %DebugPanel
@onready var _debug_overlay_button: Button = %DebugOverlayButton
@onready var _force_touch_button: Button = %ForceTouchButton
@onready var _debug_back_button: Button = %DebugBackButton

var _safe_insets := Vector4.ZERO
var _active_page: VBoxContainer
var _active_footer: Button
var _panel_layout_pending := false
var _world_list_button: Button

## 调试层当前状态（与 UiRoot 同步，只影响按钮文案）。
var _overlay_enabled := false
## 调试区「重载静态表」按钮（代码创建，唯一名不在场景里，用访问器给测试）。
var _reload_tables_button: Button = null
## 调试区「快速重建调试世界」按钮，仅在开发模式且调试验证入口开启时可见。
var _rebuild_debug_button: Button = null
var _world_rebuild_available := false

## 期 3 设置控件（代码创建；唯一名不在场景里，用访问器给测试）。
var _action_layout_button: Button = null
var _button_scale_slider: HSlider = null
var _button_scale_value: Label = null
var _button_opacity_slider: HSlider = null
var _button_opacity_value: Label = null
var _left_handed_button: Button = null
var _joystick_mode_button: Button = null
## 设置区本地镜像：refresh 时从 UiState 同步，交互时先改镜像再发信号。
var _settings_action_layout: int = UiState.ActionLayout.CONTEXT
var _settings_button_scale: float = UiState.DEFAULT_BUTTON_SCALE
var _settings_button_opacity: float = UiState.DEFAULT_BUTTON_OPACITY
var _settings_left_handed: bool = false
var _settings_joystick_mode: int = UiState.JoystickMode.FIXED


func _ready() -> void:
	visible = false
	process_mode = Node.PROCESS_MODE_ALWAYS
	_active_page = _main_panel
	_active_footer = _resume_button
	_debug_button.visible = is_debug_available()
	resized.connect(_queue_panel_layout)
	_scroll_content.minimum_size_changed.connect(_queue_panel_layout)

	_resume_button.pressed.connect(_on_resume_pressed)
	_settings_button.pressed.connect(_on_settings_pressed)
	_mods_button.pressed.connect(mods_requested.emit)
	_quit_button.pressed.connect(_on_quit_pressed)
	_back_button.pressed.connect(_on_back_pressed)
	_scale_slider.value_changed.connect(_on_scale_value_changed)
	_debug_button.pressed.connect(_on_debug_pressed)
	_debug_back_button.pressed.connect(_on_debug_back_pressed)
	_debug_overlay_button.pressed.connect(_on_debug_overlay_pressed)
	_force_touch_button.pressed.connect(_on_force_touch_pressed)
	# 调试区：先建控件再连信号（与设置区一致）。
	_build_debug_controls()
	_refresh_debug_texts()
	# 期 3 设置区：先建控件，再同步初值（同步不触发信号）。
	_build_settings_controls()
	refresh_settings_controls()


func open() -> void:
	visible = true
	_debug_button.visible = is_debug_available()
	_refresh_debug_texts()
	refresh_settings_controls()
	_show_page(_main_panel, _resume_button, _resume_button)


func close() -> void:
	visible = false
	_show_page(_main_panel, _resume_button, _resume_button)


func is_open() -> bool:
	return visible


## 由 UiRoot 传入当前视口的逻辑内缩，顺序为左、上、右、下。
func set_safe_insets(insets: Vector4) -> void:
	if _safe_insets.is_equal_approx(insets):
		return
	_safe_insets = insets
	_queue_panel_layout()


## 返回 true 表示退回了主页；主页的返回由 UiRoot 恢复游戏。
func handle_back() -> bool:
	if _active_page == _settings_panel:
		_on_back_pressed()
		return true
	if _active_page == _debug_panel:
		_on_debug_back_pressed()
		return true
	return false


## 外部同步用户倍率（不含设备基础倍率；也不触发信号回环）。
func set_scale_value(value: float) -> void:
	var clamped := clampf(value, UiState.USER_SCALE_MIN, UiState.USER_SCALE_MAX)
	_scale_slider.set_value_no_signal(clamped)
	_update_scale_label(clamped)


func _show_page(page: VBoxContainer, footer: Button, focus: Control) -> void:
	_scroll.reset_touch_scroll()
	_active_page = page
	_active_footer = footer
	_main_panel.visible = page == _main_panel
	_settings_panel.visible = page == _settings_panel
	_debug_panel.visible = page == _debug_panel
	_resume_button.visible = footer == _resume_button
	_back_button.visible = footer == _back_button
	_debug_back_button.visible = footer == _debug_back_button
	_scroll.scroll_vertical = 0
	_rebuild_focus_order()
	_queue_panel_layout()
	if is_visible_in_tree():
		_focus_page_control.call_deferred(page, focus)


func _focus_page_control(page: VBoxContainer, control: Control) -> void:
	if page != _active_page or not control.is_visible_in_tree():
		return
	control.grab_focus()
	if page.is_ancestor_of(control):
		_scroll.ensure_control_visible(control)


## 将 Tab / 手柄上下导航限制在当前页，并让 ScrollContainer 自动跟随焦点。
func _rebuild_focus_order() -> void:
	var controls: Array[Control] = []
	for child in _active_page.get_children():
		var control := child as Control
		if control == null or not control.visible or control.focus_mode != Control.FOCUS_ALL:
			continue
		if control is BaseButton and (control as BaseButton).disabled:
			continue
		controls.append(control)
	controls.append(_active_footer)
	for i in controls.size():
		var control := controls[i]
		control.focus_neighbor_top = control.get_path_to(controls[posmod(i - 1, controls.size())])
		control.focus_neighbor_bottom = control.get_path_to(controls[(i + 1) % controls.size()])
		control.focus_previous = control.focus_neighbor_top
		control.focus_next = control.focus_neighbor_bottom


func _queue_panel_layout() -> void:
	if _panel_layout_pending or not is_node_ready() or not is_visible_in_tree():
		return
	_panel_layout_pending = true
	_layout_panel.call_deferred()


func _layout_panel() -> void:
	_panel_layout_pending = false
	if not is_visible_in_tree():
		return
	var origin := Vector2(_safe_insets.x, _safe_insets.y)
	var end := size - Vector2(_safe_insets.z, _safe_insets.w)
	var frame := Rect2(origin, end - origin)
	if not frame.has_area():
		return
	# 矮屏优先保留操作空间，逐渐减小面板外边距和内边距。
	var padding := clampi(int(floor(minf(frame.size.x, frame.size.y) * 0.04)), 0, PANEL_MAX_PADDING)
	frame = frame.grow(-padding)
	for edge in ["margin_left", "margin_top", "margin_right", "margin_bottom"]:
		if _margin.get_theme_constant(edge) != padding:
			_margin.add_theme_constant_override(edge, padding)
	var desired_height := (
		_scroll_content.get_combined_minimum_size().y + _active_footer.get_combined_minimum_size().y
		+ _layout.get_theme_constant("separation") + padding * 2
	)
	_panel.size = Vector2(minf(PANEL_MAX_WIDTH, frame.size.x), minf(desired_height, frame.size.y))
	_panel.position = frame.get_center() - _panel.size * 0.5


# ───────────────────────── 期 3 设置区 ─────────────────────────

## 从 UiState 同步设置控件初值（不触发信号回环）。测试 / UiRoot 打开菜单时调用。
func refresh_settings_controls() -> void:
	set_scale_value(UiState.user_scale)
	_settings_action_layout = clampi(
		UiState.action_layout, UiState.ActionLayout.CONTEXT, UiState.ActionLayout.SPLIT
	)
	_settings_button_scale = clampf(
		UiState.button_scale, UiState.BUTTON_SCALE_MIN, UiState.BUTTON_SCALE_MAX
	)
	_settings_button_opacity = clampf(
		UiState.button_opacity, UiState.BUTTON_OPACITY_MIN, UiState.BUTTON_OPACITY_MAX
	)
	_settings_left_handed = UiState.left_handed
	_settings_joystick_mode = clampi(
		UiState.joystick_mode, UiState.JoystickMode.FIXED, UiState.JoystickMode.FLOATING
	)
	if _button_scale_slider != null:
		_button_scale_slider.set_value_no_signal(_settings_button_scale)
	if _button_opacity_slider != null:
		_button_opacity_slider.set_value_no_signal(_settings_button_opacity)
	_refresh_settings_texts()


func _build_settings_controls() -> void:
	_settings_panel.add_child(_make_settings_title("ActionLayoutTitle", "ACTION LAYOUT"))
	_action_layout_button = _make_settings_button("ActionLayoutButton", "Layout: Context")
	_action_layout_button.pressed.connect(_on_action_layout_pressed)
	_settings_panel.add_child(_action_layout_button)

	_settings_panel.add_child(_make_settings_title("ButtonScaleTitle", "BUTTON SIZE"))
	_button_scale_slider = _make_settings_slider(
		"ButtonScaleSlider",
		UiState.BUTTON_SCALE_MIN,
		UiState.BUTTON_SCALE_MAX,
		UiState.DEFAULT_BUTTON_SCALE
	)
	_settings_panel.add_child(_button_scale_slider)
	_button_scale_value = _make_settings_value("ButtonScaleValue", "Button Size: 1.00")
	_settings_panel.add_child(_button_scale_value)

	_settings_panel.add_child(_make_settings_title("ButtonOpacityTitle", "BUTTON OPACITY"))
	_button_opacity_slider = _make_settings_slider(
		"ButtonOpacitySlider",
		UiState.BUTTON_OPACITY_MIN,
		UiState.BUTTON_OPACITY_MAX,
		UiState.DEFAULT_BUTTON_OPACITY
	)
	_settings_panel.add_child(_button_opacity_slider)
	_button_opacity_value = _make_settings_value("ButtonOpacityValue", "Button Opacity: 0.75")
	_settings_panel.add_child(_button_opacity_value)

	_left_handed_button = _make_settings_button("LeftHandedButton", "Left Handed: OFF")
	_left_handed_button.pressed.connect(_on_left_handed_pressed)
	_settings_panel.add_child(_left_handed_button)

	_joystick_mode_button = _make_settings_button("JoystickModeButton", "Joystick: FIXED")
	_joystick_mode_button.pressed.connect(_on_joystick_mode_pressed)
	_settings_panel.add_child(_joystick_mode_button)

	# 交互 -> 信号（不在这里写 UiState：UiRoot 统一写 + 落盘）。
	_button_scale_slider.value_changed.connect(_on_button_scale_value_changed)
	_button_opacity_slider.value_changed.connect(_on_button_opacity_value_changed)


func _make_settings_title(node_name: String, text: String) -> Label:
	var label := Label.new()
	label.name = node_name
	label.text = text
	label.horizontal_alignment = HORIZONTAL_ALIGNMENT_CENTER
	label.clip_text = true
	label.add_theme_font_size_override("font_size", 20)
	return label


func _make_settings_button(node_name: String, text: String) -> Button:
	var button := Button.new()
	button.name = node_name
	button.text = text
	button.custom_minimum_size.y = SETTINGS_BUTTON_HEIGHT
	button.text_overrun_behavior = TextServer.OVERRUN_TRIM_ELLIPSIS
	# PASS 让从按钮上开始的触摸也能交给滚动区判定。
	button.mouse_filter = Control.MOUSE_FILTER_PASS
	return button


func _make_settings_slider(node_name: String, min_value: float, max_value: float, value: float) -> HSlider:
	var slider: HSlider = TOUCH_SLIDER_SCRIPT.new()
	slider.name = node_name
	slider.custom_minimum_size.y = SETTINGS_SLIDER_HEIGHT
	slider.min_value = min_value
	slider.max_value = max_value
	slider.step = 0.05
	# 页面可滚动；滚轮交给 PageScroll，不能同时改设置。
	slider.scrollable = false
	slider.set_value_no_signal(value)
	return slider


func _make_settings_value(node_name: String, text: String) -> Label:
	var label := Label.new()
	label.name = node_name
	label.text = text
	label.horizontal_alignment = HORIZONTAL_ALIGNMENT_CENTER
	label.clip_text = true
	label.add_theme_font_size_override("font_size", 18)
	return label


func _refresh_settings_texts() -> void:
	if _action_layout_button != null:
		var layout_text := "Split" if _settings_action_layout == UiState.ActionLayout.SPLIT else "Context"
		_action_layout_button.text = "Layout: %s" % layout_text
	if _button_scale_value != null:
		_button_scale_value.text = "Button Size: %.2f" % _settings_button_scale
	if _button_opacity_value != null:
		_button_opacity_value.text = "Button Opacity: %.2f" % _settings_button_opacity
	if _left_handed_button != null:
		_left_handed_button.text = "Left Handed: %s" % ("ON" if _settings_left_handed else "OFF")
	if _joystick_mode_button != null:
		var mode_text := (
			"FLOATING" if _settings_joystick_mode == UiState.JoystickMode.FLOATING else "FIXED"
		)
		_joystick_mode_button.text = "Joystick: %s" % mode_text


func _on_action_layout_pressed() -> void:
	var next := UiState.ActionLayout.CONTEXT
	if _settings_action_layout == UiState.ActionLayout.CONTEXT:
		next = UiState.ActionLayout.SPLIT
	_settings_action_layout = next
	_refresh_settings_texts()
	action_layout_changed.emit(next)


func _on_button_scale_value_changed(value: float) -> void:
	_settings_button_scale = clampf(value, UiState.BUTTON_SCALE_MIN, UiState.BUTTON_SCALE_MAX)
	_refresh_settings_texts()
	button_scale_changed.emit(_settings_button_scale)


func _on_button_opacity_value_changed(value: float) -> void:
	_settings_button_opacity = clampf(value, UiState.BUTTON_OPACITY_MIN, UiState.BUTTON_OPACITY_MAX)
	_refresh_settings_texts()
	button_opacity_changed.emit(_settings_button_opacity)


func _on_left_handed_pressed() -> void:
	_settings_left_handed = not _settings_left_handed
	_refresh_settings_texts()
	left_handed_changed.emit(_settings_left_handed)


func _on_joystick_mode_pressed() -> void:
	var next := UiState.JoystickMode.FIXED
	if _settings_joystick_mode == UiState.JoystickMode.FIXED:
		next = UiState.JoystickMode.FLOATING
	_settings_joystick_mode = next
	_refresh_settings_texts()
	joystick_mode_changed.emit(next)


# ── 设置控件访问器（测试 / UiRoot 用，避免依赖运行期唯一名） ──

func action_layout_button() -> Button:
	return _action_layout_button


func button_scale_slider() -> HSlider:
	return _button_scale_slider


func button_scale_value() -> Label:
	return _button_scale_value


func button_opacity_slider() -> HSlider:
	return _button_opacity_slider


func button_opacity_value() -> Label:
	return _button_opacity_value


func left_handed_button() -> Button:
	return _left_handed_button


func joystick_mode_button() -> Button:
	return _joystick_mode_button


func reload_tables_button() -> Button:
	return _reload_tables_button


func rebuild_debug_button() -> Button:
	return _rebuild_debug_button


## name -> 控件，供测试按名字取（也方便文档 / 冒烟断言）。
func settings_controls() -> Dictionary:
	return {
		"ActionLayoutButton": _action_layout_button,
		"ButtonScaleSlider": _button_scale_slider,
		"ButtonScaleValue": _button_scale_value,
		"ButtonOpacitySlider": _button_opacity_slider,
		"ButtonOpacityValue": _button_opacity_value,
		"LeftHandedButton": _left_handed_button,
		"JoystickModeButton": _joystick_mode_button,
	}


# ───────────────────────── 调试入口（仅 debug 构建） ─────────────────────────

## 调试入口是否可用：默认跟随构建类型，测试 / 手工预览可用 force_show_debug 强制打开。
func is_debug_available() -> bool:
	return OS.is_debug_build() or force_show_debug


## 外部（UiRoot）在每次打开菜单时同步调试层状态，避免按钮文案与实际不符。
func set_debug_overlay_state(enabled: bool) -> void:
	_overlay_enabled = enabled
	_refresh_debug_texts()


## 测试 / 运行期改 force_show_debug 后重算入口显隐。
func apply_debug_visibility() -> void:
	_debug_button.visible = is_debug_available()
	if not _debug_button.visible and _active_page == _debug_panel:
		_on_debug_back_pressed()
	else:
		_rebuild_focus_order()


## 预建调试控件；只有开放调试入口时用户才能进入此页。
func _build_debug_controls() -> void:
	_reload_tables_button = _make_settings_button("ReloadTablesButton", "Reload Static Tables")
	_reload_tables_button.custom_minimum_size = _debug_overlay_button.custom_minimum_size
	_reload_tables_button.pressed.connect(_on_reload_tables_pressed)
	_debug_panel.add_child(_reload_tables_button)
	_rebuild_debug_button = _make_settings_button(
		"RebuildDebugWorldButton", "快速重建调试世界")
	_rebuild_debug_button.custom_minimum_size = _debug_overlay_button.custom_minimum_size
	_rebuild_debug_button.pressed.connect(_on_rebuild_debug_world_pressed)
	_rebuild_debug_button.visible = false
	_debug_panel.add_child(_rebuild_debug_button)


## 开发模式开启且当前世界支持时显示一键重建入口；不改变当前会话。
func set_world_rebuild_available(available: bool) -> void:
	if _world_rebuild_available == available:
		return
	_world_rebuild_available = available
	if _rebuild_debug_button != null:
		_rebuild_debug_button.visible = available
		if not available and _rebuild_debug_button.has_focus():
			_debug_back_button.grab_focus()
		_rebuild_focus_order()


func _on_rebuild_debug_world_pressed() -> void:
	if _world_rebuild_available:
		rebuild_debug_world_requested.emit()


func _on_debug_pressed() -> void:
	if is_debug_available():
		_show_page(_debug_panel, _debug_back_button, _debug_back_button)


func _on_debug_back_pressed() -> void:
	var focus := _debug_button if _debug_button.visible else _settings_button
	_show_page(_main_panel, _resume_button, focus)


func _on_debug_overlay_pressed() -> void:
	_overlay_enabled = not _overlay_enabled
	_refresh_debug_texts()
	debug_overlay_requested.emit(_overlay_enabled)


## 重载静态表：pause_menu 没有 manager 引用，只发信号（UiRoot 负责调 Bevy 并打印状态）。
func _on_reload_tables_pressed() -> void:
	reload_object_tables_requested.emit()


## 强制方案：在 TOUCH / KBM 之间切，方便桌面预览触屏 UI 或手机接键盘时回到键鼠。
func _on_force_touch_pressed() -> void:
	var next := UiState.Scheme.KBM if UiState.has_scheme(UiState.Scheme.TOUCH) else UiState.Scheme.TOUCH
	debug_scheme_requested.emit(next)
	_refresh_debug_texts()


func _refresh_debug_texts() -> void:
	if _debug_overlay_button == null:
		return
	_debug_overlay_button.text = "Debug Overlay: %s" % ("ON" if _overlay_enabled else "OFF")
	_force_touch_button.text = "Force TOUCH: %s" % ("ON" if UiState.has_scheme(UiState.Scheme.TOUCH) else "OFF")
	_hint.text = "Tap Resume" if UiState.has_scheme(UiState.Scheme.TOUCH) else "Esc to resume"


# ───────────────────────── 按钮回调 ─────────────────────────

func _on_resume_pressed() -> void:
	resume_requested.emit()


func _on_settings_pressed() -> void:
	refresh_settings_controls()
	_show_page(_settings_panel, _back_button, _back_button)


func _on_back_pressed() -> void:
	_show_page(_main_panel, _resume_button, _settings_button)


## 极窄 HUD 放不下独立入口时，仍可在暂停主页打开已装配的 Mod 面板。
func set_mods_available(available: bool) -> void:
	if _mods_button.visible == available:
		return
	if not available and _mods_button.has_focus():
		_resume_button.grab_focus()
	_mods_button.visible = available
	_rebuild_focus_order()


## 只有真实的存档场景才提供此入口，其他演示场景保留原暂停菜单。
func enable_world_list_return() -> void:
	if _world_list_button != null:
		return
	_world_list_button = _make_settings_button("WorldListButton", "保存并返回世界列表")
	_world_list_button.custom_minimum_size = _quit_button.custom_minimum_size
	_world_list_button.pressed.connect(_on_world_list_pressed)
	_main_panel.add_child(_world_list_button)
	_main_panel.move_child(_world_list_button, _quit_button.get_index())
	_rebuild_focus_order()


func _on_world_list_pressed() -> void:
	if _world_list_button.disabled:
		return
	_world_list_button.disabled = true
	_world_list_button.text = "正在保存…"
	_resume_button.grab_focus()
	_rebuild_focus_order()
	world_list_requested.emit()


func reset_world_list_button() -> void:
	if _world_list_button != null:
		_world_list_button.disabled = false
		_world_list_button.text = "保存并返回世界列表"
		_rebuild_focus_order()


func _on_quit_pressed() -> void:
	if quit_requested.get_connections().is_empty():
		get_tree().quit()
	else:
		quit_requested.emit()


func _on_scale_value_changed(value: float) -> void:
	_update_scale_label(value)
	ui_scale_changed.emit(value)


func _update_scale_label(value: float) -> void:
	_scale_value.text = "UI Scale: %.2f" % value
