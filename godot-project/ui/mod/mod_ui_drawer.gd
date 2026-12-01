class_name ModUiDrawer
extends Control
## More 面板不暂停玩法：只屏蔽物理游戏输入，动作控件仍走独立语义输入源。

signal close_requested
signal pin_requested(id: String)

const ROW_HEIGHT := 64.0
const MAX_WIDTH := 680.0

var _margins: MarginContainer
var _close: Button
var _scroll: TouchScrollContainer
var _rows: VBoxContainer
var _meters: Array[Dictionary] = []
var _controls: Dictionary = {}


func _ready() -> void:
	mouse_filter = Control.MOUSE_FILTER_STOP
	var shade := ColorRect.new()
	shade.color = Color(0.03, 0.05, 0.08, 0.74)
	shade.mouse_filter = Control.MOUSE_FILTER_IGNORE
	add_child(shade)
	shade.set_anchors_and_offsets_preset(PRESET_FULL_RECT)
	_build_panel()
	resized.connect(refresh_insets)
	refresh_insets()
	hide()


func _build_panel() -> void:
	_margins = MarginContainer.new()
	add_child(_margins)
	_margins.set_anchors_and_offsets_preset(PRESET_FULL_RECT)
	var panel := PanelContainer.new()
	_margins.add_child(panel)
	var padding := MarginContainer.new()
	for side in ["left", "top", "right", "bottom"]:
		padding.add_theme_constant_override("margin_" + side, 14)
	panel.add_child(padding)
	var stack := VBoxContainer.new()
	stack.add_theme_constant_override("separation", 10)
	padding.add_child(stack)
	var title := Label.new()
	title.text = "Mods"
	stack.add_child(title)
	_scroll = TouchScrollContainer.new()
	_scroll.name = "ContentScroll"
	_scroll.horizontal_scroll_mode = ScrollContainer.SCROLL_MODE_DISABLED
	_scroll.size_flags_vertical = SIZE_EXPAND_FILL
	_scroll.follow_focus = true
	stack.add_child(_scroll)
	_rows = VBoxContainer.new()
	_rows.mouse_filter = MOUSE_FILTER_IGNORE
	_rows.size_flags_horizontal = SIZE_EXPAND_FILL
	_rows.add_theme_constant_override("separation", 10)
	_scroll.add_child(_rows)
	_close = Button.new()
	_close.name = "Close"
	_close.text = "Back"
	_close.custom_minimum_size.y = ROW_HEIGHT
	_close.pressed.connect(close_requested.emit)
	stack.add_child(_close)


func refresh_insets() -> void:
	if _margins == null:
		return
	var inset := UiState.safe_insets
	var extra := maxf(12.0, (size.x - inset.x - inset.z - MAX_WIDTH) * 0.5)
	_margins.add_theme_constant_override("margin_left", roundi(inset.x + extra))
	_margins.add_theme_constant_override("margin_right", roundi(inset.z + extra))
	_margins.add_theme_constant_override("margin_top", roundi(inset.y + 12.0))
	_margins.add_theme_constant_override("margin_bottom", roundi(inset.w + 12.0))


func open() -> void:
	show()
	_scroll.scroll_vertical = 0
	_close.grab_focus()


func close() -> void:
	release_controls()
	hide()


func release_controls() -> void:
	for row: Dictionary in _controls.values():
		row.button.release()


func set_catalog(catalog: Dictionary, sink: Object) -> void:
	close()
	for child in _rows.get_children():
		_rows.remove_child(child)
		child.queue_free()
	_meters.clear()
	_controls.clear()
	for entry: Dictionary in catalog.status:
		_append_meter(entry)
	for entry: Dictionary in catalog.actions:
		_append_control(entry, sink)


func refresh(entity: EntityData, present: int, available: int, pinned: String) -> void:
	for row in _meters:
		var value: Variant = ModUiCatalog.read_field(entity, row.data.field)
		row.label.text = row.data.label + "   " + ("%d / %d" % [value, row.data.max] if value is int else "—")
		row.bar.value = clampi(value, 0, row.data.max) if value is int else 0
	for row: Dictionary in _controls.values():
		var exists: bool = (present & int(row.data.mask)) != 0
		var can_press: bool = exists and (available & int(row.data.mask)) != 0
		row.button.set_channel_state(true, can_press)
		var active: Variant = ModUiCatalog.read_field(entity, row.data.state)
		row.button.set_active(active is bool and active == true)
		row.pin.text = "Unpin" if row.data.id == pinned else "Pin"
		row.label.text = _action_label(row.data, exists, can_press, active)


func _action_label(entry: Dictionary, exists: bool, available: bool, active: Variant) -> String:
	var label := "%s · %s" % [entry.mod_id, entry.label]
	if active is bool:
		label += " · On" if active else " · Off"
	if not exists:
		return label + " · Not equipped"
	if not available:
		return label + " · Unavailable"
	# Gameplay bindings are blocked in the drawer; focus and confirm the button instead.
	return label


func _append_meter(entry: Dictionary) -> void:
	var label := _label()
	_rows.add_child(label)
	var bar := ProgressBar.new()
	bar.custom_minimum_size.y = 12.0
	bar.max_value = entry.max
	bar.show_percentage = false
	bar.mouse_filter = Control.MOUSE_FILTER_IGNORE
	_rows.add_child(bar)
	_meters.append({"label": label, "bar": bar, "data": entry})


func _append_control(entry: Dictionary, sink: Object) -> void:
	var row := HBoxContainer.new()
	row.mouse_filter = MOUSE_FILTER_IGNORE
	_rows.add_child(row)
	var button := ActionButton.new()
	var verb := {"button": "Run", "hold": "Hold", "toggle": "Toggle"}
	button.configure({"action": entry.action, "mode": widget_mode(entry.mode), "label": verb[entry.mode]})
	button.apply_size(ROW_HEIGHT)
	button.set_virtual_input(sink)
	button.set_focusable(true)
	row.add_child(button)
	var label := _label()
	label.size_flags_horizontal = SIZE_EXPAND_FILL
	label.vertical_alignment = VERTICAL_ALIGNMENT_CENTER
	row.add_child(label)
	var pin := Button.new()
	pin.mouse_filter = MOUSE_FILTER_PASS
	pin.custom_minimum_size = Vector2(88.0, ROW_HEIGHT)
	pin.pressed.connect(func() -> void: pin_requested.emit(entry.id))
	row.add_child(pin)
	_controls[entry.id] = {"data": entry, "button": button, "label": label, "pin": pin}


static func widget_mode(declared: String) -> String:
	return "pulse" if declared == "button" else declared


static func _label() -> Label:
	var label := Label.new()
	label.text_overrun_behavior = TextServer.OVERRUN_TRIM_ELLIPSIS
	label.mouse_filter = Control.MOUSE_FILTER_IGNORE
	return label
