extends SceneTree
## Real world → BevyClient → UiRoot Mod UI probe (registration only, no gameplay plugin).
## Run from the repository checkout with a built extension and class cache.

const Client = preload("res://bevy_client/bevy_client.gd")
const UI_ROOT = preload("res://ui/ui_root.tscn")
const Catalog = preload("res://ui/mod/mod_ui_catalog.gd")
const WORLD_TIMEOUT_MS := 90000
const PACKAGE_ID := "demo_jetpack"
const ACTION := "demo_jetpack_toggle"
const INVALID_DESCRIPTOR := '{"version":1,"status":[}'

var _manager: Node
var _client: Client
var _ui: UiRoot
var _publications: Array[Dictionary] = []
var _base := ""
var _started := false
var _stop_code: Variant = null
var _backend_error := ""
var _checks := 0
var _failures := 0


func _initialize() -> void:
	call_deferred("_run")


func _run() -> void:
	if ClassDB.class_exists("BevyAppManager"):
		_manager = ClassDB.instantiate("BevyAppManager") as Node
	if _check(_manager != null and _manager.has_method("get_active_mod_ui"),
			"a built GDExtension exposes get_active_mod_ui"):
		root.add_child(_manager)
		_manager.connect("bev_started", func() -> void: _started = true)
		_manager.connect("bev_stopped", func(code: int) -> void: _stop_code = code)
		_manager.connect("bev_error", _on_backend_error)
		if _mount_ui():
			await _exercise()
	if _ui != null:
		_ui.free()
	if _client != null:
		_client.free()
	if _manager != null:
		_manager.stop_bevy()
		_manager.free()
	_remove_tree(_base)
	print("[mod_ui_world] checks=%d failures=%d" % [_checks, _failures])
	quit(0 if _failures == 0 else 1)


func _mount_ui() -> bool:
	UiState.reset()
	root.size = Vector2i(1280, 720)
	_client = Client.new()
	_client.manager_path = _manager.get_path()
	_client.autostart = false
	_client.enable_input = false
	_client.mod_ui_changed.connect(func(snapshot: Dictionary) -> void: _publications.append(snapshot.duplicate(true)))
	root.add_child(_client)
	# Keep real lifecycle callbacks, but don't consume gameplay frames or submit input.
	_client.set_process(false)
	_ui = UI_ROOT.instantiate() as UiRoot
	_ui.enable_pause_menu = false
	_ui.enable_touch_controls = false
	_ui.load_persisted_settings = false
	root.add_child(_ui)
	return _check(_ui.client == _client and _ui.mod_ui != null and _ui.mod_ui.drawer != null,
			"UiRoot mounts the Mod UI host for the real BevyClient")


func _prepare_fixture() -> String:
	var fixture := ProjectSettings.globalize_path("res://").path_join(
			"../docs/examples/mod-ui/jetpack_ui").simplify_path()
	var manifest := FileAccess.get_file_as_string(fixture.path_join("mod.json"))
	var descriptor := FileAccess.get_file_as_string(fixture.path_join("ui.json"))
	if not _check(not manifest.is_empty() and not descriptor.is_empty(), "found example fixture"):
		return ""
	var base := ProjectSettings.globalize_path("user://mod_ui_probe_%d_%d" % [
		OS.get_process_id(), Time.get_ticks_usec()])
	if not _check(DirAccess.make_dir_absolute(base) == OK, "created isolated probe directory"):
		return ""
	_base = base
	var mod_root := _base.path_join("mods")
	var package_dir := mod_root.path_join(PACKAGE_ID)
	if not _check(DirAccess.make_dir_recursive_absolute(package_dir) == OK,
			"created isolated package directory"):
		return ""
	if not _store(package_dir.path_join("mod.json"), manifest) or not _store(package_dir.path_join("ui.json"), descriptor):
		return ""
	return descriptor if _scan(mod_root) else ""


