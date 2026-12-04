extends ColorRect
## Scale only the menu; the gameplay viewport and HUD keep their own scale.

const WORLD_LAUNCHER := preload("res://ui/world/world_launcher.gd")
const MOBILE_SHORT_SIDE := 390.0
const SINGLE_COLUMN_MAX_WIDTH := 640.0
const TWO_COLUMN_MIN_WIDTH := 620.0
const TWO_COLUMN_MAX_WIDTH := 920.0
const GUTTER := 16.0

@onready var scroll: TouchScrollContainer = $Scroll
@onready var launcher: WORLD_LAUNCHER = $Scroll/Launcher
var _mobile := OS.has_feature("mobile")
var _last_usable := Rect2()


func _ready() -> void:
	resized.connect(_update_layout)
	visibility_changed.connect(_on_visibility_changed)
	launcher.page_changed.connect(_on_page_changed)
	_on_visibility_changed()


func _on_page_changed() -> void:
	_layout(_last_usable)


func _on_visibility_changed() -> void:
	set_process(_mobile and is_visible_in_tree())
	if is_visible_in_tree():
		_update_layout()


func _process(_delta: float) -> void:
	# Android may report the safe area after the resize; the keyboard can open
	# or close without resizing the viewport at all.
	var usable := _usable_rect()
	if usable != _last_usable:
		_layout(usable)


func _update_layout() -> void:
	_layout(_usable_rect())


func _usable_rect() -> Rect2:
	var whole := Rect2(Vector2.ZERO, size)
	if not _mobile:
		return whole
	var pixels := Vector2(DisplayServer.window_get_size())
	if pixels.x <= 0.0 or pixels.y <= 0.0:
		return whole
	var window_rect := Rect2(Vector2.ZERO, pixels)
	var usable := window_rect.intersection(Rect2(DisplayServer.get_display_safe_area()))
	if not usable.has_area():
		usable = window_rect
	var keyboard := DisplayServer.virtual_keyboard_get_height()
	if keyboard > 0:
		# Bound by the IME top, rather than subtracting the height twice if
		# Android has already resized the window above it.
		var keyboard_top := DisplayServer.screen_get_size().y - keyboard
		if keyboard_top > usable.position.y:
			usable.end.y = minf(usable.end.y, keyboard_top)
	var to_units := size / pixels
	return Rect2(usable.position * to_units, usable.size * to_units)


func _layout(usable: Rect2) -> void:
	_last_usable = usable
	var ui_scale := 1.0
	if _mobile:
		ui_scale = maxf(1.0, minf(size.x, size.y) / MOBILE_SHORT_SIDE)
	var pad := GUTTER * ui_scale
	var inner := usable.grow(-pad)
	var available_width := maxf(1.0, inner.size.x / ui_scale)
	var wide := launcher.is_creating() and available_width >= TWO_COLUMN_MIN_WIDTH
	launcher.set_wide_layout(wide)
	var width := minf(available_width, TWO_COLUMN_MAX_WIDTH if wide else SINGLE_COLUMN_MAX_WIDTH)
	scroll.scale = Vector2.ONE * ui_scale
	scroll.size = Vector2(width, maxf(1.0, inner.size.y / ui_scale))
	scroll.position = Vector2(usable.get_center().x - width * ui_scale * 0.5, inner.position.y)
	var focused := get_viewport().gui_get_focus_owner()
	if focused != null and scroll.is_ancestor_of(focused):
		scroll.ensure_control_visible.call_deferred(focused)
