extends SceneTree
## 独立 *.save 文件列表、命名新建、读档与保存退出契约。
## 使用内存伪客户端和隔离 user:// 夹具，不启动真实后端。

const LAUNCHER := preload("res://ui/world/world_launcher.gd")
const WORLD_GAME := preload("res://ui/world/world_game.gd")
const MENU := preload("res://ui/world/world_launcher_menu.tscn")
const WORLD_SAVE := preload("res://bevy_client/world_save.gd")

var failures := PackedStringArray()


func _constant(name: StringName) -> Variant:
	if not ClassDB.class_exists(&"BevyAppManager") \
			or not ClassDB.class_has_integer_constant(&"BevyAppManager", name):
		return null
	return ClassDB.class_get_integer_constant(&"BevyAppManager", name)


func _int_constant(name: StringName) -> int:
	return int(_constant(name))


func _magic_bytes(name: StringName) -> PackedByteArray:
	var bytes := PackedByteArray()
	bytes.resize(8)
	bytes.encode_s64(0, _int_constant(name))
	return bytes


class FakeClient extends Node:
	var started: Array = []
	var started_options: Array = []
	var saves: Array = []
	var save_parent_ready: Array = []
	var start_ok := true
	var save_error := OK
	var next_save_data := PackedByteArray([7, 8, 9])
	var development_mode := false
	var rebuild_ok := true
	var rebuild_calls := 0
	var last_error: Dictionary = {}

	func start_world(data: PackedByteArray = PackedByteArray(), options: Dictionary = {}) -> bool:
		started.append(data)
		started_options.append(options)
		return start_ok

	func set_development_mode(enabled: bool) -> void:
		development_mode = enabled

	func development_mode_enabled() -> bool:
		return development_mode

	func rebuild_debug_world() -> bool:
		rebuild_calls += 1
		if not rebuild_ok:
			last_error = {"code": "debug.rebuild", "message": "重建被拒绝"}
		return rebuild_ok

	func save_world(path: String) -> Error:
		saves.append(path)
		save_parent_ready.append(
			DirAccess.dir_exists_absolute(ProjectSettings.globalize_path(path.get_base_dir())))
		if save_error != OK:
			return save_error
		var file := FileAccess.open(path, FileAccess.WRITE)
		if file == null:
			return FileAccess.get_open_error()
		file.store_buffer(next_save_data)
		file.close()
		return OK


class FakeManager extends Node:
	signal bev_started(session: int)
	var stops := 0
	var stop_blocks := 0

	func request_stop() -> void:
		stops += 1

	func stop_bevy() -> void:
		stop_blocks += 1


class FakePauseMenu extends Control:
	var resets := 0

	func reset_world_list_button() -> void:
		resets += 1


class FakeLauncher extends Node:
	var failed_message := ""

	func start_failed(message: String = "") -> void:
		failed_message = message


func _initialize() -> void:
	_run.call_deferred()


func _run() -> void:
	var base := "user://launcher-check-%d-%d" % [OS.get_process_id(), Time.get_ticks_usec()]
	var missing := PackedStringArray()
	for name in WORLD_SAVE.REQUIRED_CONSTANTS:
		if typeof(_constant(name)) != TYPE_INT:
			missing.append(String(name))
	if not missing.is_empty():
		check(not ClassDB.class_exists(&"BevyAppManager")
			and OS.get_environment("VOX_REQUIRE_SAVE_CONTRACT") != "1",
			"loaded extension must expose the save contract constants: %s"
				% ", ".join(missing))
		_check_contract_unavailable()
		_check_main_entry()
		_check_development_mode(base)
		await _check_world_game(base)
		_finish(base)
		return
	_check_save_constants()
	var save_root := base.path_join("worlds")
	var existing_package := _write_save(save_root.path_join("Existing.save"),
		_snapshot_bytes(7), [PackedByteArray([10, 20, 30]), PackedByteArray([40, 50])])
	var fixture_ok := not existing_package.is_empty() \
		and _write_file(save_root.path_join("Empty.save"), PackedByteArray()) \
		and _write_file(save_root.path_join("ignored.tmp"), PackedByteArray([1])) \
		and _write_file(save_root.path_join("Old/world.meta"), PackedByteArray())
	if not fixture_ok:
		push_error("cannot create isolated test fixture")
		quit(1)
		return
	_check_main_entry()
	_check_list_and_load(save_root, existing_package)
	_check_create(base)
	_check_development_mode(base)
	_check_limits(base)
	_check_corruption(base)
	_check_world_save(base)
	await _check_world_game(base)
	await _check_mobile(base)
	_finish(base)


func _finish(base: String) -> void:
	_remove_dir(base)
	for failure in failures:
		push_error(failure)
	print("world_launcher_check: %d failures" % failures.size())
	quit(0 if failures.is_empty() else 1)


func _check_save_constants() -> void:
	for name in WORLD_SAVE.REQUIRED_CONSTANTS:
		check(typeof(_constant(name)) == TYPE_INT,
			"native BevyAppManager registers save constant %s" % name)
	check(_int_constant(&"SNAPSHOT_VERSION") >= 0
		and _int_constant(&"MAX_PACKET_BYTES") > 0
		and _int_constant(&"MAX_CHUNKS") > 0
		and _int_constant(&"MAX_CHUNK_BYTES") > 0
		and _int_constant(&"MAX_GLOBAL_BYTES") > 0,
		"native save constants are valid")


