extends SceneTree
## In-memory bridge plus isolated user-data fixture. Never reads real slots or mods.

const LAUNCHER := preload("res://ui/world/world_launcher.gd")
const MENU := preload("res://ui/world/world_launcher_menu.tscn")
const PACKAGE := "package:extra"
const WITHOUT_PARAMS := "package:no_params"
var failures := PackedStringArray()


class FakeManager extends Node:
	var created: Array = []
	var loaded: Array = []
	var schema_calls := 0
	var scanned := PackedStringArray()
	var options := [
		{"id": "prediction", "kind": "profile"},
		{"id": "invalid", "kind": "package"},
		{"id": PACKAGE, "kind": "package"},
	]

	func scan_mod_packages(path: String) -> Dictionary:
		scanned.append(path)
		return {"ok": true}

	func get_world_plugin_options() -> Array:
		return options

	func get_world_param_schema(ids: PackedStringArray) -> Dictionary:
		schema_calls += 1
		var entries: Array = []
		if ids.has(PACKAGE):
			entries.append({"key": "extra.count", "kind": "int", "scope": "world", "min": 1, "max": 8, "default": 2})
			entries.append({"key": "extra.debug", "kind": "bool", "scope": "debug"})
		return {"ok": true, "schema": entries}

	func create_bevy_world(_f: float, _r: float, path: String, ids: PackedStringArray, params: Dictionary) -> Dictionary:
		created.append([path, ids, params])
		return {"ok": true}

	func load_bevy_world(_f: float, _r: float, path: String) -> Dictionary:
		loaded.append(path)
		return {"ok": false, "errors": [{"code": "save.missing", "message": "missing plugin"}]}


class SurvivalManager extends FakeManager:
	var previews: Array = []
	var survival_created: Array = []

	func preview_bevy_survival(ids: PackedStringArray) -> Dictionary:
		previews.append(ids)
		if ids.has(WITHOUT_PARAMS):
			return {"ok": false, "message": "rule conflict"}
		return {"ok": true, "rules": 3, "batches": 2, "fingerprint": "abcdef01".repeat(8)}

	func create_bevy_survival_world(f: float, r: float, path: String, ids: PackedStringArray, params: Dictionary) -> Dictionary:
		survival_created.append([f, r, path, ids, params])
		return {"ok": true}


class RuleManager extends SurvivalManager:
	func get_world_creation_config(path: String) -> Dictionary:
		var source := path.path_join("world.meta")
		if FileAccess.file_exists(source + ".recovered") or FileAccess.get_file_as_bytes(source).is_empty():
			return {"error": "原档校验失败"}
		return {"packages": PackedStringArray([PACKAGE]),
			"params": {"extra.count": {"kind": "int", "scale": 0, "value": 7}}, "rules": {}}

	func preview_bevy_survival_with_options(ids: PackedStringArray, options: Dictionary) -> Dictionary:
		if ids.has(WITHOUT_PARAMS):
			return {"ok": false, "message": "a/rules.json: $.overrides[0] 与 b/rules.json 冲突"}
		var result := preview_bevy_survival(ids)
		var defaults := {"enabled": true, "interval_ticks": 30 if ids.has(PACKAGE) else 60, "damage_amount": 1}
		var fields := []
		for key in defaults:
			fields.append({"rule": "core:starvation", "key": key, "value": int(options.get(key, defaults[key])),
				"origin": "建档配置" if options.has(key) else "rules.json: $.definitions[0]",
				"min": 1, "max": 3200})
		result.fields = fields
		result.dependencies = [{"id": "extra", "requires": PackedStringArray(["base"]),
			"optional": PackedStringArray(["effects"])}] if ids.has(PACKAGE) else []
		return result

	func create_bevy_survival_world_with_options(f: float, r: float, path: String, ids: PackedStringArray,
			params: Dictionary, options: Dictionary) -> Dictionary:
		survival_created.append([f, r, path, ids, params, options.duplicate()])
		return {"ok": true}


