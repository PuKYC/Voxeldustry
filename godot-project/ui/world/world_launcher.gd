extends VBoxContainer
## 建档草稿只保存在面板内。打开现有世界只传存档路径，不传插件或参数。

signal launch_accepted
signal page_changed

const PARAM_PANEL := preload("res://ui/screens/param_panel.gd")
const COPY_CONFIG := preload("res://ui/world/world_copy_config.gd")
const INLINE_CHOICE := preload("res://ui/widgets/inline_choice.gd")
const TOUCH_LINE_EDIT := preload("res://ui/widgets/touch_line_edit.gd")
const ROW_HEIGHT := 52.0
const SLOT_ROOT := "user://worlds"
const MOD_ROOT := "user://mods"

var manager: Node
## 由宿主场景从 BevyClient 的导出值灌入，避免两处各写一份帧率。
var fixed_hz := 60.0
var runner_hz := 60.0
var slot_root := SLOT_ROOT
var mod_root := MOD_ROOT
var _slots := INLINE_CHOICE.new()
var _slot_paths := PackedStringArray()
var _home := VBoxContainer.new()
var _draft := VBoxContainer.new()
var _columns := BoxContainer.new()
var _name_input := TOUCH_LINE_EDIT.new()
var _survival := CheckBox.new()
var _custom_rules := false
var _rule_options: Dictionary = {}
var _rule_defaults: Dictionary = {}
var _rule_form := VBoxContainer.new()
var _rule_enabled := CheckBox.new()
var _rule_inputs: Dictionary = {}
var _rule_reset := Button.new()
var _details_toggle := CheckBox.new()
var _details := Label.new()
var _preview := Label.new()
var _schema_valid := false
var _options := VBoxContainer.new()
var _empty_packages := Label.new()
var _new := Button.new()
var _panel := PARAM_PANEL.new()
var _error := Label.new()
var _load := Button.new()
var _copy := Button.new()
var _copy_source := ""
var _copy_notice := Label.new()
var _checks: Dictionary = {}
var _draft_values: Dictionary = {}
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
	_configure_button(_copy, "复制所选配置到新世界", _begin_copy)
	_home.add_child(_copy)
	_configure_button(_new, "新建世界", _begin_create)
	_home.add_child(_new)
	add_child(_draft)
	_draft.add_theme_constant_override("separation", 12)
	_copy_notice.autowrap_mode = TextServer.AUTOWRAP_WORD_SMART
	_draft.add_child(_copy_notice)
	_name_input.placeholder_text = "世界名称"
	_name_input.max_length = 64
	_name_input.custom_minimum_size.y = ROW_HEIGHT
	_draft.add_child(_name_input)
	# Keep both panes in a single touch scroll area at either width.
	_columns.vertical = true
	_columns.add_theme_constant_override("separation", 20)
	_draft.add_child(_columns)
	var packages := VBoxContainer.new()
	packages.size_flags_horizontal = SIZE_EXPAND_FILL
	packages.add_theme_constant_override("separation", 8)
	_columns.add_child(packages)
	_survival.text = "启用生存玩法"
	_survival.autowrap_mode = TextServer.AUTOWRAP_WORD_SMART
	_survival.mouse_filter = MOUSE_FILTER_PASS
	_survival.custom_minimum_size.y = ROW_HEIGHT
	_survival.toggled.connect(func(_enabled: bool): _refresh_preview(_selection()))
	packages.add_child(_survival)
	packages.add_child(_rule_form)
	_rule_form.add_theme_constant_override("separation", 8)
	_rule_enabled.text = "启用饥饿扣血"
	_rule_enabled.custom_minimum_size.y = ROW_HEIGHT
	_rule_enabled.mouse_filter = MOUSE_FILTER_PASS
	_rule_enabled.autowrap_mode = TextServer.AUTOWRAP_WORD_SMART
	_rule_enabled.toggled.connect(_set_rule_value.bind("enabled"))
	_rule_form.add_child(_rule_enabled)
	_add_rule_input("interval_ticks", tr("扣血周期（固定步）"))
	_add_rule_input("damage_amount", tr("每次伤害"))
	_configure_button(_rule_reset, "恢复插件默认值", _reset_rules)
	_rule_form.add_child(_rule_reset)
	_preview.autowrap_mode = TextServer.AUTOWRAP_WORD_SMART
	packages.add_child(_preview)
	_details_toggle.text = "显示规则来源与插件依赖"
	_details_toggle.custom_minimum_size.y = ROW_HEIGHT
	_details_toggle.autowrap_mode = TextServer.AUTOWRAP_WORD_SMART
	_details_toggle.mouse_filter = MOUSE_FILTER_PASS
	_details_toggle.toggled.connect(_details.set_visible)
	packages.add_child(_details_toggle)
	_details.autowrap_mode = TextServer.AUTOWRAP_WORD_SMART
	packages.add_child(_details)
	var title := Label.new()
	title.text = "游戏玩法插件（可选）"
	title.autowrap_mode = TextServer.AUTOWRAP_WORD_SMART
	title.add_theme_font_size_override("font_size", 24)
	packages.add_child(title)
	_empty_packages.text = "未安装玩法插件。仍可创建基础世界。"
	_empty_packages.autowrap_mode = TextServer.AUTOWRAP_WORD_SMART
	packages.add_child(_empty_packages)
	var hint := Label.new()
	hint.text = "不选插件即可创建基础世界。所选玩法插件和参数将随存档固定。"
	hint.autowrap_mode = TextServer.AUTOWRAP_WORD_SMART
	packages.add_child(hint)
	packages.add_child(_options)
	_panel.size_flags_horizontal = SIZE_EXPAND_FILL
	_panel.size_flags_stretch_ratio = 1.2
	_columns.add_child(_panel)
	_panel.place_actions_in(_draft)
	_panel.apply_button().text = "确认创建"
	_panel.close_button().text = "取消"
	_panel.apply_requested.connect(_create_selected)
	_panel.close_requested.connect(_cancel)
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
	var previous_source := _copy_source
	var return_focus := _draft.is_visible_in_tree() and get_viewport().gui_get_focus_owner() != null
	_draft.hide()
	_home.show()
	_set_error("")
	_name_input.clear()
	_copy_source = ""
	_copy_notice.hide()
	_copy_notice.text = ""
	_panel.apply_button().text = "确认创建"
	_survival.set_pressed_no_signal(false)
	_rule_options.clear()
	_rule_defaults.clear()
	_rule_form.hide()
	_details_toggle.set_pressed_no_signal(false)
	_details_toggle.hide()
	_details.hide()
	_details.text = ""
	_preview.hide()
	_preview.text = ""
	for check: CheckBox in _checks.values():
		_options.remove_child(check)
		check.queue_free()
	_checks.clear()
	_draft_values.clear()
	_panel.load_schema({"ok": true, "schema": []})
	_slots.clear()
	_slot_paths.clear()
	_add_slots(slot_root, "")
	# 旧入口接受自定义路径，只读枚举常见位置，不搬迁、不改写旧存档。
	if slot_root == SLOT_ROOT:
		_add_slots("user://saves", "saves/")
		_add_slots("user://", "")
	_load.disabled = _slot_paths.is_empty()
	_copy.disabled = _load.disabled
	if not previous_source.is_empty():
		for i in _slot_paths.size():
			if ProjectSettings.globalize_path(_slot_paths[i]) == previous_source:
				_slots.select(i)
				break
	if return_focus:
		if not previous_source.is_empty() and not _copy.disabled:
			_copy.grab_focus()
		else:
			_new.grab_focus()
	_reset_scroll()
	if was_creating:
		page_changed.emit()