func _check_contract_unavailable() -> void:
	var path := "user://contract-unavailable.save"
	for result in [
		WORLD_SAVE.parse_package(PackedByteArray([1])),
		WORLD_SAVE.build_package(PackedByteArray([1]), []),
		WORLD_SAVE.write_package(path, PackedByteArray([1])),
		WORLD_SAVE.read_package(path),
	]:
		check(not bool(result.get("ok", true))
			and int(result.get("error_code", OK)) == ERR_UNAVAILABLE,
			"world_save reports ERR_UNAVAILABLE without extension")
	check(not FileAccess.file_exists(path),
		"unavailable contract never writes a save file")


func _write_file(path: String, data: PackedByteArray) -> bool:
	if DirAccess.make_dir_recursive_absolute(ProjectSettings.globalize_path(path.get_base_dir())) != OK:
		return false
	var file := FileAccess.open(path, FileAccess.WRITE)
	if file == null:
		return false
	if not data.is_empty():
		file.store_buffer(data)
	file.close()
	return true


func _snapshot_bytes(tick: int, version: int = -1) -> PackedByteArray:
	if version < 0:
		version = _int_constant(&"SNAPSHOT_VERSION")
	var bytes := PackedByteArray()
	bytes.resize(18)
	var magic := _magic_bytes(&"SNAPSHOT_MAGIC")
	for index in 8:
		bytes[index] = magic[index]
	bytes[8] = version & 0xFF
	bytes[9] = (version >> 8) & 0xFF
	for index in 8:
		bytes[10 + index] = (tick >> (index * 8)) & 0xFF
	return bytes


func _append_u32_le(bytes: PackedByteArray, value: int) -> void:
	bytes.append(value & 0xFF)
	bytes.append((value >> 8) & 0xFF)
	bytes.append((value >> 16) & 0xFF)
	bytes.append((value >> 24) & 0xFF)


func _package_bytes(global_snapshot: PackedByteArray, chunks: Array) -> PackedByteArray:
	var out := PackedByteArray()
	out.append_array(_magic_bytes(&"PACKAGE_MAGIC"))
	_append_u32_le(out, global_snapshot.size())
	out.append_array(global_snapshot)
	_append_u32_le(out, chunks.size())
	for raw_chunk in chunks:
		var chunk: PackedByteArray = raw_chunk
		_append_u32_le(out, chunk.size())
		out.append_array(chunk)
	return out


func _write_save(path: String, global_snapshot: PackedByteArray, chunks: Array) -> PackedByteArray:
	var package := _package_bytes(global_snapshot, chunks)
	var result: Dictionary = WORLD_SAVE.write_package(path, package)
	if not bool(result.get("ok", false)):
		push_error("cannot write save fixture %s: %s" % [path, result.get("error", "?")])
		return PackedByteArray()
	return package


func _make_launcher(save_root: String, client: FakeClient, accepted: Array):
	var ui = LAUNCHER.new()
	ui.client = client
	ui.save_root = save_root
	ui.launch_accepted.connect(func(path: String): accepted.append(path))
	root.add_child(ui)
	return ui


func _make_game(client: FakeClient, manager: FakeManager, pause_menu: FakePauseMenu = null):
	var game = WORLD_GAME.new()
	manager.name = "BevyAppManager"
	game.add_child(manager)
	if pause_menu != null:
		game.add_child(pause_menu)
		game._pause_menu = pause_menu
	game._client = client
	return game


func _check_main_entry() -> void:
	var scene := FileAccess.get_file_as_string("res://ui/world/world_game.tscn")
	check(scene.contains("mode = 5"), "main scene selects mode 5 COMPILED_SURVIVAL")
	check(scene.contains("autostart = false"), "main scene keeps BevyClient autostart disabled")
	check(not scene.contains("source_id = 4"), "compiled survival uses default LOCAL_SOURCE 1")
	var files := DirAccess.get_files_at("res://ui/world")
	check(not ("world_copy_config.gd" in files), "unused world_copy_config dependency is removed")


func _check_list_and_load(save_root: String, existing_package: PackedByteArray) -> void:
	var client := FakeClient.new()
	var accepted: Array = []
	var ui = _make_launcher(save_root, client, accepted)
	check(ui._slots.item_count() == 2 and ui._slot_paths == PackedStringArray([
		save_root.path_join("Empty.save"), save_root.path_join("Existing.save")]),
		"lists only direct *.save files, ignoring chunk directories and temp files")
	check(not ui._load.disabled and ui._slots.selected == 0,
		"existing saves enable load and select the first entry")
	check(not ui.has_method("_begin_copy") and not ui.has_method("_add_slots"),
		"old copy and legacy directory entry points are removed")
	ui._load.pressed.emit()
	check(client.started.is_empty() and ui._error.visible and ui._error.text.contains("空"),
		"empty save is rejected instead of starting a new world")
	check(not ui._busy, "empty save failure leaves launcher usable")
	ui._slots.select(1)
	ui._load.pressed.emit()
	check(client.started == [existing_package]
		and accepted == [save_root.path_join("Existing.save")],
		"load reconstructs complete package from manifest and chunks")
	check(ui._busy, "accepted load is single shot")
	ui._load.pressed.emit()
	check(client.started.size() == 1 and accepted.size() == 1,
		"repeated load is ignored while busy")
	ui.free()
	client.free()

	client = FakeClient.new()
	accepted.clear()
	ui = _make_launcher(save_root, client, accepted)
	var missing_path := save_root.path_join("Missing.save")
	_write_file(missing_path, PackedByteArray([1, 2]))
	ui._refresh_saves()
	ui._slots.select(ui._slot_paths.find(missing_path))
	DirAccess.remove_absolute(ProjectSettings.globalize_path(missing_path))
	ui._load.pressed.emit()
	check(client.started.is_empty() and ui._error.visible and ui._slots.item_count() == 2,
		"removed save is rejected and the list refreshes")
	ui._slots.select(ui._slot_paths.find(save_root.path_join("Existing.save")))
	client.start_ok = false
	ui._load.pressed.emit()
	check(client.started.size() == 1 and accepted.is_empty() and not ui._busy and ui._error.visible,
		"rejected start_world keeps launcher on error")
	ui.free()
	client.free()