func _initialize() -> void:
	_run.call_deferred()


func _run() -> void:
	var base := ProjectSettings.globalize_path("user://launcher-check-%d-%d" % [OS.get_process_id(), Time.get_ticks_usec()])
	var existing := base.path_join("Existing")
	if DirAccess.make_dir_recursive_absolute(existing) != OK:
		push_error("cannot make isolated test fixture")
		quit(1)
		return
	var meta := FileAccess.open(existing.path_join("world.meta"), FileAccess.WRITE)
	if meta == null:
		quit(1)
		return
	meta.close()
	var mgr := FakeManager.new()
	var ui := LAUNCHER.new()
	ui.manager = mgr
	ui.slot_root = base
	ui.mod_root = base.path_join("no-mods")
	root.add_child(ui)
	ui._load.pressed.emit()
	check(mgr.scanned == PackedStringArray([ui.mod_root]), "missing package directory still refreshes catalog")
	check(mgr.loaded == [existing] and mgr.schema_calls == 0, "load uses only slot, never opens editor")
	check(ui._error.text.contains("save.missing"), "load errors are visible")
	ui._begin_create()
	check(not ui._survival.visible and not ui._preview.visible, "legacy bridge hides survival controls")
	check(ui._checks.keys() == [PACKAGE] and ui._selection().is_empty(),
		"only valid gameplay packages appear and none starts selected")
	ui._checks[PACKAGE].button_pressed = true
	ui._panel.set_value("extra.count", 7)
	ui._name_input.text = "Canceled"
	ui._panel.close_button().pressed.emit()
	check(mgr.created.is_empty() and not DirAccess.dir_exists_absolute(base.path_join("Canceled")), "cancel leaves no slot")
	mgr.options.append({"id": WITHOUT_PARAMS, "kind": "package"})
	ui._begin_create()
	check(ui._panel.collect_values().is_empty() and ui._name_input.text.is_empty(), "fresh draft has no prior values")
	ui._checks[WITHOUT_PARAMS].button_pressed = true
	check(ui._panel._empty_label.visible and ui._panel._empty_label.text.contains("没有可调参数")
		and not ui._panel.apply_button().disabled, "a selected pack without parameters shows an empty state and remains usable")
	ui._checks[WITHOUT_PARAMS].button_pressed = false
	ui._name_input.text = "../bad"
	ui._create_selected()
	ui._name_input.text = "Existing"
	ui._create_selected()
	check(mgr.created.is_empty(), "invalid and existing names cannot create")
	ui._name_input.text = "New"
	ui._checks[PACKAGE].button_pressed = true
	ui._panel.set_value("extra.count", 6)
	ui._checks[PACKAGE].button_pressed = false
	check(ui._panel.collect_values().is_empty(), "disabled package contributes no parameters")
	ui._checks[PACKAGE].button_pressed = true
	check(ui._panel.collect_values() == {"extra.count": 6}, "reselect restores only the world parameter draft")
	ui._panel.set_value("extra.count", 5)
	ui._panel.apply_button().pressed.emit()
	ui._create_selected()
	check(mgr.created.size() == 1, "confirm is single shot")
	if mgr.created.size() == 1:
		check(mgr.created[0] == [base.path_join("New"), PackedStringArray([PACKAGE]), {"extra.count": 5}], "only selected plugins and world values go to create")
	check(not DirAccess.dir_exists_absolute(base.path_join("New")), "only the backend may reserve the actual slot")
	ui.free()
	mgr.free()
	_check_survival(base)
	_check_rule_options(base)
	_check_copy(base, existing)
	await _check_mobile(base)
	DirAccess.remove_absolute(existing.path_join("world.meta"))
	DirAccess.remove_absolute(existing)
	DirAccess.remove_absolute(base)
	for failure in failures:
		push_error(failure)
	print("world_launcher_check: %d failures" % failures.size())
	quit(0 if failures.is_empty() else 1)


