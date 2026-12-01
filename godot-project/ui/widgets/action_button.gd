class_name ActionButton
extends Control
## 自绘按钮；一个手指、鼠标或 ui_accept 源独占一次手势。
## button / hold 跟随手势；toggle 只提交一次请求，亮态始终由 set_active 提供。

## 独立预览/旧测试的 InputMap 没有 pulse API，短暂保持以兼容按帧采样。
const TOGGLE_RELEASE_DELAY := 0.1
const FONT_RATIO := 0.22
const FONT_MIN := 12
const FONT_MAX := 40
const MIN_SIZE := 44.0
const CORNER_RADIUS := 16
const BORDER_WIDTH := 2

const COLOR_BG := Color(0.08, 0.10, 0.14, 0.55)
const COLOR_BG_PRESSED := Color(0.24, 0.52, 0.86, 0.85)
const COLOR_BG_DISABLED := Color(0.10, 0.10, 0.10, 0.35)
const COLOR_BORDER := Color(1.0, 1.0, 1.0, 0.55)
const COLOR_BORDER_FOCUSED := Color(1.0, 1.0, 1.0, 1.0)
const COLOR_BORDER_DISABLED := Color(1.0, 1.0, 1.0, 0.18)
const COLOR_TEXT_DISABLED := Color(1.0, 1.0, 1.0, 0.40)

enum Gesture { NONE, TOUCH, MOUSE, ACCEPT }

## 稳定 id（"btn_" + role），测试 / 调试友好。
var widget_id: StringName = &""
var _action := ""
var _mode := "button"
var _present := true
var _available := true
var _active := false
var _gesture := Gesture.NONE
var _touch_index := -1
var _accept_event: InputEvent = null
var _focusable := false
var _held := false
var _fallback_generation := 0
var _sink: Object = null
var _size_px := MIN_SIZE
var _opacity := 0.75

var _label: Label = null
var _label_text := ""
var _box: StyleBoxFlat = null


func _init() -> void:
	focus_mode = Control.FOCUS_NONE
	mouse_filter = Control.MOUSE_FILTER_STOP
	custom_minimum_size = Vector2(MIN_SIZE, MIN_SIZE)


func _ready() -> void:
	_ensure_style()
	_apply_label()
	_refresh_visual()


## 兼容旧入口：读取 id / label / action / mode。
func configure(spec: Dictionary) -> void:
	if spec.is_empty():
		return
	var id := String(spec.get("id", ""))
	if not id.is_empty():
		widget_id = StringName(id)
		name = id
	set_action(String(spec.get("action", "")))
	set_label(String(spec.get("label", "")))
	set_mode(String(spec.get("mode", "button")))


## BevyInput uses this node's instance id to isolate releases from other sources.
func set_virtual_input(sink: Object) -> void:
	if _sink == sink:
		return
	release()
	_sink = sink


## Mod panel buttons opt in to native focus and ui_accept. Touch HUD buttons don't.
func set_focusable(value: bool) -> void:
	if _focusable == value:
		return
	_focusable = value
	if not value and _gesture == Gesture.ACCEPT:
		release()
	_update_focus_mode()


func set_action(action: String) -> void:
	if _action == action:
		return
	release()
	_action = action
	set_active(false)


func action_name() -> String:
	return _action


func set_label(text: String) -> void:
	if _label_text == text:
		return
	_label_text = text
	_apply_label()


func label_text() -> String:
	return _label_text


func text() -> String:
	return _label_text


func set_mode(mode: String) -> void:
	var resolved := mode if mode in ["hold", "toggle", "pulse"] else "button"
	if _mode == resolved:
		return
	release()
	_mode = resolved
	set_active(false)


func mode() -> String:
	return _mode


func set_active(value: bool) -> void:
	if _active == value:
		return
	_active = value
	_refresh_visual()


func is_active() -> bool:
	return _active


## 通道状态变化：不可见/不可用时立即释放；不可用只置灰，不移动按钮。
func set_channel_state(present: bool, available: bool) -> void:
	_present = present
	set_available(available)
	if not present:
		release()
	visible = present


func set_available(value: bool) -> void:
	if _available == value:
		return
	_available = value
	if not value:
		release()
	_update_focus_mode()
	_refresh_visual()


func available() -> bool:
	return _available


func is_available() -> bool:
	return _available


func is_holding() -> bool:
	return _held


func size_px() -> float:
	return _size_px


## 应用按钮边长（像素）：同步控件最小尺寸 / 实际尺寸 / 字号。
func apply_size(px: float) -> void:
	var side := maxf(px, MIN_SIZE)
	_size_px = side
	var target := Vector2(side, side)
	custom_minimum_size = target
	size = target
	_update_label_font()
	queue_redraw()


func set_opacity(value: float) -> void:
	_opacity = clampf(value, 0.05, 1.0)
	_refresh_visual()


func opacity() -> float:
	return _opacity


## 取消当前手势，也立即释放仍存在的输入源（含 InputMap 兼容脉冲）。
func release() -> void:
	_end_gesture()
	_release_action()


func _gui_input(event: InputEvent) -> void:
	if event is InputEventScreenTouch:
		_touch_input(event as InputEventScreenTouch)
	elif event is InputEventMouseButton:
		_mouse_input(event as InputEventMouseButton)
	elif _focusable:
		_accept_input(event)


func _touch_input(touch: InputEventScreenTouch) -> void:
	if touch.pressed and not touch.canceled:
		if not _begin_gesture(Gesture.TOUCH):
			return
		_touch_index = touch.index
	elif _gesture == Gesture.TOUCH and touch.index == _touch_index:
		if touch.canceled:
			release()
		else:
			_end_gesture()
	else:
		return
	accept_event()