func _check_create(base: String) -> void:
	var save_root := base.path_join("fixture-worlds")
	var existing_path := save_root.path_join("Existing.save")
	var existing_bytes := _write_save(existing_path, _snapshot_bytes(1), [PackedByteArray([1, 2, 3])])
	if existing_bytes.is_empty():
		check(false, "create fixture save writes")
	var client := FakeClient.new()
	var accepted: Array = []
	var ui = _make_launcher(save_root, client, accepted)
	ui._new.pressed.emit()
	check(ui.is_creating() and not ui._home.visible, "new opens the naming draft")
	for invalid in ["", "../bad", ".hidden", "trailing.", "a/b", "Existing"]:
		ui._name_input.text = invalid
		ui._confirm.pressed.emit()
		check(client.started.is_empty(), "invalid or existing name is rejected: %s" % invalid)
	check(WORLD_SAVE.read_package(existing_path).get("data") == existing_bytes,
		"rejected names never overwrite an existing save")
	ui._name_input.text = "Canceled"
	ui._cancel_button.pressed.emit()
	check(ui._home.visible and not ui.is_creating()
		and not FileAccess.file_exists(save_root.path_join("Canceled.save")),
		"cancel leaves no save and returns home")
	check(not ui._error.visible, "cancel clears errors")
	ui.free()
	client.free()

	var created_root := base.path_join("created").path_join("worlds")
	client = FakeClient.new()
	accepted.clear()
	ui = _make_launcher(created_root, client, accepted)
	check(not DirAccess.dir_exists_absolute(ProjectSettings.globalize_path(created_root)),
		"fixture save root does not exist yet")
	ui._new.pressed.emit()
	ui._name_input.text = " New "
	ui._confirm.pressed.emit()
	check(client.started == [PackedByteArray()], "new world calls start_world with empty array")
	var default_options: Dictionary = client.started_options[0]
	var default_packages: PackedStringArray = default_options.get("packages", PackedStringArray())
	check(int(default_options.get("seed", -1)) == 0x00C0FFEE
		and default_packages.is_empty(),
		"new world passes default seed and empty content packages")
	check(accepted == [created_root.path_join("New.save")],
		"new world derives its independent .save path")
	check(DirAccess.dir_exists_absolute(ProjectSettings.globalize_path(created_root)),
		"launcher creates the user:// subfolder before saving")
	check(not FileAccess.file_exists(created_root.path_join("New.save")),
		"launcher does not write the save file itself")
	ui._confirm.pressed.emit()
	check(client.started.size() == 1 and accepted.size() == 1, "confirmation is single shot")
	ui.free()
	client.free()

	client = FakeClient.new()
	accepted.clear()
	ui = _make_launcher(created_root.path_join("params"), client, accepted)
	ui._new.pressed.emit()
	ui._name_input.text = "Seeded"
	for bad_seed in ["", "-1", "abc", "0xZZ", "0x", "9223372036854775808"]:
		ui._seed_input.text = bad_seed
		ui._confirm.pressed.emit()
		check(client.started.is_empty() and ui._error.visible,
			"invalid seed is rejected before start_world: %s" % bad_seed)
	ui._seed_input.text = "0x2A"
	ui._package_input.text = "user://pkg_a; user://pkg_b"
	ui._confirm.pressed.emit()
	check(client.started.size() == 1, "valid custom seed and packages start once")
	if client.started.size() == 1:
		var custom: Dictionary = client.started_options[0]
		var packages: PackedStringArray = custom.get("packages", PackedStringArray())
		check(int(custom.get("seed", -1)) == 0x2A
			and packages == PackedStringArray(["user://pkg_a", "user://pkg_b"]),
			"launcher forwards seed and content package dirs to client")
	ui.free()
	client.free()

	client = FakeClient.new()
	accepted.clear()
	ui = _make_launcher(created_root.path_join("fail"), client, accepted)
	client.start_ok = false
	ui._new.pressed.emit()
	ui._name_input.text = "Nope"
	ui._confirm.pressed.emit()
	check(client.started.size() == 1 and accepted.is_empty() and not ui._busy and ui._error.visible,
		"failed new world shows error and stays editable")
	ui.free()
	client.free()