func _check_copy(base: String, existing: String) -> void:
	var mgr := RuleManager.new()
	var ui := LAUNCHER.new()
	ui.slot_root = base.path_join("empty")
	ui.mod_root = base.path_join("no-mods")
	root.add_child(ui)
	ui.manager = mgr # The host injects its manager after the launcher is ready.
	check(ui._copy.visible and ui._copy.disabled, "copy requires a source slot")
	ui.slot_root = base
	ui._cancel()
	check(not ui._copy.disabled, "an existing slot enables config copy")
	ui._copy.pressed.emit()
	check(ui._home.visible and ui._error.visible and mgr.scanned.is_empty(),
		"invalid metadata fails before opening a draft")
	var source := existing.path_join("world.meta")
	var bytes := _copy_fixture()
	var corrupted := bytes.duplicate()
	corrupted[24] ^= 1
	var recovery := FileAccess.open(source + ".recovered", FileAccess.WRITE)
	recovery.store_buffer(corrupted)
	recovery.close()
	var file := FileAccess.open(source, FileAccess.WRITE)
	file.store_buffer(bytes)
	file.close()
	ui._copy.pressed.emit()
	check(ui._home.visible and ui._error.text.contains("校验失败")
		and FileAccess.get_file_as_bytes(source + ".recovered") == corrupted,
		"copy displays backend verification errors and leaves recovery files intact")
	DirAccess.remove_absolute(source + ".recovered")
	var catalog := mgr.options
	mgr.options = []
	ui._copy.pressed.emit()
	check(ui._home.visible and ui._error.text.contains(PACKAGE), "missing package prevents silent config loss")
	mgr.options = catalog
	ui._copy.pressed.emit()
	check(ui._copy_notice.is_visible_in_tree() and ui._copy_notice.text.contains("Existing")
		and ui._copy_notice.text.contains("不迁移进度") and ui._copy_notice.text.contains("原档不动")
		and ui._copy_notice.text.contains("世界参数") and ui._copy_notice.text.contains("当前插件版本")
		and ui._name_input.text.is_empty(), "copy identifies source and explains progress")
	check(ui._selection() == PackedStringArray([PACKAGE]) and ui._panel.collect_values() == {"extra.count": 7}
		and not ui._survival.button_pressed, "copy preselects v2 packages and world values")
	ui._name_input.text = "Canceled"
	ui._panel.close_button().pressed.emit()
	check(mgr.created.is_empty() and mgr.loaded.is_empty() and ui._home.visible,
		"canceling a copy neither creates nor loads a slot")
	ui._new.pressed.emit()
	check(ui._columns.visible and not ui._copy_notice.visible and ui._copy_source.is_empty()
		and ui._panel.apply_button().text == "确认创建", "ordinary creation forgets the copy draft")
	ui._cancel()
	var config := LAUNCHER.COPY_CONFIG.new()
	check(config.read_slot(mgr, existing).is_empty(), "fixture is readable")
	config.params["extra.count"].value = 9
	ui._begin_create(config, existing)
	check(ui._home.visible and ui._error.text.contains("extra.count"), "copy rejects clamped parameters")
	config.params["extra.count"].value = 7
	config.rules = {"enabled": false, "interval_ticks": 17, "damage_amount": 3}
	ui._begin_create(config, existing)
	check(ui._survival.button_pressed and not ui._rule_enabled.button_pressed
		and ui._rule_inputs.interval_ticks.value == 17 and ui._copy_notice.text.contains("最终值"),
		"copy restores survival fields and explains their origin")
	for invalid in ["", "../bad", " Existing "]:
		ui._name_input.text = invalid
		ui._panel.apply_button().pressed.emit()
	check(mgr.survival_created.is_empty(), "copy rejects invalid targets and refuses to overwrite the source")
	ui._panel.set_value("extra.count", 5)
	ui._name_input.text = " Copied "
	ui._panel.apply_button().pressed.emit()
	ui._create_selected()
	var target := base.path_join("Copied")
	check(mgr.survival_created == [[ui.fixed_hz, ui.runner_hz, target, PackedStringArray([PACKAGE]),
		{"extra.count": 5}, config.rules]] and mgr.loaded.is_empty() and mgr.created.is_empty(),
		"confirmation creates only the edited new world once")
	check(FileAccess.get_file_as_bytes(source) == bytes and not DirAccess.dir_exists_absolute(target),
		"launcher leaves source intact and backend reserves new slot")
	ui.free()
	mgr.free()