func _exercise() -> void:
	var descriptor := _prepare_fixture()
	if descriptor.is_empty():
		return
	_check(_manager.get_active_mod_ui().is_empty(), "installed does not mean active")
	_expect_client_snapshot({}, 0, "installed only")
	_expect_mod_ui_hidden("installed only")

	var opt_in := "package:" + PACKAGE_ID
	var default_selection := PackedStringArray()
	var offered := false
	for option: Dictionary in _manager.get_world_plugin_options():
		var id: String = option.id
		if id == opt_in:
			offered = true
			_check(not option.required and not option.selected_by_default, "example is opt-in")
		elif option.required or option.selected_by_default:
			default_selection.append(id)
	if not _check(offered, "launcher offers the scanned package"):
		return
	var with_jetpack := default_selection.duplicate()
	with_jetpack.append(opt_in)
	var selected_slot := _base.path_join("selected")
	if not await _start_slot(selected_slot, with_jetpack, false):
		return
	var snapshot := _snapshot()
	_expect_selected_catalog(snapshot, descriptor)
	_expect_client_snapshot(snapshot, 1, "selected")
	_expect_mod_ui_opens()

	# Changing and rescanning disk contents must not replace the active snapshot.
	var mod_root := _base.path_join("mods")
	var ui_path := mod_root.path_join(PACKAGE_ID).path_join("ui.json")
	if not _store(ui_path, INVALID_DESCRIPTOR) or not _scan(mod_root):
		return
	_expect_descriptor(_manager.get_active_mod_ui(), descriptor)
	_expect_client_snapshot(snapshot, 1, "selected after rescan")
	if not await _stop_slot("selected", 2):
		return
	if not await _exercise_unselected(default_selection):
		return
	await _exercise_reopen(selected_slot)


func _expect_selected_catalog(snapshot: Dictionary, descriptor: String) -> void:
	_expect_descriptor(snapshot.packages, descriptor)
	var catalog := Catalog.resolve(snapshot)
	if _check(catalog.status.size() == 1 and catalog.actions.size() == 1,
			"real manifest and descriptor resolve to one meter and one toggle"):
		var status: Dictionary = catalog.status[0]
		var action: Dictionary = catalog.actions[0]
		_check(status.max == 100 and status.field.key == 1, "fuel meter resolves to field 1")
		_check(action.id == PACKAGE_ID + "/" + ACTION and action.mode == "toggle"
				and action.state.key == 2 and action.state.kind == status.field.kind,
				"toggle resolves to the same group's enabled field")


func _exercise_unselected(selection: PackedStringArray) -> bool:
	if not await _start_slot(_base.path_join("unselected"), selection, false):
		return false
	var snapshot := _snapshot()
	_check(snapshot.packages.is_empty(), "installed package is absent from an unselected world")
	_check(not _has_entry(snapshot.actions, "name", ACTION)
			and not _has_entry(snapshot.payloads, "mod_id", PACKAGE_ID),
			"unselected world does not inherit the previous action or custom group")
	_expect_client_snapshot({}, 2, "unselected")
	_expect_mod_ui_hidden("unselected")
	return await _stop_slot("unselected", 2)


func _exercise_reopen(selected_slot: String) -> void:
	# Reopen by saved package identity, without a new selection. Syntax-invalid
	# JSON remains raw sidecar text at FFI, then is ignored by the host catalog.
	if not await _start_slot(selected_slot, PackedStringArray(), true):
		return
	var snapshot := _snapshot()
	_expect_descriptor(snapshot.packages, INVALID_DESCRIPTOR)
	_check(_has_entry(snapshot.actions, "name", ACTION)
			and _has_entry(snapshot.payloads, "mod_id", PACKAGE_ID),
			"reopened world restores the package despite malformed UI JSON")
	var catalog := Catalog.resolve(snapshot)
	_check(catalog.status.is_empty() and catalog.actions.is_empty(), "host ignores malformed UI JSON")
	_expect_client_snapshot(snapshot, 3, "reopened with malformed UI")
	_expect_mod_ui_hidden("reopened with malformed UI")
	await _stop_slot("reopened", 4)


func _start_slot(path: String, selection: PackedStringArray, reopen: bool) -> bool:
	_started = false
	_backend_error = ""
	var publication_count := _publications.size()
	var label := ("open " if reopen else "create ") + path.get_file()
	var result: Dictionary
	if reopen:
		result = _manager.load_bevy_world(60, 60, path)
	else:
		result = _manager.create_bevy_world(60, 60, path, selection, {})
	if not _check(bool(result.get("ok", false)), "%s accepted: %s" % [label, result.get("errors", [])]):
		return false
	_check(_manager.get_active_mod_ui().is_empty(), label + " has no snapshot before Started")
	_check(_client.mod_ui_snapshot().is_empty() and _publications.size() == publication_count,
			label + " has no client publication before Started")
	var deadline := Time.get_ticks_msec() + WORLD_TIMEOUT_MS
	while not _started and _backend_error.is_empty() and Time.get_ticks_msec() < deadline:
		await process_frame
	# The client's Started callback is deferred out of the native manager's process.
	await process_frame
	return _check(_started and _backend_error.is_empty(), "%s started: %s" % [label, _backend_error])