func _check_development_mode(base: String) -> void:
	var formal_root := base.path_join("dev-formal-worlds")
	var debug_root := base.path_join("dev-debug-worlds")
	var formal_path := formal_root.path_join("Formal.save")
	var formal_bytes := PackedByteArray([9, 8, 7, 6])
	if not _write_file(formal_path, formal_bytes):
		check(false, "development mode fixture formal save writes")
	var client := FakeClient.new()
	var accepted: Array = []
	var debug_accepted: Array = []
	var ui = _make_launcher(formal_root, client, accepted)
	ui.debug_save_root = debug_root
	ui.launch_debug_accepted.connect(func(path: String): debug_accepted.append(path))
	check(not ui.development_mode and not ui._dev_toggle.button_pressed
		and ui._new.text == "新建世界",
		"development mode defaults to off")
	ui._dev_toggle.set_pressed_no_signal(true)
	ui._on_development_mode_toggled(true)
	check(ui.development_mode and client.development_mode
		and ui._new.text == "新建调试世界",
		"development mode toggle switches launcher and client")
	ui._new.pressed.emit()
	ui._name_input.text = "DebugSlot"
	ui._seed_input.text = "0x2A"
	ui._package_input.text = "user://pkg_a; user://pkg_b"
	ui._confirm.pressed.emit()
	check(client.started == [PackedByteArray()] and accepted.is_empty()
		and debug_accepted == [debug_root.path_join("DebugSlot.save")],
		"development mode creates isolated debug slot and emits debug launch")
	if client.started_options.size() == 1:
		var options: Dictionary = client.started_options[0]
		var debug_packages: PackedStringArray = options.get("packages", PackedStringArray())
		check(bool(options.get("debug", false))
			and int(options.get("seed", -1)) == 0x2A
			and debug_packages == PackedStringArray(["user://pkg_a", "user://pkg_b"]),
			"debug creation forwards seed, packages and debug flag")
	check(DirAccess.dir_exists_absolute(ProjectSettings.globalize_path(debug_root))
		and not FileAccess.file_exists(formal_root.path_join("DebugSlot.save")),
		"debug world directory is created without touching formal slots")
	check(FileAccess.get_file_as_bytes(formal_path) == formal_bytes,
		"debug creation keeps existing formal save bytes intact")
	ui.free()
	client.free()


func _check_limits(base: String) -> void:
	var root := base.path_join("limits-worlds")
	_write_file(root.path_join("Empty.save"), PackedByteArray())
	var oversized := PackedByteArray()
	oversized.resize(WORLD_SAVE.MAX_MANIFEST_BYTES + 1)
	_write_file(root.path_join("TooBig.save"), oversized)
	var client := FakeClient.new()
	var accepted: Array = []
	var ui = _make_launcher(root, client, accepted)
	check(ui._slot_paths.size() == 2, "size limit fixtures are listed")
	ui._slots.select(ui._slot_paths.find(root.path_join("TooBig.save")))
	ui._load.pressed.emit()
	check(client.started.is_empty() and ui._error.visible and ui._error.text.contains("上限"),
		"manifest larger than 8 MiB is rejected before start_world")
	check(not ui._busy, "oversized save failure leaves launcher usable")
	ui.free()
	client.free()


func _check_corruption(base: String) -> void:
	var root := base.path_join("corrupt-worlds")
	_write_file(root.path_join("BadJson.save"), "not json".to_utf8_buffer())
	var missing_path := root.path_join("MissingChunk.save")
	var missing_global := _snapshot_bytes(2)
	var missing_chunk := PackedByteArray([7, 7, 7])
	_write_save(missing_path, missing_global, [missing_chunk])
	DirAccess.remove_absolute(ProjectSettings.globalize_path(
		WORLD_SAVE.chunk_directory(missing_path).path_join(
			WORLD_SAVE.sha256_hex(missing_chunk))))
	var bad_path := root.path_join("BadChunk.save")
	var bad_global := _snapshot_bytes(3)
	var bad_chunk := PackedByteArray([8, 8, 8])
	_write_save(bad_path, bad_global, [bad_chunk])
	_write_file(WORLD_SAVE.chunk_directory(bad_path).path_join(
		WORLD_SAVE.sha256_hex(bad_chunk)), PackedByteArray([9, 9, 9]))
	var client := FakeClient.new()
	var accepted: Array = []
	var ui = _make_launcher(root, client, accepted)
	check(ui._slot_paths.size() == 3, "corrupt save fixtures are listed")
	for path in [root.path_join("BadJson.save"), missing_path, bad_path]:
		ui._slots.select(ui._slot_paths.find(path))
		ui._load.pressed.emit()
		check(client.started.is_empty() and ui._error.visible and not ui._busy
			and not ui._error.text.is_empty(),
			"corrupt save is rejected before start_world: %s" % path.get_file())
	ui.free()
	client.free()


