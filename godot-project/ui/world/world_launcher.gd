extends VBoxContainer
## 世界列表与命名新建。列表只扫描 user:// 下独立 *.save 清单文件；
## 读取经 world_save 校验并重组完整包，启动交给 BevyClient.start_world：
## 空数组新建，非空恢复。

signal launch_accepted(save_path: String)
## 调试世界启动：槽位位于隔离的 debug_save_root。
signal launch_debug_accepted(save_path: String)
signal page_changed

const INLINE_CHOICE := preload("res://ui/widgets/inline_choice.gd")
const TOUCH_LINE_EDIT := preload("res://ui/widgets/touch_line_edit.gd")
const WORLD_SAVE := preload("res://bevy_client/world_save.gd")
const ROW_HEIGHT := 52.0
const SAVE_ROOT := "user://worlds"
const SAVE_EXT := ".save"
const DEFAULT_WORLD_SEED := 0x00C0FFEE

## 新建世界默认追加的 API4 内容包目录；每个目录直接包含 mod.json。
@export var content_package_dirs: PackedStringArray = PackedStringArray()
## 开发模式开关：开启后新建世界使用隔离的调试槽位与调试参数。
@export var development_mode: bool = false

var client
var save_root := SAVE_ROOT
var debug_save_root := "user://debug_worlds"
var _slots := INLINE_CHOICE.new()
var _slot_paths := PackedStringArray()
var _home := VBoxContainer.new()
var _draft := VBoxContainer.new()
var _columns := BoxContainer.new()
var _form_pane := VBoxContainer.new()
var _info_pane := VBoxContainer.new()
var _name_input := TOUCH_LINE_EDIT.new()
var _seed_input := TOUCH_LINE_EDIT.new()
var _package_input := TOUCH_LINE_EDIT.new()
var _new := Button.new()
var _dev_toggle := CheckButton.new()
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
	_dev_toggle.text = "开发模式（隔离调试世界）"
	_dev_toggle.button_pressed = development_mode
	_dev_toggle.custom_minimum_size.y = ROW_HEIGHT
	_dev_toggle.toggled.connect(_on_development_mode_toggled)
	_home.add_child(_dev_toggle)
	_refresh_development_mode_ui()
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
	var seed_label := Label.new()
	seed_label.text = "世界种子"
	seed_label.autowrap_mode = TextServer.AUTOWRAP_WORD_SMART
	_form_pane.add_child(seed_label)
	_seed_input.placeholder_text = "非负整数或 0x 十六进制"
	_seed_input.max_length = 20
	_seed_input.custom_minimum_size.y = ROW_HEIGHT
	_seed_input.text = _default_seed_text()
	_form_pane.add_child(_seed_input)
	var package_label := Label.new()
	package_label.text = "内容包目录（可选）"
	package_label.autowrap_mode = TextServer.AUTOWRAP_WORD_SMART
	_form_pane.add_child(package_label)
	_package_input.placeholder_text = "API4 包目录，多个用 ; 分隔"
	_package_input.max_length = 4096
	_package_input.custom_minimum_size.y = ROW_HEIGHT
	_package_input.text = _default_package_text()
	_form_pane.add_child(_package_input)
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
	_seed_input.text = _default_seed_text()
	_package_input.text = _default_package_text()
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


func _ensure_save_root(root: String = "") -> bool:
	var target := save_root if root.is_empty() else root
	if not target.begins_with("user://") or ".." in target or target.get_file().is_empty():
		_set_error("存档目录必须位于 user:// 下。")
		return false
	if DirAccess.make_dir_recursive_absolute(ProjectSettings.globalize_path(target)) != OK:
		_set_error("无法创建存档目录。")
		return false
	return true


func _on_development_mode_toggled(enabled: bool) -> void:
	if _busy:
		_dev_toggle.set_pressed_no_signal(development_mode)
		return
	development_mode = enabled
	_refresh_development_mode_ui()
	_sync_development_mode_to_client()


func _refresh_development_mode_ui() -> void:
	if _new != null:
		_new.text = "新建调试世界" if development_mode else "新建世界"


func _sync_development_mode_to_client() -> void:
	if client != null and client.has_method("set_development_mode"):
		client.set_development_mode(development_mode)


## 由世界场景在挂接 client 后同步开关状态。
func apply_development_mode_to_client() -> void:
	_sync_development_mode_to_client()


func _default_seed_text() -> String:
	return str(DEFAULT_WORLD_SEED)


func _default_package_text() -> String:
	return ";".join(content_package_dirs)


func _parse_seed(text: String) -> Dictionary:
	var raw := text.strip_edges()
	if raw.is_empty():
		return {"ok": false, "error": "请输入世界种子。"}
	var value := -1
	if raw.begins_with("0x") or raw.begins_with("0X"):
		var digits := raw.substr(2)
		if digits.is_empty() or digits.length() > 16 or not digits.is_valid_hex_number():
			return {"ok": false, "error": "世界种子格式无效（使用非负十进制或 0x 十六进制）。"}
		value = digits.hex_to_int()
	else:
		if raw.begins_with("-") or raw.begins_with("+") or not raw.is_valid_int() \
				or raw.length() > 19 \
				or (raw.length() == 19 and raw > "9223372036854775807"):
			return {"ok": false, "error": "世界种子格式无效（使用非负十进制或 0x 十六进制）。"}
		value = raw.to_int()
	if value < 0:
		return {"ok": false, "error": "世界种子必须是非负整数。"}
	return {"ok": true, "value": value}


func _content_packages() -> PackedStringArray:
	var packages := PackedStringArray()
	for part in _package_input.text.split(";", false):
		var path := part.strip_edges()
		if not path.is_empty():
			packages.append(path)
	return packages


func _begin_create() -> void:
	if _busy or not _home.visible:
		return
	_set_error("")
	_name_input.clear()
	_seed_input.text = _default_seed_text()
	_package_input.text = _default_package_text()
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
	var is_debug := development_mode
	var target_root := debug_save_root if is_debug else save_root
	if not target_root.begins_with("user://") or ".." in target_root:
		_set_error("存档目录必须位于 user:// 下。")
		return
	var path := target_root.path_join(slot + SAVE_EXT)
	if not is_debug and (FileAccess.file_exists(path) or DirAccess.dir_exists_absolute(path)):
		_set_error("名称已被使用；不会覆盖已有存档。")
		return
	var seed_parsed := _parse_seed(_seed_input.text)
	if not bool(seed_parsed.get("ok", false)):
		_set_error(String(seed_parsed.get("error", "世界种子无效。")))
		return
	if not _ensure_save_root(target_root):
		return
	_busy = true
	var options := {
		"seed": int(seed_parsed.get("value", DEFAULT_WORLD_SEED)),
		"packages": _content_packages(),
	}
	if is_debug:
		options["debug"] = true
	if not client.start_world(PackedByteArray(), options):
		_busy = false
		if _error.text.is_empty():
			_set_error("无法创建世界。")
		return
	_set_error("")
	if is_debug:
		launch_debug_accepted.emit(path)
	else:
		launch_accepted.emit(path)


func _load_selected() -> void:
	if _busy or not _home.visible or _slots.selected < 0 \
			or _slots.selected >= _slot_paths.size() or not _require_client(&"start_world"):
		return
	var path := _slot_paths[_slots.selected]
	var loaded: Dictionary = WORLD_SAVE.read_package(path)
	if not bool(loaded.get("ok", false)):
		_set_error(String(loaded.get("error", "无法读取存档。")))
		_refresh_saves()
		return
	var data: PackedByteArray = loaded.get("data", PackedByteArray())
	if data.is_empty():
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
