extends VBoxContainer
## 建档草稿只保存在面板内。打开现有世界只传存档路径，不传插件或参数。

signal launch_accepted

const PARAM_PANEL := preload("res://ui/screens/param_panel.gd")
const SLOT_ROOT := "user://worlds"
const MOD_ROOT := "user://mods"

var manager: Node
## 由宿主场景从 BevyClient 的导出值灌入，避免两处各写一份帧率。
var fixed_hz := 60.0
var runner_hz := 60.0
var slot_root := SLOT_ROOT
var mod_root := MOD_ROOT
var _slots := OptionButton.new()
var _home := VBoxContainer.new()
var _draft := VBoxContainer.new()
var _name_input := LineEdit.new()
var _options := VBoxContainer.new()
var _panel := PARAM_PANEL.new()
var _error := Label.new()
var _load := Button.new()
var _checks: Dictionary = {}
var _draft_values: Dictionary = {}
var _busy := false


func _ready() -> void:
	add_theme_constant_override("separation", 12)
	var heading := Label.new()
	heading.text = "Voxeldustry · 世界"
	heading.add_theme_font_size_override("font_size", 32)
	add_child(heading)
	add_child(_home)
	_home.add_child(_slots)
	_load.text = "加载所选存档"
	_load.pressed.connect(_load_selected)
	_home.add_child(_load)
	var new_button := Button.new()
	new_button.text = "新建世界…"
	new_button.pressed.connect(_begin_create)
	_home.add_child(new_button)
	add_child(_draft)
	_draft.add_child(_name_input)
	_name_input.placeholder_text = "新存档名称"
	_name_input.max_length = 64
	var hint := Label.new()
	hint.text = "选择插件和世界参数。创建后配置将随此存档固定。"
	_draft.add_child(hint)
	_draft.add_child(_options)
	_draft.add_child(_panel)
	_panel.apply_button().text = "确认创建"
	_panel.close_button().text = "取消"
	_panel.apply_requested.connect(_create_selected)
	_panel.close_requested.connect(_cancel)
	_error.autowrap_mode = TextServer.AUTOWRAP_WORD_SMART
	_error.add_theme_color_override("font_color", Color.SALMON)
	add_child(_error)
	_cancel()


func _cancel() -> void:
	if _busy:
		return
	_draft.hide()
	_home.show()
	_error.text = ""
	_name_input.clear()
	for child in _options.get_children():
		_options.remove_child(child)
		child.queue_free()
	_checks.clear()
	_draft_values.clear()
	_panel.load_schema({"ok": true, "schema": []})
	_slots.clear()
	_add_slots(slot_root, "")
	# 旧入口接受自定义路径，只读枚举常见位置，不搬迁、不改写旧存档。
	if slot_root == SLOT_ROOT:
		_add_slots("user://saves", "saves/")
		_add_slots("user://", "")
	_load.disabled = _slots.item_count == 0
	if _load.disabled:
		_slots.text = "暂无存档，请新建世界"


func _add_slots(directory: String, prefix: String) -> void:
	if not DirAccess.dir_exists_absolute(directory):
		return
	for folder in DirAccess.get_directories_at(directory):
		var path := directory.path_join(folder)
		if FileAccess.file_exists(path.path_join("world.meta")):
			_slots.add_item(prefix + folder)
			_slots.set_item_metadata(_slots.item_count - 1, path)


func _api(method: StringName) -> bool:
	if manager != null and manager.has_method(method):
		return true
	_error.text = "游戏扩展缺少 %s，请检查扩展版本。" % method
	return false


func _scan() -> bool:
	# 不存在的目录也交给扫描器，清空此前已删除的目录包。
	if not _api(&"scan_mod_packages"):
		return false
	return _accepted(manager.call("scan_mod_packages", ProjectSettings.globalize_path(mod_root)))