func _check_world_save(base: String) -> void:
	var root := base.path_join("world-save-check")
	var path := root.path_join("World.save")
	var global_one := _snapshot_bytes(42)
	var chunk_a := PackedByteArray([1, 2, 3, 4])
	var chunk_b := PackedByteArray([5, 6, 7, 8])
	var chunk_c := PackedByteArray([9, 10, 11, 12])
	var hash_a := WORLD_SAVE.sha256_hex(chunk_a)
	var hash_b := WORLD_SAVE.sha256_hex(chunk_b)
	var hash_c := WORLD_SAVE.sha256_hex(chunk_c)
	var package_one := _package_bytes(global_one, [chunk_a, chunk_b, chunk_a])
	var built: Dictionary = WORLD_SAVE.build_package(global_one, [chunk_a, chunk_b, chunk_a])
	check(bool(built.get("ok", false)) and built.get("data", PackedByteArray()) == package_one,
		"package encoder matches the documented VXWORLD1 layout")
	var written: Dictionary = WORLD_SAVE.write_package(path, package_one)
	check(bool(written.get("ok", false)),
		"world_save writes manifest and content-addressed chunks")
	var chunks_dir := WORLD_SAVE.chunk_directory(path)
	var chunk_files := DirAccess.get_files_at(chunks_dir)
	chunk_files.sort()
	var initial_files := PackedStringArray([hash_a, hash_b])
	initial_files.sort()
	check(chunk_files == initial_files,
		"duplicate chunks are stored once and indexed by SHA256")
	var loaded: Dictionary = WORLD_SAVE.read_package(path)
	check(bool(loaded.get("ok", false)) and loaded.get("data", PackedByteArray()) == package_one,
		"world_save reconstructs the complete package from manifest and chunks")
	var manifest_text := FileAccess.get_file_as_string(path)
	var manifest_value: Variant = JSON.parse_string(manifest_text)
	var manifest_ok: bool = manifest_value is Dictionary \
		and int((manifest_value as Dictionary).get("format", 0)) == 1 \
		and (manifest_value as Dictionary).get("global_sha256", "") == WORLD_SAVE.sha256_hex(global_one) \
		and (manifest_value as Dictionary).get("chunks", []) == [hash_a, hash_b, hash_a]
	check(manifest_ok, "manifest stores global snapshot and ordered chunk hashes")

	var manifest_before := FileAccess.get_file_as_bytes(path)
	var orphan_hash := WORLD_SAVE.sha256_hex(PackedByteArray([250, 251]))
	_write_file(chunks_dir.path_join(orphan_hash), PackedByteArray([250, 251]))
	_write_file(chunks_dir.path_join("keep.txt"), PackedByteArray([1]))
	var global_two := _snapshot_bytes(43)
	var package_two := _package_bytes(global_two, [chunk_a, chunk_c])
	var updated: Dictionary = WORLD_SAVE.write_package(path, package_two)
	check(bool(updated.get("ok", false)), "incremental save replaces manifest")
	chunk_files = DirAccess.get_files_at(chunks_dir)
	chunk_files.sort()
	var expected_files := [hash_a, hash_c, "keep.txt"]
	expected_files.sort()
	check(chunk_files == PackedStringArray(expected_files),
		"only new chunks are added and stale chunk files are cleaned")
	check(not FileAccess.file_exists(chunks_dir.path_join(hash_b))
		and not FileAccess.file_exists(chunks_dir.path_join(orphan_hash)),
		"unreferenced chunk content is removed after commit")
	check(FileAccess.file_exists(chunks_dir.path_join("keep.txt")),
		"cleanup only deletes content-addressed chunk files")
	loaded = WORLD_SAVE.read_package(path)
	check(bool(loaded.get("ok", false)) and loaded.get("data", PackedByteArray()) == package_two,
		"incremental save reads back as the new complete package")
	check(FileAccess.get_file_as_bytes(path) != manifest_before,
		"manifest is atomically replaced with the new generation")

	_write_file(chunks_dir.path_join(hash_a), PackedByteArray([0, 0, 0, 0]))
	updated = WORLD_SAVE.write_package(path, package_two)
	check(bool(updated.get("ok", false)) and FileAccess.get_file_as_bytes(
		chunks_dir.path_join(hash_a)) == chunk_a,
		"unchanged content-addressed chunk is repaired and not duplicated")
	loaded = WORLD_SAVE.read_package(path)
	check(bool(loaded.get("ok", false)) and loaded.get("data", PackedByteArray()) == package_two,
		"repaired chunk restores valid package")

	var good_manifest := FileAccess.get_file_as_bytes(path)
	var failed: Dictionary = WORLD_SAVE.write_package(path, PackedByteArray([1, 2, 3]))
	check(not bool(failed.get("ok", false))
		and FileAccess.get_file_as_bytes(path) == good_manifest
		and bool(WORLD_SAVE.read_package(path).get("ok", false)),
		"failed save keeps the previous manifest and chunks intact")

	_write_file(chunks_dir.path_join(hash_a), PackedByteArray([1, 1, 1, 1]))
	check(not bool(WORLD_SAVE.read_package(path).get("ok", false)),
		"corrupted chunk is rejected on read")
	_write_file(chunks_dir.path_join(hash_a), chunk_a)
	check(bool(WORLD_SAVE.read_package(path).get("ok", false)),
		"read succeeds after chunk repair")

	check(not bool(WORLD_SAVE.parse_package(PackedByteArray()).get("ok", false)),
		"empty package is rejected")
	var bad_magic := package_two.duplicate()
	bad_magic[0] = 0
	check(not bool(WORLD_SAVE.parse_package(bad_magic).get("ok", false)),
		"bad package magic is rejected")
	var trailing := package_two.duplicate()
	trailing.append(0)
	check(not bool(WORLD_SAVE.parse_package(trailing).get("ok", false)),
		"trailing package bytes are rejected")
	var truncated := package_two.slice(0, package_two.size() - 1)
	check(not bool(WORLD_SAVE.parse_package(truncated).get("ok", false)),
		"truncated package is rejected")
	check(not bool(WORLD_SAVE.parse_package(
		_package_bytes(_snapshot_bytes(
			1, _int_constant(&"SNAPSHOT_VERSION") + 1), [chunk_a])).get("ok", false)),
		"non-current global snapshot is rejected")
	var oversized_chunk := PackedByteArray()
	oversized_chunk.resize(_int_constant(&"MAX_CHUNK_BYTES") + 1)
	check(not bool(WORLD_SAVE.build_package(global_one, [oversized_chunk]).get("ok", false)),
		"chunk over native max chunk bytes is rejected")
	check(not bool(WORLD_SAVE.build_package(global_one, [PackedByteArray()]).get("ok", false)),
		"empty chunk is rejected")
	var oversized_global := PackedByteArray()
	oversized_global.resize(_int_constant(&"MAX_GLOBAL_BYTES") + 1)
	check(not bool(WORLD_SAVE.build_package(oversized_global, []).get("ok", false)),
		"global snapshot over native max global bytes is rejected")
	check(not bool(WORLD_SAVE.write_package("res://bad.save", package_two).get("ok", false))
		and not bool(WORLD_SAVE.read_package("user://../bad.save").get("ok", false)),
		"world_save rejects paths outside user://")


