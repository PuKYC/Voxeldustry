extends LineEdit
## Start native editing (and bring up the mobile keyboard) on a tap, not a swipe.
## Gameplay can continue to keep touch-to-mouse emulation disabled.

const TAP_SLOP := 10.0
var _finger := -1
var _origin := Vector2.ZERO


func _ready() -> void:
	mouse_filter = MOUSE_FILTER_PASS
	gui_input.connect(_on_gui_input)


func _on_gui_input(event: InputEvent) -> void:
	if event is InputEventScreenTouch:
		if event.pressed and not event.canceled and _finger < 0:
			_finger = event.index
			_origin = _viewport_position(event.position)
		elif not event.pressed and event.index == _finger:
			_finger = -1
			if not event.canceled and _origin.distance_to(_viewport_position(event.position)) < TAP_SLOP:
				if Rect2(Vector2.ZERO, size).has_point(event.position):
					grab_focus()
					edit()
	elif event is InputEventScreenDrag and event.index == _finger:
		if _origin.distance_to(_viewport_position(event.position)) >= TAP_SLOP:
			_finger = -1


func _viewport_position(local: Vector2) -> Vector2:
	return get_global_transform_with_canvas() * local


func _notification(what: int) -> void:
	if what == NOTIFICATION_SCROLL_BEGIN or what == NOTIFICATION_WM_WINDOW_FOCUS_OUT:
		_finger = -1
	elif what == NOTIFICATION_VISIBILITY_CHANGED and not is_visible_in_tree():
		_finger = -1