func _add_slots(directory: String, prefix: String) -> void:
	if not DirAccess.dir_exists_absolute(directory):
		return
	for folder in DirAccess.get_directories_at(directory):
		var path := directory.path_join(folder)
		if FileAccess.file_exists(path.path_join("world.meta")):
			_slots.add_item(prefix + folder)
			_slot_paths.append(path)


func _api(method: StringName) -> bool:
	if manager != null and manager.has_method(method):
		return true
	_set_error("游戏扩展缺少 %s，请检查扩展版本。" % method)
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
	_set_error("操作失败：" + ("；".join(messages) if not messages.is_empty() else "扩展没有返回有效结果。"))
	return false


func _begin_copy() -> void:
	if _busy or not _home.visible or _slots.selected < 0:
		return
	var source := ProjectSettings.globalize_path(_slot_paths[_slots.selected])
	var config := COPY_CONFIG.new()
	var message := config.read_slot(manager, source)
	if not message.is_empty():
		_set_error(message)
		return
	_begin_create(config, source)


func _begin_create(config: COPY_CONFIG = null, source := "") -> void:
	if _busy or not _home.visible:
		return
	_set_error("")
	if not _api(&"get_world_plugin_options") or not _api(&"get_world_param_schema") or not _scan():
		return
	var catalog: Variant = manager.call("get_world_plugin_options")
	if not catalog is Array:
		_set_error("无法读取可用的玩法插件。")
		return
	for entry in catalog:
		if not entry is Dictionary or entry.get("kind") != "package":
			continue
		var id := String(entry.get("id", ""))
		if not id.begins_with("package:") or id == "package:" or _checks.has(id):
			continue
		var check := CheckBox.new()
		check.text = String(entry.get("label", id.trim_prefix("package:")))
		var deps := PackedStringArray()
		for dep: String in entry.get("requires", []):
			deps.append(dep.trim_prefix("package:"))
		if not deps.is_empty():
			check.text += " · 依赖：" + ", ".join(deps)
		check.autowrap_mode = TextServer.AUTOWRAP_WORD_SMART
		check.mouse_filter = MOUSE_FILTER_PASS
		check.custom_minimum_size.y = ROW_HEIGHT
		_options.add_child(check)
		_checks[id] = check
		check.toggled.connect(_refresh_schema)
	_empty_packages.visible = _checks.is_empty()
	_custom_rules = (manager.has_method(&"create_bevy_survival_world_with_options")
		and manager.has_method(&"preview_bevy_survival_with_options"))
	_survival.visible = _custom_rules or (manager.has_method(&"create_bevy_survival_world")
		and manager.has_method(&"preview_bevy_survival"))
	_options.visible = not _checks.is_empty()
	if config != null:
		_copy_source = source
		var message := _import_config(config)
		if not message.is_empty():
			_cancel()
			_set_error(message)
			return
		_copy_notice.text = tr("来源：%s。请输入新世界名称。原档不动，不迁移进度、地图或实体。") % source.get_file()
		_copy_notice.text += tr("\n复制玩法包选择和世界参数。")
		if not config.rules.is_empty():
			_copy_notice.text += tr("饥饿扣血的开关、周期、伤害按原档最终值填入，不保留覆盖来源。")
		_copy_notice.text += tr("使用当前插件版本和固定步长，重新生成规则，不复制种子或冻结的调度图。")
		_copy_notice.show()
		_panel.apply_button().text = "确认创建新世界"
	else:
		_refresh_schema()
	_home.hide()
	_draft.show()
	_reset_scroll()
	page_changed.emit()
	# Mobile users can scroll the options before opening the keyboard on purpose.
	if not OS.has_feature("mobile"):
		_name_input.grab_focus()