func _check_world_game(base: String) -> void:
	var root := base.path_join("game-saves")
	var nested := root.path_join("Nested").path_join("World.save")
	var client := FakeClient.new()
	var manager := FakeManager.new()
	var game = _make_game(client, manager)
	game._playing = true
	game._save_path = nested
	var error = await game._save_current()
	check(error == OK, "save_current succeeds")
	check(client.saves == [nested] and client.save_parent_ready == [true],
		"save_current creates user:// subfolder before awaiting client.save_world")
	check(FileAccess.get_file_as_bytes(nested) == client.next_save_data,
		"save_current writes through the current client save_world")
	var saves_before := client.saves.size()
	game._save_path = "res://bad.save"
	check(await game._save_current() == ERR_INVALID_PARAMETER, "non user:// save path rejected")
	game._save_path = "user://../escape.save"
	check(await game._save_current() == ERR_INVALID_PARAMETER, "traversal save path rejected")
	check(client.saves.size() == saves_before, "invalid save paths never call client.save_world")
	game.free()
	client.free()

	client = FakeClient.new()
	manager = FakeManager.new()
	var pause := FakePauseMenu.new()
	game = _make_game(client, manager, pause)
	game._playing = true
	game._save_path = root.path_join("FailReturn.save")
	client.save_error = ERR_FILE_CANT_WRITE
	await game._on_world_list_requested()
	check(game._playing and not game._returning and manager.stops == 0,
		"return save failure stays in game and does not stop backend")
	check(game._save_dialog != null and pause.resets >= 1,
		"return save failure shows retry dialog and resets world list button")
	client.save_error = OK
	game._dismiss_save_dialog()
	await process_frame
	await game._on_world_list_requested()
	check(game._returning and manager.stops == 1,
		"retrying return after save failure saves and stops backend")
	game.free()
	client.free()

	client = FakeClient.new()
	manager = FakeManager.new()
	pause = FakePauseMenu.new()
	game = _make_game(client, manager, pause)
	game._playing = true
	game._save_path = root.path_join("FailQuit.save")
	client.save_error = ERR_FILE_CANT_WRITE
	await game._request_quit()
	check(game._playing and not game._closing and not game._quitting and manager.stops == 0,
		"window close/quit save failure stays in game")
	check(game._save_dialog != null and pause.resets >= 1,
		"window close/quit save failure shows retry dialog")
	client.save_error = OK
	game._dismiss_save_dialog()
	await process_frame
	await game._request_quit()
	check(game._quitting and not game._closing and manager.stops == 1,
		"window close/quit retry saves then requests backend stop")
	game.free()
	client.free()

	client = FakeClient.new()
	manager = FakeManager.new()
	game = _make_game(client, manager)
	game._on_launch_accepted("user://worlds/Pending.save")
	check(game._starting and not game._playing, "launch waits for bev_started before entering game")
	await game._on_world_list_requested()
	check(client.saves.is_empty() and manager.stops == 0,
		"saving is unavailable before bev_started/playing")
	game.free()
	client.free()

	client = FakeClient.new()
	manager = FakeManager.new()
	var fake_launcher := FakeLauncher.new()
	game = _make_game(client, manager)
	game.add_child(fake_launcher)
	game._launcher = fake_launcher
	game._on_launch_accepted("user://worlds/Error.save")
	game._on_error("save.invalid", "bad snapshot", 1)
	check(not game._starting and not game._playing
		and fake_launcher.failed_message.contains("save.invalid") and manager.stop_blocks == 0,
		"start error returns to launcher without re-entering the manager during its signal")
	game.free()
	client.free()

	# 调试启动只接受隔离目录，正式路径不会进入调试启动流程。
	var debug_root := base.path_join("game-debug-worlds")
	client = FakeClient.new()
	game = _make_game(client, FakeManager.new())
	game.debug_save_root = debug_root
	var formal_launch_path := root.path_join("FormalLaunch.save")
	game._on_debug_launch_accepted(formal_launch_path)
	check(not game._starting and not game._starting_debug and game._save_path.is_empty(),
		"debug launch rejects save path outside debug directory")
	var debug_launch_path := debug_root.path_join("DebugLaunch.save")
	game._on_debug_launch_accepted(debug_launch_path)
	check(game._starting and game._starting_debug
		and game._pending_debug_path == debug_launch_path
		and game._save_path == debug_launch_path,
		"debug launch records isolated debug path")
	game.free()
	client.free()

	# 调试世界保存隔离：调试会话拒绝正式路径，合法调试槽位不改写正式存档。
	var formal_path := root.path_join("FormalDebug.save")
	var formal_bytes := PackedByteArray([4, 3, 2, 1])
	_write_file(root.path_join("Seed"), PackedByteArray([1]))
	_write_file(formal_path, formal_bytes)
	client = FakeClient.new()
	manager = FakeManager.new()
	game = _make_game(client, manager)
	game.debug_save_root = debug_root
	game._playing = true
	game._debug_world = true
	game._save_path = formal_path
	var rejected_error = await game._save_current()
	check(rejected_error == ERR_INVALID_PARAMETER and client.saves.is_empty()
		and FileAccess.get_file_as_bytes(formal_path) == formal_bytes,
		"debug world rejects formal save path without overwriting")
	var debug_path := debug_root.path_join("QuickDebug.save")
	game._save_path = debug_path
	var debug_error = await game._save_current()
	check(debug_error == OK and client.saves == [debug_path]
		and FileAccess.get_file_as_bytes(formal_path) == formal_bytes,
		"debug world saves only to isolated debug slot")
	game.free()
	client.free()

	# 快速重建成功与编译失败：失败显示诊断并保留当前会话，不保存也不改路径。
	client = FakeClient.new()
	client.development_mode = true
	manager = FakeManager.new()
	game = _make_game(client, manager)
	game.debug_save_root = debug_root
	game._playing = true
	game._debug_world = true
	game._save_path = debug_path
	game._on_rebuild_debug_requested()
	check(client.rebuild_calls == 1 and game._rebuilding,
		"quick rebuild requests candidate world without saving current progress")
	game._on_error("compiled_survival.packages",
		"编译生存装配失败：lab/data/components.jsonc:$: line 4 column 5: 解析失败", 1)
	check(game._playing and not game._rebuilding and manager.stops == 0
		and client.saves.is_empty() and game._save_path == debug_path,
		"rebuild compile failure keeps current debug session and save path")
	check(game._rebuild_dialog != null
		and game._rebuild_dialog.dialog_text.contains("lab/data/components.jsonc")
		and game._rebuild_dialog.dialog_text.contains("line 4"),
		"rebuild failure dialog includes source file and location")
	check(game._failure_dialog == null,
		"rebuild failure does not use destructive runtime failure dialog")
	game._dismiss_rebuild_dialog()
	game._on_rebuild_debug_requested()
	game._on_bev_started(1)
	check(game._playing and not game._rebuilding and game._debug_world
		and game._save_path == debug_path and manager.stops == 0 and client.saves.is_empty(),
		"rebuild success keeps debug slot without writing formal save")
	game.free()
	client.free()

	# 正式世界或未开启开发模式时拒绝快速重建。
	client = FakeClient.new()
	client.development_mode = true
	game = _make_game(client, FakeManager.new())
	game.debug_save_root = debug_root
	game._playing = true
	game._debug_world = false
	game._save_path = formal_path
	game._on_rebuild_debug_requested()
	check(client.rebuild_calls == 0 and game._rebuild_dialog != null,
		"formal restored world cannot quick-rebuild")
	game._dismiss_rebuild_dialog()
	game._debug_world = true
	game._save_path = debug_path
	client.development_mode = false
	game._on_rebuild_debug_requested()
	check(client.rebuild_calls == 0 and game._rebuild_dialog != null
		and game._rebuild_dialog.dialog_text.contains("开发模式"),
		"disabled development mode blocks quick rebuild")
	game._dismiss_rebuild_dialog()
	game.free()
	client.free()