func _copy_fixture() -> PackedByteArray:
	# Independent v2 fixture: seed 123, tick 9900, extra.count = 7, including the wire digest.
	return ("5658574f524c440002003000010000007b00000000000000ac26000000000000"
		+ "07000000000000000000000000000000010000000500657874726101000000"
		+ "010000000b0065787472612e636f756e7401000000000700000000000000"
		+ "0000000000000000000001000000504f11f5ac4795a4").hex_decode()


func _check_survival(base: String) -> void:
	var mgr := SurvivalManager.new()
	mgr.options.append({"id": WITHOUT_PARAMS, "kind": "package"})
	var ui := LAUNCHER.new()
	ui.manager = mgr
	ui.fixed_hz = 30.0
	ui.runner_hz = 45.0
	ui.slot_root = base
	ui.mod_root = base.path_join("no-mods")
	root.add_child(ui)
	ui._begin_create()
	check(ui._survival.is_visible_in_tree() and not ui._survival.button_pressed
		and mgr.previews.is_empty(), "survival is opt-in")
	ui._survival.button_pressed = true
	check(mgr.previews == [PackedStringArray()] and ui._preview.is_visible_in_tree()
		and ui._preview.text.contains("abcdef01") and ui._preview.text.contains("3 条")
		and ui._preview.text.contains("2 个批次"), "base survival preview shows fingerprint and counts")
	ui._cancel()
	ui._begin_create()
	check(not ui._survival.button_pressed and not ui._preview.visible, "cancel resets survival")
	ui._name_input.text = "Survival"
	ui._checks[WITHOUT_PARAMS].button_pressed = true
	ui._survival.button_pressed = true
	check(ui._panel.apply_button().disabled and ui._preview.text.contains("rule conflict"),
		"preview failure explains why creation is blocked")
	ui._create_selected()
	check(mgr.survival_created.is_empty() and mgr.created.is_empty(), "failed preview blocks submission")
	ui._survival.button_pressed = false
	check(not ui._preview.visible and not ui._panel.apply_button().disabled, "opting out clears preview failure")
	ui._survival.button_pressed = true
	ui._checks[WITHOUT_PARAMS].button_pressed = false
	ui._checks[PACKAGE].button_pressed = true
	check(mgr.previews.back() == PackedStringArray([PACKAGE]) and not ui._panel.apply_button().disabled
		and not ui._preview.text.contains("rule conflict"), "package changes refresh preview and recover")
	ui._panel.set_value("extra.count", 4)
	ui._panel.apply_button().pressed.emit()
	check(mgr.created.is_empty() and mgr.survival_created == [
		[30.0, 45.0, base.path_join("Survival"), PackedStringArray([PACKAGE]), {"extra.count": 4}]],
		"survival creation forwards rates, slot, packages and world parameters")
	ui.free()
	mgr.free()


