extends Control
## 虚拟摇杆（单指）。
##
## 只负责「触摸位置 -> 归一化方向 -> 动作强度」：死区与死区后的线性
## 重映射在这里做，真正的曲线 / 量化 / 能力过滤在 game-core。
##
## 多指：只跟踪落在本控件上的第一根手指（按 event.index 匹配），后来的手指忽略；
## 手指抬起时按 index 匹配，避免多指时误判。
## 浮动摇杆由 touch_controls 的 JoystickZone 接管：按下时 begin_touch() 把手指
## 交给摇杆，拖动走 move_touch()，抬手 end_touch() 归零。
## 退出 / 隐藏 / 菜单打开 / 窗口失焦时由父级调用 reset() 归零并释放全部动作。

## 归一化方向（x 向右为正，y 向下为正；已应用死区与重映射，长度 0..1）。
signal vector_changed(direction: Vector2)

const MOVE_ACTIONS := ["move_forward", "move_back", "move_left", "move_right", "sprint"]
## 摇杆推到边缘自动施加的冲刺动作（能力由 Rust 侧通道提供；InputMap 没有时安全跳过）。
const SPRINT_ACTION := "sprint"
## 推到边缘的阈值：direction 长度 >= 该值视为“跑”。
const SPRINT_THRESHOLD := 0.95

## 底圈有效半径（设计单位）。
@export var radius: float = 140.0
## 死区（0..1）。
@export var dead_zone: float = 0.15
## 摇杆帽半径占底圈半径的比例。
@export var knob_ratio: float = 0.42

var _touch_index: int = -1
var _touch_origin := Vector2.ZERO
var _knob_offset: Vector2 = Vector2.ZERO
var _active: bool = false
var _sink: Object = null
var _fallback_held := {}


func _ready() -> void:
	mouse_filter = Control.MOUSE_FILTER_STOP
	queue_redraw()


## 实际游戏写入 BevyInput；独立预览仍可使用 InputMap。
func set_virtual_input(sink: Object) -> void:
	if _sink != sink:
		_release_actions()
		_sink = sink


func _gui_input(event: InputEvent) -> void:
	if event is InputEventScreenTouch:
		var touch := event as InputEventScreenTouch
		if touch.pressed:
			# 已有手指按在摇杆上：忽略其它手指（不接受焦点）。
			if _touch_index != -1:
				return
			_touch_index = touch.index
			_active = true
			_update_from_offset(touch.position - size * 0.5)
			accept_event()
		elif touch.index == _touch_index:
			reset()
			accept_event()
	elif event is InputEventScreenDrag:
		var drag := event as InputEventScreenDrag
		if drag.index != _touch_index:
			return
		_update_from_offset(drag.position - size * 0.5)
		accept_event()


## 浮动摇杆的零点是手指实际落点，不是夹在屏幕内的绘制中心。
func begin_touch(index: int, local_position: Vector2) -> void:
	if _touch_index != -1:
		return
	_touch_index = index
	_touch_origin = local_position
	_active = true
	_update_from_offset(Vector2.ZERO)


## 外部（浮动摇杆区）转发拖动：index 不匹配时忽略。
func move_touch(index: int, local_position: Vector2) -> void:
	if _active and index == _touch_index:
		_update_from_offset(local_position - _touch_origin)


## 外部（浮动摇杆区）结束手指：index 不匹配返回 false。
func end_touch(index: int) -> bool:
	if not _active or index != _touch_index:
		return false
	reset()
	return true


## 归零并释放全部动作（隐藏 / 菜单 / 失焦 / 退出时调用）。
func reset() -> void:
	_touch_index = -1
	_touch_origin = Vector2.ZERO
	_active = false
	_knob_offset = Vector2.ZERO
	_release_actions()
	vector_changed.emit(Vector2.ZERO)
	queue_redraw()


## 当前归一化方向；未触摸时为零。
func direction() -> Vector2:
	var travel := _travel_radius()
	if travel <= 0.0:
		return Vector2.ZERO
	return _shape_direction(_knob_offset / travel)


## 是否有一根手指正在控制摇杆。
func is_active() -> bool:
	return _active


func _notification(what: int) -> void:
	if what == NOTIFICATION_VISIBILITY_CHANGED and not is_visible_in_tree():
		reset()
	elif what == NOTIFICATION_WM_WINDOW_FOCUS_OUT:
		reset()


func _exit_tree() -> void:
	_release_actions()


func _draw() -> void:
	var center := size * 0.5
	var base := _base_radius()
	if base <= 1.0:
		return
	var knob_radius := base * clampf(knob_ratio, 0.2, 0.6)
	draw_circle(center, base, Color(1.0, 1.0, 1.0, 0.08))
	draw_arc(center, base, 0.0, TAU, 64, Color(1.0, 1.0, 1.0, 0.38), 3.0, true)
	var knob := center + _knob_offset
	draw_circle(knob, knob_radius, Color(1.0, 1.0, 1.0, 0.55 if _active else 0.30))
	draw_arc(knob, knob_radius, 0.0, TAU, 48, Color(1.0, 1.0, 1.0, 0.65), 2.5, true)


# ───────────────────────── 内部 ─────────────────────────

func _base_radius() -> float:
	return maxf(1.0, minf(radius, minf(size.x, size.y) * 0.5 - 8.0))


func _travel_radius() -> float:
	var base := _base_radius()
	var knob_radius := base * clampf(knob_ratio, 0.2, 0.6)
	return maxf(1.0, base - knob_radius)


func _update_from_offset(offset: Vector2) -> void:
	var travel := _travel_radius()
	_knob_offset = offset.limit_length(travel)
	_apply_direction(_shape_direction(_knob_offset / travel))
	queue_redraw()


## 死区 + 线性重映射：死区内归零，死区外从 0 平滑升到 1。
func _shape_direction(raw: Vector2) -> Vector2:
	var magnitude := clampf(raw.length(), 0.0, 1.0)
	if magnitude <= dead_zone:
		return Vector2.ZERO
	var scaled := (magnitude - dead_zone) / maxf(0.001, 1.0 - dead_zone)
	return raw.normalized() * clampf(scaled, 0.0, 1.0)


func _apply_direction(output: Vector2) -> void:
	_press_axis("move_forward", maxf(0.0, -output.y))
	_press_axis("move_back", maxf(0.0, output.y))
	_press_axis("move_left", maxf(0.0, -output.x))
	_press_axis("move_right", maxf(0.0, output.x))
	# 推到边缘等价于按住冲刺；松开 / 回中立即释放。InputMap 没有 sprint 时静默跳过。
	_press_axis(SPRINT_ACTION, 1.0 if output.length() >= SPRINT_THRESHOLD else 0.0)
	vector_changed.emit(output)


func _press_axis(action: String, strength: float) -> void:
	if is_instance_valid(_sink):
		_sink.set_virtual_action(get_instance_id(), action, strength)
	elif InputMap.has_action(action):
		if strength > 0.001:
			Input.action_press(action, strength)
			_fallback_held[action] = true
		elif _fallback_held.erase(action):
			Input.action_release(action)


func _release_actions() -> void:
	for action: String in MOVE_ACTIONS:
		_press_axis(action, 0.0)
