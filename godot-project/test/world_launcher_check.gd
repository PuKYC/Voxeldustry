extends SceneTree
## In-memory bridge plus isolated user-data fixture. Never reads real slots or mods.

const LAUNCHER := preload("res://ui/world/world_launcher.gd")
var failures := PackedStringArray()


class FakeManager extends Node:
	var created: Array = []
	var loaded: Array = []
	var schema_calls := 0
	var scanned := PackedStringArray()

	func scan_mod_packages(path: String) -> Dictionary:
		scanned.append(path)
		return {"ok": true}

	func get_world_plugin_options() -> Array:
		return [{"id": "core", "required": true}, {"id": "extra", "kind": "package"}]

	func get_world_param_schema(ids: PackedStringArray) -> Dictionary:
		schema_calls += 1
		var entries: Array = []
		if ids.has("extra"):
			entries.append({"key": "extra.count", "kind": "int", "scope": "world", "min": 1, "max": 8, "default": 2})
			entries.append({"key": "extra.debug", "kind": "bool", "scope": "debug"})
		return {"ok": true, "schema": entries}

	func create_bevy_world(_f: float, _r: float, path: String, ids: PackedStringArray, params: Dictionary) -> Dictionary:
		created.append([path, ids, params])
		return {"ok": true}

	func load_bevy_world(_f: float, _r: float, path: String) -> Dictionary:
		loaded.append(path)
		return {"ok": false, "errors": [{"code": "save.missing", "message": "missing plugin"}]}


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
	check(ui._checks.core.disabled and ui._checks.core.button_pressed, "cannot disable required plugin")
	ui._checks.extra.button_pressed = true
	ui._panel.set_value("extra.count", 7)
	ui._name_input.text = "Canceled"
	ui._panel.close_button().pressed.emit()
	check(mgr.created.is_empty() and not DirAccess.dir_exists_absolute(base.path_join("Canceled")), "cancel leaves no slot")
	ui._begin_create()
	check(ui._panel.collect_values().is_empty() and ui._name_input.text.is_empty(), "fresh draft has no prior values")
	ui._name_input.text = "../bad"
	ui._create_selected()
	ui._name_input.text = "Existing"
	ui._create_selected()
	check(mgr.created.is_empty(), "invalid and existing names cannot create")
	ui._name_input.text = "New"
	ui._checks.extra.button_pressed = true
	ui._panel.set_value("extra.count", 6)
	ui._checks.extra.button_pressed = false
	check(ui._panel.collect_values().is_empty(), "disabled package contributes no parameters")
	ui._checks.extra.button_pressed = true
	ui._panel.set_value("extra.count", 5)
	ui._panel.apply_button().pressed.emit()
	ui._create_selected()
	check(mgr.created.size() == 1, "confirm is single shot")
	if mgr.created.size() == 1:
		check(mgr.created[0] == [base.path_join("New"), PackedStringArray(["core", "extra"]), {"extra.count": 5}], "only selected plugins and world values go to create")
	check(not DirAccess.dir_exists_absolute(base.path_join("New")), "only the backend may reserve the actual slot")
	ui.free()
	mgr.free()
	DirAccess.remove_absolute(existing.path_join("world.meta"))
	DirAccess.remove_absolute(existing)
	DirAccess.remove_absolute(base)
	for failure in failures:
		push_error(failure)
	print("world_launcher_check: %d failures" % failures.size())
	quit(0 if failures.is_empty() else 1)


func check(ok: bool, label: String) -> void:
	if not ok:
		failures.append(label)