func _check_rule_options(base: String) -> void:
	var mgr := RuleManager.new()
	mgr.options.append({"id": WITHOUT_PARAMS, "kind": "package"})
	var ui := LAUNCHER.new()
	ui.manager = mgr
	ui.slot_root = base
	ui.mod_root = base.path_join("no-mods")
	root.add_child(ui)
	ui._begin_create()
	ui._survival.button_pressed = true
	var ticks: SpinBox = ui._rule_inputs.interval_ticks
	check(ui._rule_form.is_visible_in_tree() and ticks.value == 60 and ticks.max_value == 3200
		and ui._rule_options.is_empty(), "rule controls inherit bridge defaults and limits")
	ui._rule_inputs.damage_amount.value = 6
	ui._checks[PACKAGE].button_pressed = true
	ui._details_toggle.button_pressed = true
	check(ticks.value == 30 and ui._rule_options == {"damage_amount": 6}
		and ui._details.is_visible_in_tree() and ui._details.text.contains("base")
		and ui._details.text.contains("默认：30") and ui._details.text.contains("默认：1")
		and ui._details.text.contains("effects") and ui._details.text.contains("建档配置")
		and ui._details.text.contains("$.definitions[0]"), "package changes preserve only explicit overrides and show sources")
	ui._checks[WITHOUT_PARAMS].button_pressed = true
	check(ui._panel.apply_button().disabled and not ui._details.visible
		and ui._preview.text.contains("$.overrides[0]"), "conflict replaces stale details with source location")
	ui._checks[WITHOUT_PARAMS].button_pressed = false
	check(ui._rule_inputs.damage_amount.value == 6 and not ui._panel.apply_button().disabled,
		"resolving a conflict recovers rule edits")
	ui._rule_reset.pressed.emit()
	check(ui._rule_options.is_empty() and ticks.value == 30 and ui._rule_inputs.damage_amount.value == 1,
		"reset inherits package values")
	ui._rule_enabled.button_pressed = false
	ui._cancel()
	ui._begin_create()
	ui._survival.button_pressed = true
	check(ui._rule_enabled.button_pressed and ui._rule_options.is_empty(), "new drafts discard rule edits")
	ui._name_input.text = "Custom"
	ui._rule_enabled.button_pressed = false
	ticks.value = 17
	ui._rule_inputs.damage_amount.value = 9
	ui._create_selected()
	check(mgr.survival_created == [[ui.fixed_hz, ui.runner_hz, base.path_join("Custom"), PackedStringArray(),
		{}, {"enabled": false, "interval_ticks": 17, "damage_amount": 9}]], "rule options stay separate from package params")
	ui.free()
	mgr.free()


