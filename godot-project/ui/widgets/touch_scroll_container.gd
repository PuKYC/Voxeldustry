class_name TouchScrollContainer
extends ScrollContainer
## Scroll with native screen events when touch-to-mouse emulation is off.
## Ordinary child buttons pass touch input to this container; dedicated hold controls can consume it.

const TOUCH_SLOP := 10.0
var _touch_index := -1
var _touch_y := 0.0
var _touch_start := 0
var _dragging := false


func _ready() -> void:
	gui_input.connect(_on_touch_input)
	visibility_changed.connect(_on_visibility_changed)


func _on_touch_input(event: InputEvent) -> void:
	if event is InputEventScreenTouch:
		_touch(event as InputEventScreenTouch)
	elif event is InputEventScreenDrag:
		_drag(event as InputEventScreenDrag)


func _touch(event: InputEventScreenTouch) -> void:
	if event.pressed and not event.canceled:
		if _touch_index < 0:
			_touch_index = event.index
			_touch_y = event.position.y
			_touch_start = scroll_vertical
	elif event.index == _touch_index:
		if _dragging:
			accept_event()
		reset_touch_scroll()


func _drag(event: InputEventScreenDrag) -> void:
	if event.index != _touch_index:
		return
	var distance := event.position.y - _touch_y
	if not _dragging:
		if absf(distance) < TOUCH_SLOP or not get_v_scroll_bar().visible:
			return
		_dragging = true
		_notify_content(NOTIFICATION_SCROLL_BEGIN)
	scroll_vertical = _touch_start - roundi(distance)
	accept_event()


func reset_touch_scroll() -> void:
	if _dragging:
		_notify_content(NOTIFICATION_SCROLL_END)
	_touch_index = -1
	_dragging = false


func _notify_content(notification: int) -> void:
	for child in get_children():
		child.propagate_notification(notification)


func _on_visibility_changed() -> void:
	if not is_visible_in_tree():
		reset_touch_scroll()


func _notification(what: int) -> void:
	if what == NOTIFICATION_WM_WINDOW_FOCUS_OUT:
		reset_touch_scroll()