func _import_config(config: COPY_CONFIG) -> String:
	for id in config.packages:
		if not _checks.has(id):
			return tr("无法复制配置，缺少玩法插件：%s") % id
		_checks[id].set_pressed_no_signal(true)
	if not config.rules.is_empty():
		if not _custom_rules:
			return tr("当前扩展不支持复制生存规则。")
		_survival.set_pressed_no_signal(true)
		_rule_options = config.rules.duplicate()
	_refresh_schema()
	if not _schema_valid:
		return tr("无法读取原档插件的世界参数。")
	var rows := _panel.rows()
	for key in config.params:
		var saved: Dictionary = config.params[key]
		if not rows.has(key) or rows[key].entry.kind != saved.kind or (
				saved.kind == "fixed" and rows[key].entry.scale != saved.scale):
			return tr("原档参数与当前插件不兼容：%s") % key
		_panel.set_value(key, saved.value)
	# SpinBox 和枚举控件会自动限幅，不能把截断的值当作原配置。
	var values := _panel.collect_values()
	for key in config.params:
		if values[key] != config.params[key].value:
			return tr("原档参数超出当前插件范围：%s") % key
	return ""


func _selection() -> PackedStringArray:
	var selected := PackedStringArray()
	for id in _checks:
		if _checks[id].button_pressed:
			selected.append(id)
	return selected