func _check_mobile(base: String) -> void:
	check(not Input.emulate_mouse_from_touch, "touch test runs without mouse emulation")
	var portrait_size := Vector2i(1080, 1920)
	var landscape_size := Vector2i(2160, 1080)
	var portrait_safe := Rect2(48, 80, 980, 1760)
	var landscape_safe := Rect2(100, 26, 2012, 1018)
	var viewport := SubViewport.new()
	viewport.size = portrait_size
	viewport.disable_3d = true
	root.add_child(viewport)
	var menu = MENU.instantiate()
	menu._mobile = true
	var ui = menu.get_node("Scroll/Launcher")
	var mgr := RuleManager.new()
	for index in 12:
		mgr.options.append({"id": "package:extra_%d" % index, "kind": "package",
			"label": "long_gameplay_plugin_name_".repeat(3) + str(index)})
	ui.manager = mgr
	ui.slot_root = base
	ui.mod_root = base.path_join("no-mods")
	viewport.add_child(menu)
	menu.set_process(false) # Supply simulated safe bounds instead of querying the host display.
	await process_frame
	menu._layout(portrait_safe)
	await process_frame
	var scroll: TouchScrollContainer = menu.scroll
	check(portrait_safe.encloses(_rect(scroll)) and scroll.scale.x > 1.0, "portrait launcher scales inside the safe area")
	_tap(viewport, ui._slots._toggle)
	await process_frame
	await _check_choice(viewport, ui._slots)
	_tap(viewport, ui._load)
	check(mgr.loaded == [base.path_join("Existing")], "touch can select and load an existing slot")
	_tap(viewport, ui._new)
	await process_frame
	await process_frame
	check(ui._draft.visible and not ui._empty_packages.visible, "touch opens the installed-pack form")
	_tap(viewport, ui._survival)
	await process_frame
	check(ui._preview.is_visible_in_tree(), "touch enables survival preview")
	_check_form_layout(ui, scroll, false)
	check(ui._panel._empty_label.is_visible_in_tree() and ui._panel._empty_label.text.contains("勾选"),
		"before selection the parameter pane explains how to start")
	check(not quit_on_go_back, "Android back is handled by the UI instead of SceneTree.quit()")
	ui._name_input.text = "Canceled by Back"
	root.propagate_notification(Node.NOTIFICATION_WM_GO_BACK_REQUEST)
	check(ui._home.visible and not ui._draft.visible and mgr.created.is_empty(),
		"Android back cancels the draft without creating a world")
	await process_frame
	_tap(viewport, ui._new)
	await process_frame
	await process_frame
	ui._name_input.release_focus()
	_tap(viewport, ui._name_input)
	check(ui._name_input.has_focus() and ui._name_input.is_editing(), "tap starts native name editing")
	ui._name_input.text = "Mobile"
	ui._name_input.release_focus()
	var pack: CheckBox = ui._checks[PACKAGE]
	var start := _rect(pack).get_center()
	_swipe(viewport, start, start - Vector2(0, 150))
	check(scroll.scroll_vertical > 0 and not pack.button_pressed, "drag starting on a checkbox scrolls without toggling it")
	scroll.scroll_vertical = 0
	await process_frame
	_tap(viewport, pack)
	check(ui._selection() == PackedStringArray([PACKAGE]), "tap toggles one gameplay package")

	viewport.size = landscape_size
	await process_frame
	menu._layout(landscape_safe)
	await process_frame
	check(landscape_safe.encloses(_rect(scroll)), "landscape form fits asymmetric safe-area bounds")
	_check_form_layout(ui, scroll, true)
	check(not ui._panel._empty_label.is_visible_in_tree(), "the right pane now shows editable parameters")
	var spin: SpinBox = ui._panel.rows()["extra.count"].control
	scroll.ensure_control_visible(spin)
	await process_frame
	var editor := spin.get_line_edit()
	_tap(viewport, editor)
	check(editor.has_focus() and editor.is_editing(), "integer parameter editor accepts touch")
	editor.text = "7"
	spin.apply()
	editor.release_focus()
	viewport.size = portrait_size
	await process_frame
	menu._layout(portrait_safe)
	await process_frame
	_check_form_layout(ui, scroll, false)
	check(ui._panel.rows()["extra.count"].control == spin and ui._panel.collect_values() == {"extra.count": 7}
		and ui._selection() == PackedStringArray([PACKAGE]) and ui._name_input.text == "Mobile",
		"switching back to portrait preserves the same editor, draft values and selected package")
	viewport.size = landscape_size
	await process_frame
	menu._layout(landscape_safe)
	await process_frame
	var confirm: Button = ui._panel.apply_button()
	await _swipe_to_bottom(viewport, scroll)
	check(_rect(scroll).grow(1.0).encloses(_rect(confirm)),
		"confirm remains reachable by swipe on a long form: scroll=%s, confirm=%s, offset=%d" % [
			_rect(scroll), _rect(confirm), scroll.scroll_vertical])
	_tap(viewport, confirm)
	check(mgr.created == [[base.path_join("Mobile"), PackedStringArray([PACKAGE]), {"extra.count": 7}]],
		"touch confirmation submits the chosen package and edited parameter")

	# A fresh desktop launcher with no installed packs still supports a base world.
	menu.free()
	menu = MENU.instantiate()
	menu._mobile = false
	ui = menu.get_node("Scroll/Launcher")
	mgr.created.clear()
	mgr.options.clear()
	ui.manager = mgr
	ui.slot_root = base
	ui.mod_root = base.path_join("no-mods")
	viewport.add_child(menu)
	await process_frame
	scroll = menu.scroll
	var home_width := scroll.size.x
	_tap(viewport, ui._new)
	await process_frame
	_check_form_layout(ui, scroll, true)
	check(scroll.size.x > home_width, "the desktop create page widens without resizing the viewport")
	check(ui._empty_packages.is_visible_in_tree() and ui._panel._empty_label.is_visible_in_tree()
		and not ui._panel.apply_button().disabled, "an empty catalog still allows creating a base world")
	_tap(viewport, ui._panel.close_button())
	await process_frame
	check(ui._home.visible and is_equal_approx(scroll.size.x, home_width), "cancel restores the compact home page")
	_tap(viewport, ui._new)
	await process_frame
	ui._name_input.text = "Base"
	_tap(viewport, ui._panel.apply_button())
	check(mgr.created == [[base.path_join("Base"), PackedStringArray(), {}]], "no package is needed to create")
	viewport.free()
	mgr.free()