func _check_mobile(base: String) -> void:
	check(not Input.emulate_mouse_from_touch, "touch test runs without mouse emulation")
	var save_root := base.path_join("mobile-worlds")
	var existing_package := _write_save(save_root.path_join("Existing.save"),
		_snapshot_bytes(5), [PackedByteArray([4, 5, 6])])
	if existing_package.is_empty():
		check(false, "mobile fixture save writes")
	for index in 12:
		_write_file(save_root.path_join("Save%02d.save" % index), PackedByteArray([index]))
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
	var client := FakeClient.new()
	var accepted: Array = []
	ui.client = client
	ui.save_root = save_root
	ui.launch_accepted.connect(func(path: String): accepted.append(path))
	viewport.add_child(menu)
	menu.set_process(false)
	await process_frame
	menu._layout(portrait_safe)
	await process_frame
	var scroll: TouchScrollContainer = menu.scroll
	check(portrait_safe.encloses(_rect(scroll)) and scroll.scale.x > 1.0,
		"portrait launcher scales inside the safe area")
	check(ui._slot_paths.size() == 13
		and ui._slot_paths.has(save_root.path_join("Existing.save")),
		"mobile lists independent save files")
	_tap(viewport, ui._slots._toggle)
	await process_frame
	await _check_choice(viewport, ui._slots)
	client.start_ok = false
	_tap(viewport, ui._load)
	await process_frame
	check(client.started == [existing_package] and ui._error.visible,
		"touch load passes reconstructed package bytes and shows rejected start")
	client.start_ok = true
	_tap(viewport, ui._new)
	await process_frame
	await process_frame
	check(ui._draft.visible and not ui._home.visible, "touch opens naming draft")
	_check_form_layout(ui, scroll, false)
	check(not quit_on_go_back, "Android back is handled by the UI instead of SceneTree.quit()")
	ui._name_input.text = "Canceled by Back"
	root.propagate_notification(Node.NOTIFICATION_WM_GO_BACK_REQUEST)
	check(ui._home.visible and not ui._draft.visible, "Android back cancels naming draft")
	await process_frame
	_tap(viewport, ui._new)
	await process_frame
	await process_frame
	ui._name_input.release_focus()
	_tap(viewport, ui._name_input)
	check(ui._name_input.has_focus() and ui._name_input.is_editing(),
		"tap starts native name editing")
	ui._name_input.text = "Mobile"
	ui._name_input.release_focus()
	viewport.size = landscape_size
	await process_frame
	menu._layout(landscape_safe)
	await process_frame
	check(landscape_safe.encloses(_rect(scroll)), "landscape form fits asymmetric safe-area bounds")
	_check_form_layout(ui, scroll, true)
	viewport.size = portrait_size
	await process_frame
	menu._layout(portrait_safe)
	await process_frame
	_check_form_layout(ui, scroll, false)
	check(ui._name_input.text == "Mobile", "layout switch preserves the draft name")
	_tap(viewport, ui._confirm)
	await process_frame
	check(client.started.back() == PackedByteArray()
		and accepted == [save_root.path_join("Mobile.save")]
		and not FileAccess.file_exists(save_root.path_join("Mobile.save")),
		"touch confirmation starts a new world and leaves file writing to save_world")
	menu.free()

	viewport.size = landscape_size
	await process_frame
	menu = MENU.instantiate()
	menu._mobile = false
	ui = menu.get_node("Scroll/Launcher")
	var empty_root := base.path_join("desktop-empty-worlds")
	var desktop_client := FakeClient.new()
	var desktop_accepted: Array = []
	ui.client = desktop_client
	ui.save_root = empty_root
	ui.launch_accepted.connect(func(path: String): desktop_accepted.append(path))
	viewport.add_child(menu)
	await process_frame
	menu._layout(Rect2(0, 0, 2160, 1080))
	await process_frame
	scroll = menu.scroll
	var home_width := scroll.size.x
	_tap(viewport, ui._new)
	await process_frame
	_check_form_layout(ui, scroll, true)
	check(scroll.size.x > home_width, "the desktop naming page widens without resizing the viewport")
	_tap(viewport, ui._cancel_button)
	await process_frame
	check(ui._home.visible and is_equal_approx(scroll.size.x, home_width),
		"cancel restores the compact home page")
	_tap(viewport, ui._new)
	await process_frame
	ui._name_input.text = "Base"
	_tap(viewport, ui._confirm)
	check(desktop_client.started == [PackedByteArray()]
		and desktop_client.started_options.size() == 1
		and int(desktop_client.started_options[0].get("seed", -1)) == 0x00C0FFEE
		and desktop_accepted == [empty_root.path_join("Base.save")]
		and DirAccess.dir_exists_absolute(ProjectSettings.globalize_path(empty_root)),
		"missing save directory still allows naming a new world and is created")
	menu.free()
	viewport.free()
	client.free()
	desktop_client.free()


