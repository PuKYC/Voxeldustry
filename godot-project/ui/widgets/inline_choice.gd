extends VBoxContainer
## A single choice list inside the surrounding scroll area, with no mouse-only popup.

signal item_selected(index: int)

var selected := -1
var _toggle := Button.new()
var _items := VBoxContainer.new()
var _labels := PackedStringArray()
var _placeholder := "请选择"


func _init() -> void:
	_configure_button(_toggle)
	_toggle.text = _placeholder
	_toggle.pressed.connect(func() -> void: _items.visible = not _items.visible)
	add_child(_toggle)
	_items.hide()
	add_child(_items)


func set_placeholder(text: String) -> void:
	_placeholder = text
	if selected < 0:
		_toggle.text = text


func add_item(text: String) -> void:
	var item := Button.new()
	_configure_button(item)
	item.text = text
	item.pressed.connect(_choose.bind(_labels.size()))
	_items.add_child(item)
	_labels.append(text)
	if selected < 0:
		select(0)


func item_count() -> int:
	return _labels.size()


func clear() -> void:
	_items.hide()
	for item in _items.get_children():
		_items.remove_child(item)
		item.queue_free()
	_labels.clear()
	selected = -1
	_toggle.text = _placeholder
	_toggle.disabled = true


func select(index: int) -> void:
	if index < 0 or index >= _labels.size():
		return
	selected = index
	_toggle.text = _labels[index] + "  ▾"
	_toggle.disabled = false


func _choose(index: int) -> void:
	select(index)
	_items.hide()
	_toggle.grab_focus()
	item_selected.emit(index)


func _configure_button(button: Button) -> void:
	button.mouse_filter = MOUSE_FILTER_PASS
	button.alignment = HORIZONTAL_ALIGNMENT_LEFT
	button.autowrap_mode = TextServer.AUTOWRAP_WORD_SMART
	button.custom_minimum_size.y = 48.0