func _refresh_schema(_toggled := false) -> void:
	# 选项组合暂时无效时仍保留本次草稿；提交时只取当前有效行。
	_draft_values.merge(_panel.collect_values(), true)
	var selection := _selection()
	var schema: Dictionary = manager.call("get_world_param_schema", selection)
	if schema.get("ok", false):
		schema = schema.duplicate()
		schema["schema"] = schema.get("schema", []).filter(func(e): return e.get("scope") == "world")
	var empty_message := "勾选玩法插件后，可在这里调整世界参数。"
	if _checks.is_empty():
		empty_message = "基础世界没有可调参数。"
	elif not selection.is_empty():
		empty_message = "所选玩法插件没有可调参数。"
	_panel.load_schema(schema, empty_message)
	for key in _panel.collect_values():
		if _draft_values.has(key):
			_panel.set_value(key, _draft_values[key])
	_schema_valid = not _panel.apply_button().disabled
	_rule_defaults.clear()
	_refresh_preview(selection)


func _add_rule_input(key: String, title: String) -> void:
	var label := Label.new()
	label.text = title
	label.autowrap_mode = TextServer.AUTOWRAP_WORD_SMART
	_rule_form.add_child(label)
	var spin := SpinBox.new()
	spin.custom_minimum_size.y = ROW_HEIGHT
	spin.mouse_filter = MOUSE_FILTER_PASS
	var editor := spin.get_line_edit()
	editor.set_script(TOUCH_LINE_EDIT)
	editor.virtual_keyboard_type = LineEdit.KEYBOARD_TYPE_NUMBER
	spin.value_changed.connect(_set_rule_value.bind(key))
	_rule_form.add_child(spin)
	_rule_inputs[key] = spin


func _set_rule_value(value: Variant, key: String) -> void:
	_rule_options[key] = value if key == "enabled" else int(value)
	_refresh_preview(_selection())


func _reset_rules() -> void:
	_rule_options.clear()
	_refresh_preview(_selection())


func _remember_defaults(result: Dictionary) -> void:
	for field in result.get("fields", []):
		if field.rule == "core:starvation":
			_rule_defaults[field.key] = field.value


func _show_rule_fields(result: Dictionary) -> void:
	var lines := PackedStringArray()
	for field in result.get("fields", []):
		var key := String(field.key)
		var value := str(field.value)
		if key == "enabled":
			value = tr("启用") if field.value else tr("关闭")
		lines.append(tr("%s.%s = %s\n来源：%s") % [field.rule, key, value, field.origin])
		if field.rule != "core:starvation":
			continue
		if key == "enabled":
			_rule_enabled.set_pressed_no_signal(bool(field.value))
			lines.append(tr("默认：%s") % (tr("启用") if _rule_defaults.get(key) else tr("关闭")))
		elif _rule_inputs.has(key):
			lines.append(tr("默认：%d · 范围：%d–%d") % [_rule_defaults.get(key, field.value), field.min, field.max])
			var spin: SpinBox = _rule_inputs[key]
			spin.set_block_signals(true)
			spin.max_value = field.max
			spin.min_value = field.min
			spin.value = field.value
			spin.set_block_signals(false)
	for dep in result.get("dependencies", []):
		var required := ", ".join(dep.requires) if not dep.requires.is_empty() else tr("无")
		lines.append(tr("%s · 依赖：%s") % [dep.id, required])
		if not dep.optional.is_empty():
			lines.append(tr("可选依赖：%s") % ", ".join(dep.optional))
	_details.text = "\n".join(lines)
	_details_toggle.visible = not lines.is_empty()
	_details.visible = _details_toggle.visible and _details_toggle.button_pressed
	_rule_reset.disabled = _rule_options.is_empty()
	_rule_form.show()