func _mouse_input(mouse: InputEventMouseButton) -> void:
	if mouse.button_index != MOUSE_BUTTON_LEFT or mouse.device == InputEvent.DEVICE_ID_EMULATION:
		return
	if mouse.pressed and not mouse.is_canceled():
		if not _begin_gesture(Gesture.MOUSE):
			return
	elif _gesture == Gesture.MOUSE:
		if mouse.is_canceled():
			release()
		else:
			_end_gesture()
	else:
		return
	accept_event()


func _accept_input(event: InputEvent) -> void:
	if _gesture == Gesture.ACCEPT and event.device == _accept_event.device and _accept_event.is_match(event):
		if not event.is_pressed():
			_end_gesture()
		accept_event()
	elif has_focus() and event.is_action_pressed(&"ui_accept") and _begin_gesture(Gesture.ACCEPT):
		_accept_event = event
		accept_event()


func _begin_gesture(gesture: Gesture) -> bool:
	if _gesture != Gesture.NONE or not _present or not _available or not is_visible_in_tree():
		return false
	if _action.is_empty():
		return false
	_gesture = gesture
	if _is_pulse_mode():
		_pulse_action()
	else:
		_press_action()
	return true


func _end_gesture() -> void:
	_gesture = Gesture.NONE
	_touch_index = -1
	_accept_event = null
	if not _is_pulse_mode():
		_release_action()


## Mod button aliases pulse, while existing core button mode stays momentary.
func _is_pulse_mode() -> bool:
	return _mode == "toggle" or _mode == "pulse"


func _press_action() -> void:
	if is_instance_valid(_sink):
		_held = true
		_sink.set_virtual_action(get_instance_id(), _action, 1.0)
	elif InputMap.has_action(_action):
		_held = true
		Input.action_press(_action)
	_refresh_visual()


func _pulse_action() -> void:
	if is_instance_valid(_sink):
		_sink.pulse_virtual_action(get_instance_id(), _action)
		return
	_release_action()
	_press_action()
	if not _held:
		return
	_fallback_generation += 1
	var timer := get_tree().create_timer(TOGGLE_RELEASE_DELAY)
	timer.timeout.connect(_finish_fallback_pulse.bind(_fallback_generation), CONNECT_ONE_SHOT)


func _finish_fallback_pulse(generation: int) -> void:
	if generation == _fallback_generation:
		_release_action()


func _release_action() -> void:
	if not _held:
		return
	_held = false
	_fallback_generation += 1
	if is_instance_valid(_sink):
		_sink.set_virtual_action(get_instance_id(), _action, 0.0)
	elif InputMap.has_action(_action):
		Input.action_release(_action)
	_refresh_visual()


func _update_focus_mode() -> void:
	focus_mode = Control.FOCUS_ALL if _focusable and _available else Control.FOCUS_NONE


func _notification(what: int) -> void:
	match what:
		NOTIFICATION_VISIBILITY_CHANGED:
			if not is_visible_in_tree():
				release()
		NOTIFICATION_PAUSED, NOTIFICATION_WM_WINDOW_FOCUS_OUT:
			release()
		NOTIFICATION_FOCUS_EXIT:
			if _gesture == Gesture.ACCEPT:
				release()
			_refresh_visual()
		NOTIFICATION_FOCUS_ENTER:
			_refresh_visual()


func _exit_tree() -> void:
	release()


func _ensure_style() -> void:
	if _box != null:
		return
	_box = StyleBoxFlat.new()
	_box.set_corner_radius_all(CORNER_RADIUS)
	_box.set_border_width_all(BORDER_WIDTH)


func _ensure_label() -> void:
	if _label != null:
		return
	_label = Label.new()
	_label.name = "Label"
	_label.mouse_filter = Control.MOUSE_FILTER_IGNORE
	_label.set_anchors_and_offsets_preset(Control.PRESET_FULL_RECT)
	_label.horizontal_alignment = HORIZONTAL_ALIGNMENT_CENTER
	_label.vertical_alignment = VERTICAL_ALIGNMENT_CENTER
	_label.text_overrun_behavior = TextServer.OVERRUN_TRIM_ELLIPSIS
	_label.add_theme_color_override("font_outline_color", Color(0.0, 0.0, 0.0, 0.9))
	_label.add_theme_constant_override("outline_size", 4)
	add_child(_label)
	_update_label_font()


func _update_label_font() -> void:
	if _label != null:
		var font_size := int(clampf(_size_px * FONT_RATIO, float(FONT_MIN), float(FONT_MAX)))
		_label.add_theme_font_size_override("font_size", font_size)


func _apply_label() -> void:
	_ensure_label()
	_label.text = _label_text


func _refresh_visual() -> void:
	var highlighted := _available and (_active or (_held and _mode != "toggle"))
	if _box != null:
		_box.bg_color = COLOR_BG_DISABLED if not _available else (COLOR_BG_PRESSED if highlighted else COLOR_BG)
		_box.border_color = COLOR_BORDER_DISABLED if not _available else (COLOR_BORDER_FOCUSED if has_focus() else COLOR_BORDER)
	if _label != null:
		_label.modulate = COLOR_TEXT_DISABLED if not _available else Color.WHITE
	var alpha := minf(1.0, _opacity + 0.2) if highlighted else _opacity
	modulate = Color(1.0, 1.0, 1.0, alpha)
	queue_redraw()


func _draw() -> void:
	if _box != null:
		draw_style_box(_box, Rect2(Vector2.ZERO, size))