func _check_form_layout(ui: Control, scroll: TouchScrollContainer, wide: bool) -> void:
	var packages := _rect(ui._options.get_parent())
	var params := _rect(ui._panel)
	var actions := _rect(ui._panel.apply_button().get_parent())
	if wide:
		check(is_equal_approx(packages.position.y, params.position.y) and packages.end.x < params.position.x,
			"wide form puts the parameter pane directly to the right of the plugins")
	else:
		check(is_equal_approx(packages.position.x, params.position.x) and packages.end.y < params.position.y,
			"narrow form stacks the parameter pane below the plugins")
	var bounds := _rect(scroll).grow(1.0)
	for pane: Rect2 in [packages, params, actions]:
		check(pane.position.x >= bounds.position.x and pane.end.x <= bounds.end.x,
			"a pane or footer extends beyond the scroll width: %s vs %s" % [pane, bounds])
	check(not scroll.get_h_scroll_bar().visible, "the form needs only vertical scrolling")
	check(actions.position.y > maxf(packages.end.y, params.end.y), "confirmation belongs below both panes")


func _check_choice(viewport: Viewport, choice: Control) -> void:
	check(choice._items.is_visible_in_tree(), "slot picker opens a touchable list")
	_tap(viewport, choice._items.get_child(0))
	check(not choice._items.is_visible_in_tree(), "selecting a slot closes the inline list")
	await process_frame


func _rect(control: Control) -> Rect2:
	return control.get_global_transform_with_canvas() * Rect2(Vector2.ZERO, control.size)


func _contact(viewport: Viewport, point: Vector2, down: bool) -> void:
	var touch := InputEventScreenTouch.new()
	touch.index = 0
	touch.position = point
	touch.pressed = down
	viewport.push_input(touch, true)


func _tap(viewport: Viewport, control: Control) -> void:
	var point := _rect(control).get_center()
	_contact(viewport, point, true)
	_contact(viewport, point, false)


func _swipe(viewport: Viewport, start: Vector2, end: Vector2) -> void:
	_contact(viewport, start, true)
	var drag := InputEventScreenDrag.new()
	drag.index = 0
	drag.position = end
	drag.relative = end - start
	viewport.push_input(drag, true)
	_contact(viewport, end, false)


func _swipe_to_bottom(viewport: Viewport, scroll: TouchScrollContainer) -> void:
	var bounds := _rect(scroll)
	# Stay inside the viewport; start clear of the scrollbar track.
	var point := bounds.position + bounds.size * Vector2(0.9, 0.8)
	for attempt in 8:
		var previous := scroll.scroll_vertical
		_swipe(viewport, point, point - Vector2(0, bounds.size.y * 0.65))
		await process_frame
		if scroll.scroll_vertical == previous:
			break


func check(ok: bool, label: String) -> void:
	if not ok:
		failures.append(label)