func _check_form_layout(ui, scroll: TouchScrollContainer, wide: bool) -> void:
	var form := _rect(ui._form_pane)
	var info := _rect(ui._info_pane)
	var actions := _rect(ui._actions)
	if wide:
		check(is_equal_approx(form.position.y, info.position.y) and form.end.x < info.position.x,
			"wide form puts the info pane to the right of the name field")
	else:
		check(is_equal_approx(form.position.x, info.position.x) and form.end.y < info.position.y,
			"narrow form stacks the info pane below the name field")
	var bounds := _rect(scroll).grow(1.0)
	for pane: Rect2 in [form, info, actions]:
		check(pane.position.x >= bounds.position.x and pane.end.x <= bounds.end.x,
			"a pane or footer extends beyond the scroll width: %s vs %s" % [pane, bounds])
	check(not scroll.get_h_scroll_bar().visible, "the form needs only vertical scrolling")
	check(actions.position.y > maxf(form.end.y, info.end.y), "confirmation belongs below both panes")


func _check_choice(viewport: Viewport, choice: Control) -> void:
	check(choice._items.is_visible_in_tree(), "save picker opens a touchable list")
	_tap(viewport, choice._items.get_child(0))
	check(not choice._items.is_visible_in_tree(), "selecting a save closes the inline list")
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


func _remove_dir(path: String) -> void:
	var absolute := ProjectSettings.globalize_path(path)
	if not DirAccess.dir_exists_absolute(absolute):
		return
	for file in DirAccess.get_files_at(absolute):
		DirAccess.remove_absolute(absolute.path_join(file))
	for folder in DirAccess.get_directories_at(absolute):
		_remove_dir(absolute.path_join(folder))
	DirAccess.remove_absolute(absolute)


func check(ok: bool, label: String) -> void:
	if not ok:
		failures.append(label)
