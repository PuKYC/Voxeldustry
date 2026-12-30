extends VBoxContainer
## 世界列表与命名新建。列表只扫描 user:// 下独立 *.save 文件；
## 启动交给 BevyClient.start_world：空数组新建，非空恢复。

signal launch_accepted(save_path: String)
signal page_changed

const INLINE_CHOICE := preload("res://ui/widgets/inline_choice.gd")
const TOUCH_LINE_EDIT := preload("res://ui/widgets/touch_line_edit.gd")
const ROW_HEIGHT := 52.0
const SAVE_ROOT := "user://worlds"
const SAVE_EXT := ".save"
## 与 game-engine::snapshot::MAX_ENCODED_BYTES 一致（1 MiB）。
const MAX_SAVE_BYTES := 1048576

var client
var save_root := SAVE_ROOT
var _slots := INLINE_CHOICE.new()
var _slot_paths := PackedStringArray()
var _home := VBoxContainer.new()
var _draft := VBoxContainer.new()
var _columns := BoxContainer.new()
var _form_pane := VBoxContainer.new()
var _info_pane := VBoxContainer.new()
var _name_input := TOUCH_LINE_EDIT.new()
var _new := Button.new()
var _load := Button.new()
var _confirm := Button.new()
var _cancel_button := Button.new()
var _actions := HBoxContainer.new()
var _error := Label.new()
var _busy := false
@onready var _scroll := get_parent() as TouchScrollContainer


func _ready() -> void:
	add_theme_constant_override("separation", 12)
	var heading := Label.new()
	heading.text = "Voxeldustry · 世界"
	heading.autowrap_mode = TextServer.AUTOWRAP_WORD_SMART
	heading.add_theme_font_size_override("font_size", 32)
	add_child(heading)
	add_child(_home)
	_home.add_theme_constant_override("separation", 8)
	_slots.set_placeholder("暂无存档")
	_home.add_child(_slots)
	_configure_button(_load, "加载所选存档", _load_selected)
	_home.add_child(_load)
	_configure_button(_new, "新建世界", _begin_create)
	_home.add_child(_new)
	add_child(_draft)
	_draft.add_theme_constant_override("separation", 12)
	var draft_title := Label.new()
	draft_title.text = "新建世界"
	draft_title.autowrap_mode = TextServer.AUTOWRAP_WORD_SMART
	draft_title.add_theme_font_size_override("font_size", 24)
	_draft.add_child(draft_title)
	_columns.vertical = true
	_columns.add_theme_constant_override("separation", 20)
	_draft.add_child(_columns)
	_form_pane.size_flags_horizontal = SIZE_EXPAND_FILL
	_form_pane.add_theme_constant_override("separation", 8)
	_columns.add_child(_form_pane)
	var name_label := Label.new()
	name_label.text = "世界名称"
	name_label.autowrap_mode = TextServer.AUTOWRAP_WORD_SMART
	_form_pane.add_child(name_label)
	_name_input.placeholder_text = "世界名称"
	_name_input.max_length = 64
	_name_input.custom_minimum_size.y = ROW_HEIGHT
	_form_pane.add_child(_name_input)
	var hint := Label.new()
	hint.text = "每个世界保存为独立的 .save 文件，不会覆盖已有存档。"
	hint.autowrap_mode = TextServer.AUTOWRAP_WORD_SMART
	_form_pane.add_child(hint)
	_info_pane.size_flags_horizontal = SIZE_EXPAND_FILL
	_info_pane.add_theme_constant_override("separation", 8)
	_columns.add_child(_info_pane)
	var info_title := Label.new()
	info_title.text = "说明"
	info_title.autowrap_mode = TextServer.AUTOWRAP_WORD_SMART
	info_title.add_theme_font_size_override("font_size", 24)
	_info_pane.add_child(info_title)
	var info := Label.new()
	info.text = "返回世界列表或关闭窗口前会先保存当前世界；保存失败会留在游戏并允许重试。"
	info.autowrap_mode = TextServer.AUTOWRAP_WORD_SMART
	_info_pane.add_child(info)
	_actions.add_theme_constant_override("separation", 8)
	_configure_button(_confirm, "确认创建", _create_selected)
	_confirm.size_flags_horizontal = SIZE_EXPAND_FILL
	_actions.add_child(_confirm)
	_configure_button(_cancel_button, "取消", _cancel)
	_cancel_button.size_flags_horizontal = SIZE_EXPAND_FILL
	_actions.add_child(_cancel_button)
	_draft.add_child(_actions)
	_error.autowrap_mode = TextServer.AUTOWRAP_WORD_SMART
	_error.add_theme_color_override("font_color", Color.SALMON)
	add_child(_error)
	# Leave the last action clear of the scroll clip at fractional menu scales.
	var bottom_space := Control.new()
	bottom_space.custom_minimum_size.y = 8.0
	bottom_space.mouse_filter = MOUSE_FILTER_IGNORE
	add_child(bottom_space)
	_cancel()


func is_creating() -> bool:
	return _draft.visible


func set_wide_layout(wide: bool) -> void:
	_columns.vertical = not wide