func _refresh_preview(selection: PackedStringArray) -> void:
	_panel.apply_button().disabled = not _schema_valid
	_preview.visible = _survival.button_pressed
	if not _survival.button_pressed or not _custom_rules:
		_rule_form.hide()
		_details_toggle.hide()
		_details.hide()
	if not _survival.button_pressed:
		return
	var result: Variant
	if _custom_rules:
		result = manager.call(&"preview_bevy_survival_with_options", selection, _rule_options)
	else:
		result = manager.call(&"preview_bevy_survival", selection)
	if not result is Dictionary or not result.get("ok", false):
		_rule_form.hide()
		_details_toggle.hide()
		_details.hide()
		var message := String(result.get("message", "")) if result is Dictionary else ""
		_preview.text = tr("生存预览失败：%s") % (message if not message.is_empty() else tr("扩展没有返回有效结果。"))
		_preview.add_theme_color_override("font_color", Color.SALMON)
		_panel.apply_button().disabled = true
		if _scroll != null:
			_scroll.ensure_control_visible.call_deferred(_preview)
		return
	if _custom_rules:
		if _rule_options.is_empty():
			_remember_defaults(result)
		elif _rule_defaults.is_empty():
			# 切换插件且保留手动覆盖时，单独读取新组合的默认值。
			var defaults: Variant = manager.call(&"preview_bevy_survival_with_options", selection, {})
			if defaults is Dictionary and defaults.get("ok", false):
				_remember_defaults(defaults)
		_show_rule_fields(result)
	_preview.remove_theme_color_override("font_color")
	_preview.text = tr("生存规则：%d 条 · %d 个批次\n调度图指纹：%s") % [
		result.rules, result.batches, result.fingerprint]


func _create_selected() -> void:
	var method := &"create_bevy_survival_world" if _survival.button_pressed else &"create_bevy_world"
	var custom := _survival.button_pressed and _custom_rules
	if custom:
		method = &"create_bevy_survival_world_with_options"
	if _busy or not _draft.visible or _panel.apply_button().disabled or not _api(method):
		return
	var slot := _name_input.text.strip_edges()
	if slot.is_empty() or not slot.is_valid_filename() or slot.begins_with(".") or slot.ends_with("."):
		_set_error("请输入有效的世界名称（不能包含路径）。")
		return
	var path := ProjectSettings.globalize_path(slot_root.path_join(slot))
	if DirAccess.dir_exists_absolute(path) or FileAccess.file_exists(path):
		_set_error("名称已被使用；不会覆盖已有存档。")
		return
	if not _copy_source.is_empty() and (path == _copy_source or path.begins_with(_copy_source + "/")):
		_set_error("不能在原存档内创建新世界。")
		return
	if DirAccess.make_dir_recursive_absolute(ProjectSettings.globalize_path(slot_root)) != OK:
		_set_error("无法创建存档父目录。")
		return
	_busy = true
	var args := [fixed_hz, runner_hz, path, _selection(), _panel.collect_values()]
	if custom:
		args.append(_rule_options)
	_finish_launch(manager.callv(method, args))


func _load_selected() -> void:
	if _busy or not _home.visible or _slots.selected < 0 or not _api(&"load_bevy_world") or not _scan():
		return
	var path := ProjectSettings.globalize_path(_slot_paths[_slots.selected])
	_busy = true
	_finish_launch(manager.call("load_bevy_world", fixed_hz, runner_hz, path))


func _finish_launch(result: Variant) -> void:
	if not _accepted(result):
		_busy = false
		return
	launch_accepted.emit()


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