func _accepted(result: Variant) -> bool:
	if result is Dictionary and result.get("ok", false):
		return true
	var messages := PackedStringArray()
	if result is Dictionary:
		for item in result.get("errors", []):
			if item is Dictionary:
				messages.append("%s: %s" % [item.get("code", ""), item.get("message", "")])
			else:
				messages.append(str(item))
	_error.text = "操作失败：" + ("；".join(messages) if not messages.is_empty() else "扩展没有返回有效结果。")
	return false


func _begin_create() -> void:
	if _busy or not _home.visible:
		return
	_error.text = ""
	if not _api(&"get_world_plugin_options") or not _api(&"get_world_param_schema") or not _scan():
		return
	var catalog: Variant = manager.call("get_world_plugin_options")
	if not catalog is Array or catalog.is_empty():
		_error.text = "无法读取可用插件。"
		return
	for entry: Dictionary in catalog:
		var id := String(entry["id"])
		var check := CheckBox.new()
		var required := bool(entry.get("required", false))
		check.text = String(entry.get("label", id)) + ("（必需）" if required else "")
		var deps := PackedStringArray(entry.get("requires", []))
		if not deps.is_empty():
			check.text += " · 依赖：" + ", ".join(deps)
		check.disabled = required
		check.button_pressed = required or bool(entry.get("selected_by_default", false))
		_options.add_child(check)
		_checks[id] = check
		check.toggled.connect(_refresh_schema)
	_home.hide()
	_draft.show()
	_name_input.grab_focus()
	_refresh_schema()


func _selection() -> PackedStringArray:
	var selected := PackedStringArray()
	for id in _checks:
		if _checks[id].button_pressed:
			selected.append(id)
	return selected


func _refresh_schema(_toggled := false) -> void:
	# 选项组合暂时无效时仍保留本次草稿；提交时只取当前有效行。
	_draft_values.merge(_panel.collect_values(), true)
	var schema: Dictionary = manager.call("get_world_param_schema", _selection())
	if schema.get("ok", false):
		schema = schema.duplicate()
		schema["schema"] = schema.get("schema", []).filter(func(e): return e.get("scope") == "world")
	_panel.load_schema(schema)
	for key in _panel.collect_values():
		if _draft_values.has(key):
			_panel.set_value(key, _draft_values[key])


func _create_selected() -> void:
	if _busy or not _draft.visible or _panel.apply_button().disabled or not _api(&"create_bevy_world"):
		return
	var slot := _name_input.text.strip_edges()
	if slot.is_empty() or not slot.is_valid_filename() or slot.begins_with(".") or slot.ends_with("."):
		_error.text = "请输入有效的存档名称（不能包含路径）。"
		return
	var path := ProjectSettings.globalize_path(slot_root.path_join(slot))
	if DirAccess.dir_exists_absolute(path) or FileAccess.file_exists(path):
		_error.text = "名称已被使用；不会覆盖已有存档。"
		return
	if DirAccess.make_dir_recursive_absolute(ProjectSettings.globalize_path(slot_root)) != OK:
		_error.text = "无法创建存档父目录。"
		return
	_busy = true
	var result: Variant = manager.call("create_bevy_world", fixed_hz, runner_hz, path, _selection(), _panel.collect_values())
	_finish_launch(result)


func _load_selected() -> void:
	if _busy or not _home.visible or _slots.selected < 0 or not _api(&"load_bevy_world") or not _scan():
		return
	var path := ProjectSettings.globalize_path(String(_slots.get_item_metadata(_slots.selected)))
	_busy = true
	_finish_launch(manager.call("load_bevy_world", fixed_hz, runner_hz, path))


func _finish_launch(result: Variant) -> void:
	if not _accepted(result):
		_busy = false
		return
	launch_accepted.emit()


func _unhandled_key_input(event: InputEvent) -> void:
	if is_visible_in_tree() and _draft.visible and event.is_action_pressed("ui_cancel"):
		_cancel()
		get_viewport().set_input_as_handled()