func _configure_button(button: Button, text: String, action: Callable) -> void:
	button.text = text
	button.mouse_filter = MOUSE_FILTER_PASS
	button.custom_minimum_size.y = ROW_HEIGHT
	button.pressed.connect(action)


func _cancel() -> void:
	if _busy:
		return
	var was_creating := is_creating()
	var return_focus := _draft.is_visible_in_tree() and get_viewport().gui_get_focus_owner() != null
	_draft.hide()
	_home.show()
	_set_error("")
	_name_input.clear()
	_refresh_saves()
	if return_focus:
		_new.grab_focus()
	_reset_scroll()
	if was_creating:
		page_changed.emit()


func _refresh_saves() -> void:
	_slots.clear()
	_slot_paths.clear()
	if save_root.begins_with("user://") and not ".." in save_root \
			and DirAccess.dir_exists_absolute(save_root):
		var files := PackedStringArray()
		for file in DirAccess.get_files_at(save_root):
			if file.get_extension().to_lower() == "save":
				files.append(file)
		files.sort()
		for file in files:
			_slots.add_item(file.get_basename())
			_slot_paths.append(save_root.path_join(file))
	_load.disabled = _slot_paths.is_empty()


func _require_client(method: StringName) -> bool:
	if client != null and client.has_method(method):
		return true
	_set_error("游戏客户端缺少 %s，请检查版本。" % method)
	return false


func _ensure_save_root() -> bool:
	if not save_root.begins_with("user://") or ".." in save_root or save_root.get_file().is_empty():
		_set_error("存档目录必须位于 user:// 下。")
		return false
	if DirAccess.make_dir_recursive_absolute(ProjectSettings.globalize_path(save_root)) != OK:
		_set_error("无法创建存档目录。")
		return false
	return true


func _begin_create() -> void:
	if _busy or not _home.visible:
		return
	_set_error("")
	_name_input.clear()
	_home.hide()
	_draft.show()
	_reset_scroll()
	page_changed.emit()
	# Mobile users can scroll before opening the keyboard on purpose.
	if not OS.has_feature("mobile"):
		_name_input.grab_focus()


func _valid_name(slot: String) -> bool:
	return not slot.is_empty() and slot.length() <= 64 and slot.is_valid_filename() and not ".." in slot \
		and not slot.begins_with(".") and not slot.ends_with(".")


func _create_selected() -> void:
	if _busy or not _draft.visible or not _require_client(&"start_world"):
		return
	var slot := _name_input.text.strip_edges()
	if not _valid_name(slot):
		_set_error("请输入有效的世界名称（不能包含路径，且不能以点开头或结尾）。")
		return
	if not save_root.begins_with("user://") or ".." in save_root:
		_set_error("存档目录必须位于 user:// 下。")
		return
	var path := save_root.path_join(slot + SAVE_EXT)
	if FileAccess.file_exists(path) or DirAccess.dir_exists_absolute(path):
		_set_error("名称已被使用；不会覆盖已有存档。")
		return
	if not _ensure_save_root():
		return
	_busy = true
	if not client.start_world():
		_busy = false
		if _error.text.is_empty():
			_set_error("无法创建世界。")
		return
	_set_error("")
	launch_accepted.emit(path)


func _load_selected() -> void:
	if _busy or not _home.visible or _slots.selected < 0 \
			or _slots.selected >= _slot_paths.size() or not _require_client(&"start_world"):
		return
	var path := _slot_paths[_slots.selected]
	var file := FileAccess.open(path, FileAccess.READ)
	if file == null:
		_set_error("无法打开存档文件。")
		_refresh_saves()
		return
	var length := file.get_length()
	if length <= 0:
		file.close()
		_set_error("存档文件为空，无法读取。")
		return
	if length > MAX_SAVE_BYTES:
		file.close()
		_set_error("存档文件超过大小上限（%d 字节）。" % MAX_SAVE_BYTES)
		return
	var data := file.get_buffer(int(length))
	file.close()
	if data.size() != int(length) or data.is_empty() or data.size() > MAX_SAVE_BYTES:
		_set_error("存档文件读取不完整。")
		return
	_busy = true
	if not client.start_world(data):
		_busy = false
		if _error.text.is_empty():
			_set_error("无法读取存档。")
		return
	_set_error("")
	launch_accepted.emit(path)


func start_failed(message: String = "") -> void:
	_busy = false
	if not message.is_empty():
		_set_error(message)


func _set_error(message: String) -> void:
	_error.text = message
	_error.visible = not message.is_empty()
	if _error.visible and _scroll != null:
		_scroll.ensure_control_visible.call_deferred(_error)


func _reset_scroll() -> void:
	if _scroll != null:
		_scroll.reset_touch_scroll()
		_scroll.scroll_vertical = 0


func _unhandled_input(event: InputEvent) -> void:
	if is_visible_in_tree() and _draft.visible and event.is_action_pressed("ui_cancel"):
		_cancel()
		get_viewport().set_input_as_handled()


func _notification(what: int) -> void:
	if what == NOTIFICATION_WM_GO_BACK_REQUEST and _draft.is_visible_in_tree():
		_cancel()