func _stop_slot(label: String, publication_count: int) -> bool:
	_stop_code = null
	_manager.request_stop()
	_check(_manager.get_active_mod_ui().is_empty(), label + " stop request clears the native snapshot immediately")
	var deadline := Time.get_ticks_msec() + WORLD_TIMEOUT_MS
	while _stop_code == null and _backend_error.is_empty() and Time.get_ticks_msec() < deadline:
		await process_frame
	if not _check(_stop_code == 0 and _backend_error.is_empty(),
			"%s stopped: exit=%s error=%s" % [label, _stop_code, _backend_error]):
		return false
	_check(_manager.get_active_mod_ui().is_empty(), label + " stopped world does not retain the native snapshot")
	_expect_client_snapshot({}, publication_count, label + " stopped")
	_expect_mod_ui_hidden(label + " stopped")
	return true


func _expect_client_snapshot(snapshot: Dictionary, count: int, label: String) -> void:
	_check(_publications.size() == count, "%s Mod UI publications: expected=%d got=%d" % [label, count, _publications.size()])
	_check(_client.mod_ui_snapshot() == snapshot, label + " client getter matches the expected snapshot")
	if not _publications.is_empty():
		_check(_publications.back() == snapshot, label + " latest mod_ui_changed matches the expected snapshot")


func _expect_mod_ui_hidden(label: String) -> void:
	_check(_ui.registry.get_widget(&"mod_ui_badge") == null, label + " has no Mods badge")
	_check(not _ui.mod_ui.drawer.is_visible_in_tree() and not _ui.mod_ui.open(),
			label + " drawer is closed and cannot open")


func _expect_mod_ui_opens() -> void:
	var badge := _ui.registry.get_widget(&"mod_ui_badge")
	var button := badge.find_child("OpenMods", true, false) as Button if badge != null else null
	if _check(button != null and button.is_visible_in_tree() and not button.disabled,
			"selected world shows the Mods badge button"):
		_check(not _ui.mod_ui.drawer.is_visible_in_tree(), "selected world drawer is initially closed")
		button.pressed.emit()
		_check(_ui.mod_ui.drawer.is_visible_in_tree(), "Mods badge opens the selected world drawer")
		# Leave the drawer open; the world-stopped publication must close it.


func _snapshot() -> Dictionary:
	return {
		"packages": _manager.get_active_mod_ui(),
		"actions": _manager.get_action_table(),
		"payloads": _manager.get_mod_payload_table(),
	}


func _expect_descriptor(rows: Array, text: String) -> void:
	if _check(rows.size() == 1, "exactly one active descriptor"):
		var row: Dictionary = rows[0]
		_check(row.get("id") == PACKAGE_ID and row.get("descriptor") == text
				and row.get("actions") == PackedStringArray([ACTION]),
				"active descriptor includes the package ID, exact sidecar and declared action")


func _has_entry(rows: Array, key: String, value: String) -> bool:
	for row: Dictionary in rows:
		if row.get(key) == value:
			return true
	return false


func _store(path: String, contents: String) -> bool:
	var file := FileAccess.open(path, FileAccess.WRITE)
	if not _check(file != null, "can write " + path.get_file()):
		return false
	file.store_string(contents)
	file.close()
	return true


func _scan(path: String) -> bool:
	var result: Dictionary = _manager.scan_mod_packages(path)
	return _check(bool(result.get("ok", false)) and result.get("count") == 1,
			"scan finds one package: %s" % [result.get("errors", [])])


func _on_backend_error(code: String, message: String) -> void:
	_backend_error = code + ": " + message


func _remove_tree(path: String) -> void:
	if path.is_empty() or not DirAccess.dir_exists_absolute(path):
		return
	for name in DirAccess.get_directories_at(path):
		_remove_tree(path.path_join(name))
	for name in DirAccess.get_files_at(path):
		DirAccess.remove_absolute(path.path_join(name))
	DirAccess.remove_absolute(path)


func _check(condition: bool, message: String) -> bool:
	_checks += 1
	if condition:
		print("[mod_ui_world] ok   ", message)
	else:
		_failures += 1
		push_error("[mod_ui_world] FAIL " + message)
	return condition
