extends SceneTree
## 编译生存快照集成测试（真实 BevyAppManager + BevyClient，COMPILED_SURVIVAL）。
##
## 覆盖：
## - Mode.COMPILED_SURVIVAL（autostart=false）下 start_world() 空数组新建；
## - 暂停时 capture_save / request_save_bytes + take_save_bytes 导出完整包；
## - save_world() 写入 VXWORLD1 增量清单+内容寻址区块，拒绝非法路径；
## - 停止后用非空完整包 start_world(data) 恢复，tick 从保存点继续且字段帧恢复；
## - 损坏快照被后端拒绝，不会悄悄新建空世界。

const CLIENT := preload("res://bevy_client/bevy_client.gd")
const WORLD_SAVE := preload("res://bevy_client/world_save.gd")
const START_TIMEOUT_MS := 90000
const FIELD_TIMEOUT_MS := 45000
const STOP_TIMEOUT_MS := 45000
const SAVE_TIMEOUT_MS := 45000
const MIN_SAVED_TICK := 30
const HUNGER_ALIASES := ["hunger_current", "hunger_max"]
const SAVE_PATH := "user://compiled_survival_snapshot_test.save"
const CONTENT_ROOT := "user://compiled_survival_content_test"
const CONTENT_PACKAGE := "user://compiled_survival_content_test/probe"
const CONTENT_SAVE_PATH := "user://compiled_survival_content_test.save"
const CUSTOM_SEED := 0x5EED
const DEBUG_SAVE_PATH := "user://debug_worlds/quick_debug_test.save"
const FORMAL_ISOLATION_SAVE_PATH := "user://compiled_survival_snapshot_fixture/worlds/formal_isolation_test.save"

var _manager: Node
var _client
var _checks := 0
var _failures: Array[String] = []
var _started_count := 0
var _paused_count := 0
var _stopped_codes: Array[int] = []
var _error_code := ""
var _error_message := ""
var _error_session := 0


func _initialize() -> void:
	call_deferred("run")


func run() -> void:
	if not ClassDB.class_exists("BevyAppManager"):
		_fail("missing native class BevyAppManager")
		_finish()
		return
	_manager = ClassDB.instantiate("BevyAppManager")
	if _manager == null:
		_fail("cannot instantiate BevyAppManager")
		_finish()
		return
	root.add_child(_manager)
	_manager.connect("bev_started", _on_started)
	_manager.connect("bev_paused", _on_paused)
	_manager.connect("bev_stopped", _on_stopped)
	_manager.connect("bev_error", _on_error)
	for method in [
		"start_bevy_compiled_survival_with_options", "restore_bevy_compiled_survival",
		"request_save_bytes", "take_save_bytes", "take_field_frame",
		"take_packed_streams",
		"pause_bevy", "request_stop", "stop_bevy", "is_bevy_running",
	]:
		_check(_manager.has_method(method), "native node exposes %s()" % method)
	for constant in WORLD_SAVE.REQUIRED_CONSTANTS:
		_check(ClassDB.class_has_integer_constant(&"BevyAppManager", constant),
			"BevyAppManager registers native save constant %s" % constant)
	_check(not _manager.has_method("start_bevy_compiled_survival"),
		"native node no longer exposes legacy start_bevy_compiled_survival()")
	if not _failures.is_empty():
		_finish()
		return

	_client = CLIENT.new()
	_client.manager_path = _manager.get_path()
	_client.mode = CLIENT.Mode.COMPILED_SURVIVAL
	_client.autostart = false
	_client.enable_input = false
	root.add_child(_client)
	# 由探针主动从 manager 取字段帧并控制节奏，不让 _process 抢先消费。
	_client.set_process(false)
	_check(int(CLIENT.Mode.STREAMING) == 4 and int(CLIENT.Mode.COMPILED_SURVIVAL) == 5,
		"enum values stay stable (STREAMING=4, COMPILED_SURVIVAL=5)")
	_check(_client.has_method("start_world") and _client.has_method("capture_save")
		and _client.has_method("save_world"),
		"client exposes start_world/capture_save/save_world")
	_remove_save_file()
	_remove_content_fixture()

	await _exercise_new_save_and_restore()
	await _exercise_content_package_and_seed_roundtrip()
	await _exercise_debug_rebuild_isolation()
	await _exercise_corrupt_restore()
	_finish()


func _exercise_new_save_and_restore() -> void:
	_error_code = ""
	_error_message = ""
	var started_before := _started_count
	_check(_client.start_world() == true, "start_world() with empty data is accepted")
	if not await _wait_started(started_before):
		_fail("new world did not start within %d ms (error=%s: %s)" % [
			START_TIMEOUT_MS, _error_code, _error_message])
		return
	if not await _wait_client_started():
		_fail("BevyClient did not observe bev_started")
		return
	_check(_manager.is_bevy_running(), "new world backend is running")
	var initial_frame := await _wait_field_frame()
	_validate_hunger_frame(initial_frame, "new world")

	var running_bytes := await _capture_running_until_tick(MIN_SAVED_TICK)
	if running_bytes.is_empty():
		await _stop_backend()
		return
	var before_pause_tick := _snapshot_tick(running_bytes)
	_check(before_pause_tick >= MIN_SAVED_TICK,
		"running snapshot advanced to tick %d" % before_pause_tick)

	if not await _pause():
		await _stop_backend()
		return
	var direct_bytes := await _request_manager_save()
	_check(_valid_snapshot(direct_bytes, "manager snapshot"),
		"request_save_bytes/take_save_bytes exports while paused")
	var captured: PackedByteArray = await _client.capture_save()
	_check(_valid_snapshot(captured, "captured snapshot"),
		"capture_save exports while paused")
	if captured.is_empty():
		await _stop_backend()
		return
	var saved_tick := _snapshot_tick(captured)
	_check(saved_tick >= MIN_SAVED_TICK,
		"paused snapshot tick=%d >= %d" % [saved_tick, MIN_SAVED_TICK])
	if not direct_bytes.is_empty():
		_check(_snapshot_tick(direct_bytes) == saved_tick,
			"manager and client exports share paused tick %d" % saved_tick)

	await _exercise_save_world(saved_tick, captured)
	var saved := _read_package(SAVE_PATH)
	_check(saved == captured,
		"saved manifest and chunks reconstruct the complete paused snapshot")

	await _stop_backend()
	if saved.is_empty():
		return

	# 恢复非空快照：tick 从保存点继续，不是新建空世界。
	_error_code = ""
	_error_message = ""
	var restore_before := _started_count
	_check(_client.start_world(saved) == true,
		"start_world() with non-empty snapshot is accepted")
	if not await _wait_started(restore_before):
		_fail("restored world did not start within %d ms (error=%s: %s)" % [
			START_TIMEOUT_MS, _error_code, _error_message])
		return
	if not await _wait_client_started():
		_fail("BevyClient did not observe restored bev_started")
		return
	_check(_manager.is_bevy_running(), "restored world backend is running")
	var restored_frame := await _wait_field_frame()
	_validate_hunger_frame(restored_frame, "restored world")
	var paused_restored := await _pause()
	if paused_restored:
		var restored_bytes: PackedByteArray = await _client.capture_save()
		if _valid_snapshot(restored_bytes, "restored snapshot"):
			var restored_tick := _snapshot_tick(restored_bytes)
			_check(restored_tick >= saved_tick,
				"restore continues from saved tick %d (got %d)" % [saved_tick, restored_tick])
	await _stop_backend()


func _exercise_save_world(saved_tick: int, captured: PackedByteArray) -> void:
	_check((await _client.save_world("res://bad.save")) == ERR_INVALID_PARAMETER,
		"save_world rejects non-user path")
	_check((await _client.save_world("user://")) == ERR_INVALID_PARAMETER,
		"save_world rejects empty file name")
	_check((await _client.save_world("user://../escape.save")) == ERR_INVALID_PARAMETER,
		"save_world rejects parent traversal")
	var error: Error = await _client.save_world(SAVE_PATH)
	_check(error == OK, "save_world writes explicit user:// path (error=%d)" % error)
	var manifest_disk := _read_file(SAVE_PATH)
	var parsed: Variant = JSON.parse_string(manifest_disk.get_string_from_utf8())
	_check(parsed is Dictionary and int((parsed as Dictionary).get("format", 0)) == 1,
		"save_world writes VXWORLD1 manifest")
	var disk := _read_package(SAVE_PATH)
	if _valid_snapshot(disk, "saved package"):
		_check(disk == captured,
			"saved manifest and chunks reconstruct the captured package")
		_check(_snapshot_tick(disk) == saved_tick,
			"saved package keeps paused tick %d" % saved_tick)
	else:
		_fail("saved file missing or malformed")

	var chunks_dir := WORLD_SAVE.chunk_directory(SAVE_PATH)
	var files_before := DirAccess.get_files_at(chunks_dir)
	files_before.sort()
	var manifest_before := _read_file(SAVE_PATH)
	var second_error: Error = await _client.save_world(SAVE_PATH)
	_check(second_error == OK, "second save_world succeeds (error=%d)" % second_error)
	var files_after := DirAccess.get_files_at(chunks_dir)
	files_after.sort()
	_check(_read_file(SAVE_PATH) == manifest_before and files_after == files_before,
		"unchanged save reuses existing chunks and rewrites manifest deterministically")
	var package_info: Dictionary = WORLD_SAVE.parse_package(captured)
	if bool(package_info.get("ok", false)):
		var chunks: Array = package_info.get("chunks", [])
		for raw_chunk in chunks:
			var chunk: PackedByteArray = raw_chunk
			var chunk_hash := WORLD_SAVE.sha256_hex(chunk)
			_check(FileAccess.file_exists(chunks_dir.path_join(chunk_hash)),
				"saved chunk exists by SHA256: %s" % chunk_hash.substr(0, 8))
		if not chunks.is_empty():
			var first_chunk: PackedByteArray = chunks[0]
			var first_hash := WORLD_SAVE.sha256_hex(first_chunk)
			var first_path := chunks_dir.path_join(first_hash)
			var corrupt := first_chunk.duplicate()
			if corrupt.is_empty():
				corrupt.append(1)
			else:
				corrupt[0] = (int(corrupt[0]) + 1) & 0xFF
			var writer := FileAccess.open(first_path, FileAccess.WRITE)
			if writer != null:
				writer.store_buffer(corrupt)
				writer.close()
			var corrupted_read: Dictionary = WORLD_SAVE.read_package(SAVE_PATH)
			_check(not bool(corrupted_read.get("ok", false)),
				"corrupted chunk is rejected by save reader")
			var repair := FileAccess.open(first_path, FileAccess.WRITE)
			if repair != null:
				repair.store_buffer(first_chunk)
				repair.close()
			_check(bool(WORLD_SAVE.read_package(SAVE_PATH).get("ok", false)),
				"restored chunk reads back intact")


func _exercise_content_package_and_seed_roundtrip() -> void:
	if not _write_content_package():
		_fail("cannot write API4 content package fixture")
		return
	var package_path := ProjectSettings.globalize_path(CONTENT_PACKAGE)
	_error_code = ""
	_error_message = ""
	var started_before := _started_count
	_check(_client.start_world(PackedByteArray(), {
		"seed": CUSTOM_SEED,
		"packages": PackedStringArray([package_path]),
	}), "new world accepts API4 content package and custom seed")
	if not await _wait_started(started_before):
		_fail("content package world did not start (error=%s: %s)" % [
			_error_code, _error_message])
		return
	if not await _wait_client_started():
		_fail("BevyClient did not observe content package world startup")
		return
	var initial_frame := await _wait_field_frame()
	_validate_hunger_frame(initial_frame, "content package world")
	var captured: PackedByteArray = await _capture_running_until_tick(MIN_SAVED_TICK)
	if captured.is_empty():
		await _stop_backend()
		return
	var saved_tick := _snapshot_tick(captured)
	_check(await _client.save_world(CONTENT_SAVE_PATH) == OK,
		"content package world saves through existing manifest storage")
	var saved := _read_package(CONTENT_SAVE_PATH)
	await _stop_backend()
	if saved.is_empty():
		return

	# 创建后修改并移除原内容包；恢复只能使用存档内冻结定义与参数。
	_write_content_package("{\"components\":[]}")
	_remove_dir(ProjectSettings.globalize_path(CONTENT_PACKAGE))
	_error_code = ""
	_error_message = ""
	var restore_before := _started_count
	_check(_client.start_world(saved), "restore accepted after content package removed")
	if not await _wait_started(restore_before):
		_fail("saved world did not restore without content package (error=%s: %s)" % [
			_error_code, _error_message])
		return
	if not await _wait_client_started():
		_fail("BevyClient did not observe restore without content package")
		return
	var restored_frame := await _wait_field_frame()
	_validate_hunger_frame(restored_frame, "restored content package world")
	if await _pause():
		var restored_bytes: PackedByteArray = await _client.capture_save()
		if _valid_snapshot(restored_bytes, "restored content package snapshot"):
			_check(_snapshot_tick(restored_bytes) >= saved_tick,
				"restored content package world continues from tick %d" % saved_tick)
	await _stop_backend()
	_remove_content_fixture()


func _exercise_debug_rebuild_isolation() -> void:
	if not _write_content_package():
		_fail("cannot write API4 content package for debug rebuild")
		return
	var package_path := ProjectSettings.globalize_path(CONTENT_PACKAGE)
	var formal_marker := PackedByteArray([11, 22, 33, 44, 55])
	if not _write_fixture_bytes(FORMAL_ISOLATION_SAVE_PATH, formal_marker):
		_fail("cannot write formal isolation fixture")
		return
	_client.set_development_mode(true)
	_error_code = ""
	_error_message = ""
	var started_before := _started_count
	_check(_client.start_world(PackedByteArray(), {
		"seed": CUSTOM_SEED,
		"packages": PackedStringArray([package_path]),
		"debug": true,
	}), "debug world accepts isolated new-world options")
	if not await _wait_started(started_before):
		_fail("debug world did not start (error=%s: %s)" % [_error_code, _error_message])
		_cleanup_debug_isolation()
		return
	if not await _wait_client_started():
		_fail("BevyClient did not observe debug world startup")
		_cleanup_debug_isolation()
		return
	var active_session: int = _client.session_ticket()
	_check(active_session > 0, "BevyClient binds the debug world session ticket")
	var initial_frame := await _wait_field_frame()
	_validate_hunger_frame(initial_frame, "debug world")
	_check(await _client.save_world(FORMAL_ISOLATION_SAVE_PATH) == ERR_INVALID_PARAMETER,
		"debug world rejects formal save path")
	_check(_read_file(FORMAL_ISOLATION_SAVE_PATH) == formal_marker,
		"rejected formal save leaves formal fixture intact")
	var first_bytes := await _capture_running_until_tick(MIN_SAVED_TICK)
	if first_bytes.is_empty():
		_cleanup_debug_isolation()
		return
	_check(_valid_snapshot(first_bytes, "debug world snapshot"),
		"debug world runs and captures snapshots")
	_check(await _client.save_world(DEBUG_SAVE_PATH) == OK,
		"debug world saves only into isolated debug directory")
	_check(_read_file(FORMAL_ISOLATION_SAVE_PATH) == formal_marker,
		"debug world save does not touch formal save")
	var debug_tick := _snapshot_tick(first_bytes)

	# 最新 JSONC 含语法错误：一键重建必须报告文件/位置，且候选失败不替换当前会话。
	var broken := '{"components":[{"id":"probe:marker","type_id":7401,"version":1,"persist":true,"fields":{"value":{"id":1,"type":"i32","default": nope}}}]}'
	if not _write_content_package(broken):
		_fail("cannot write broken JSONC fixture")
		_cleanup_debug_isolation()
		return
	_error_code = ""
	_error_message = ""
	var failed_rebuild_before := _started_count
	_check(_client.rebuild_debug_world(),
		"quick rebuild submits latest JSONC with same seed and packages")
	if not await _wait_error():
		_fail("broken JSONC rebuild did not emit bev_error")
		_cleanup_debug_isolation()
		return
	_check(_started_count == failed_rebuild_before,
		"failed debug rebuild never emits bev_started")
	_check(_error_code == "compiled_survival.packages",
		"failed debug rebuild reports package compile error (got %s)" % _error_code)
	_check(_error_message.contains("probe/data/components.jsonc"),
		"compile failure identifies source file: %s" % _error_message)
	_check(_error_message.contains("line ") or _error_message.contains("column"),
		"compile failure identifies source position: %s" % _error_message)
	_check(_manager.is_bevy_running(),
		"failed debug rebuild keeps current backend session alive")
	_check(_client.session_ticket() == active_session,
		"failed candidate keeps the active session ticket on the client")
	_check(_error_session > active_session,
		"failed candidate reports its own higher session ticket (%d > %d)" % [
			_error_session, active_session])
	_check(_read_file(FORMAL_ISOLATION_SAVE_PATH) == formal_marker,
		"compile failure does not touch formal save")
	var after_failure := await _capture_running_until_tick(debug_tick)
	if _valid_snapshot(after_failure, "snapshot after failed rebuild"):
		_check(_snapshot_tick(after_failure) >= debug_tick,
			"current session keeps running after failed rebuild")

	# 修复 JSONC 后同种子重建成功；仍只允许调试槽位保存。
	if not _write_content_package():
		_fail("cannot restore valid JSONC fixture")
		_cleanup_debug_isolation()
		return
	_error_code = ""
	_error_message = ""
	var rebuild_before := _started_count
	_check(_client.rebuild_debug_world(), "debug rebuild retries after JSONC fix")
	if not await _wait_started(rebuild_before):
		_fail("rebuilt debug world did not start (error=%s: %s)" % [
			_error_code, _error_message])
		_cleanup_debug_isolation()
		return
	if not await _wait_client_ticket_above(_error_session):
		_fail("BevyClient did not bind the replacement debug session ticket")
		_cleanup_debug_isolation()
		return
	_check(_client.session_ticket() > _error_session,
		"replacement session uses a new ticket instead of reusing the failed candidate")
	var rebuilt_session: int = _client.session_ticket()
	_check(rebuilt_session > active_session,
		"replacement session advances beyond the previous active ticket")
	var rebuilt_frame := await _wait_field_frame()
	_validate_hunger_frame(rebuilt_frame, "rebuilt debug world")
	_check(_manager.is_bevy_running(), "rebuilt debug world backend is running")
	_check(await _client.save_world(DEBUG_SAVE_PATH) == OK,
		"rebuilt debug world saves into isolated debug slot")
	_check(_read_file(FORMAL_ISOLATION_SAVE_PATH) == formal_marker,
		"rebuilt debug world save keeps formal save intact")
	await _stop_backend()
	_client.set_development_mode(false)
	_cleanup_debug_isolation()


func _write_fixture_bytes(path: String, data: PackedByteArray) -> bool:
	var directory := ProjectSettings.globalize_path(path.get_base_dir())
	if DirAccess.make_dir_recursive_absolute(directory) != OK:
		return false
	var file := FileAccess.open(path, FileAccess.WRITE)
	if file == null:
		return false
	file.store_buffer(data)
	file.close()
	return true


func _cleanup_debug_isolation() -> void:
	_remove_save_at(DEBUG_SAVE_PATH)
	var formal := ProjectSettings.globalize_path(FORMAL_ISOLATION_SAVE_PATH)
	if FileAccess.file_exists(formal):
		DirAccess.remove_absolute(formal)
	_remove_content_fixture()


func _wait_error() -> bool:
	var deadline := Time.get_ticks_msec() + START_TIMEOUT_MS
	while _error_code.is_empty() and Time.get_ticks_msec() < deadline:
		await process_frame
	return not _error_code.is_empty()


func _write_content_package(overrides: String = "") -> bool:
	_remove_dir(ProjectSettings.globalize_path(CONTENT_ROOT))
	if DirAccess.make_dir_recursive_absolute(
			ProjectSettings.globalize_path(CONTENT_PACKAGE.path_join("data"))) != OK:
		return false
	var manifest := FileAccess.open(CONTENT_PACKAGE.path_join("mod.json"), FileAccess.WRITE)
	if manifest == null:
		return false
	manifest.store_string(
		'{"id":"probe","version":1,"engine_api":4,"declarations":["data/components.jsonc"]}')
	manifest.close()
	var declaration := overrides
	if declaration.is_empty():
		declaration = '{"components":[{"id":"probe:marker","type_id":7401,"version":1,"persist":true,"fields":{"value":{"id":1,"type":"i32","default":7}}}]}'
	var writer := FileAccess.open(CONTENT_PACKAGE.path_join("data/components.jsonc"), FileAccess.WRITE)
	if writer == null:
		return false
	writer.store_string(declaration)
	writer.close()
	return true


func _remove_content_fixture() -> void:
	_remove_dir(ProjectSettings.globalize_path(CONTENT_ROOT))
	var manifest := ProjectSettings.globalize_path(CONTENT_SAVE_PATH)
	if FileAccess.file_exists(manifest):
		DirAccess.remove_absolute(manifest)
	var chunks := ProjectSettings.globalize_path(WORLD_SAVE.chunk_directory(CONTENT_SAVE_PATH))
	if DirAccess.dir_exists_absolute(chunks):
		for file in DirAccess.get_files_at(chunks):
			DirAccess.remove_absolute(chunks.path_join(file))
		DirAccess.remove_absolute(chunks)


func _remove_dir(path: String) -> void:
	if path.is_empty() or not DirAccess.dir_exists_absolute(path):
		return
	for file in DirAccess.get_files_at(path):
		DirAccess.remove_absolute(path.path_join(file))
	for folder in DirAccess.get_directories_at(path):
		_remove_dir(path.path_join(folder))
	DirAccess.remove_absolute(path)


func _exercise_corrupt_restore() -> void:
	_error_code = ""
	_error_message = ""
	var started_before := _started_count
	var accepted: bool = _client.start_world(PackedByteArray([1, 2, 3, 4]))
	if not accepted:
		_check(true, "corrupt snapshot rejected before starting backend")
		return
	_check(true, "corrupt snapshot submitted for backend validation")
	var deadline := Time.get_ticks_msec() + START_TIMEOUT_MS
	while _error_code.is_empty() and Time.get_ticks_msec() < deadline:
		await process_frame
	_check(not _error_code.is_empty(), "corrupt snapshot emits bev_error")
	_check(_started_count == started_before, "corrupt snapshot never emits bev_started")
	_manager.stop_bevy()
	_check(not _manager.is_bevy_running(), "corrupt restore cleanup releases backend")


func _request_manager_save() -> PackedByteArray:
	if not _manager.request_save_bytes():
		_fail("request_save_bytes was rejected while paused")
		return PackedByteArray()
	var deadline := Time.get_ticks_msec() + SAVE_TIMEOUT_MS
	while Time.get_ticks_msec() < deadline:
		var result: Dictionary = _manager.take_save_bytes()
		if result.has("error"):
			_fail("take_save_bytes returned error: %s" % result.error)
			return PackedByteArray()
		if result.has("data"):
			var data: Variant = result.data
			return data if data is PackedByteArray else PackedByteArray()
		await process_frame
	_fail("take_save_bytes timed out")
	return PackedByteArray()


func _capture_running_until_tick(min_tick: int) -> PackedByteArray:
	var deadline := Time.get_ticks_msec() + SAVE_TIMEOUT_MS
	var last_tick := -1
	while Time.get_ticks_msec() < deadline:
		var bytes: PackedByteArray = await _client.capture_save()
		if bytes.is_empty():
			_fail("capture_save returned empty while running")
			return PackedByteArray()
		last_tick = _snapshot_tick(bytes)
		if last_tick >= min_tick:
			return bytes
		await create_timer(0.05).timeout
	_fail("snapshot tick did not reach %d within %d ms (last=%d)" % [
		min_tick, SAVE_TIMEOUT_MS, last_tick])
	return PackedByteArray()


func _valid_snapshot(bytes: PackedByteArray, label: String) -> bool:
	var parsed: Dictionary = WORLD_SAVE.parse_package(bytes)
	if not bool(parsed.get("ok", false)):
		return _check(false, "%s is not a valid VXWORLD1 package: %s" % [
			label, parsed.get("error", "?")])
	var global: PackedByteArray = parsed.get("global", PackedByteArray())
	var magic_ok := global.size() >= 18 \
		and global.decode_s64(0) == ClassDB.class_get_integer_constant(
			&"BevyAppManager", &"SNAPSHOT_MAGIC")
	var version := -1
	if global.size() >= 10:
		version = int(global[8]) | (int(global[9]) << 8)
	var chunks: Array = parsed.get("chunks", [])
	var snapshot_version := ClassDB.class_get_integer_constant(
		&"BevyAppManager", &"SNAPSHOT_VERSION")
	return _check(magic_ok and version == snapshot_version,
		"%s is VXWORLD1 package with v%d snapshot (%d bytes, %d chunks)" % [
			label, snapshot_version, bytes.size(), chunks.size()])


func _snapshot_tick(bytes: PackedByteArray) -> int:
	var parsed: Dictionary = WORLD_SAVE.parse_package(bytes)
	if not bool(parsed.get("ok", false)):
		return -1
	var global: PackedByteArray = parsed.get("global", PackedByteArray())
	if global.size() < 18:
		return -1
	var tick := 0
	for offset in range(17, 9, -1):
		tick = (tick << 8) | int(global[offset])
	return tick


func _pause() -> bool:
	var before := _paused_count
	_manager.pause_bevy()
	var deadline := Time.get_ticks_msec() + SAVE_TIMEOUT_MS
	while _paused_count == before and _error_code.is_empty() \
			and Time.get_ticks_msec() < deadline:
		await process_frame
	return _check(_paused_count > before, "backend acknowledged pause")


func _stop_backend() -> void:
	var stopped_before := _stopped_codes.size()
	_manager.request_stop()
	var deadline := Time.get_ticks_msec() + STOP_TIMEOUT_MS
	while _stopped_codes.size() == stopped_before and Time.get_ticks_msec() < deadline:
		await process_frame
	if _check(_stopped_codes.size() > stopped_before, "backend emits bev_stopped"):
		_check(_stopped_codes.back() == 0,
			"normal shutdown reports exit code 0 (got %d)" % _stopped_codes.back())
	await process_frame
	_check(not _manager.is_bevy_running(), "backend reclaimed after bev_stopped")


func _wait_started(before: int) -> bool:
	var deadline := Time.get_ticks_msec() + START_TIMEOUT_MS
	while _started_count == before and _error_code.is_empty() \
			and Time.get_ticks_msec() < deadline:
		await process_frame
	return _started_count > before


func _wait_client_started() -> bool:
	var deadline := Time.get_ticks_msec() + FIELD_TIMEOUT_MS
	while not bool(_client.get("_backend_started")) and _error_code.is_empty() \
			and Time.get_ticks_msec() < deadline:
		await process_frame
	return bool(_client.get("_backend_started"))


func _wait_client_ticket_above(previous: int) -> bool:
	var deadline := Time.get_ticks_msec() + FIELD_TIMEOUT_MS
	while _client.session_ticket() <= previous and _error_code.is_empty() \
			and Time.get_ticks_msec() < deadline:
		await process_frame
	return _client.session_ticket() > previous


func _wait_field_frame() -> Dictionary:
	var deadline := Time.get_ticks_msec() + FIELD_TIMEOUT_MS
	while Time.get_ticks_msec() < deadline:
		await process_frame
		if not _error_code.is_empty():
			return {}
		var frame: Dictionary = _manager.take_field_frame()
		if frame.is_empty():
			continue
		var batch: Dictionary = frame.get("batch", {})
		if not batch.get("samples", []).is_empty():
			return frame
	return {}


func _validate_hunger_frame(frame: Dictionary, stage: String) -> void:
	if not _check(not frame.is_empty(), "%s: received authorized field frame" % stage):
		return
	var catalog_raw: Variant = frame.get("catalog")
	var batch_raw: Variant = frame.get("batch")
	if not _check(catalog_raw is Dictionary and batch_raw is Dictionary,
			"%s: field frame carries catalog and batch" % stage):
		return
	var catalog := catalog_raw as Dictionary
	var batch := batch_raw as Dictionary
	var aliases := {}
	var has_hunger := false
	for raw in catalog.get("fields", []):
		if not (raw is Dictionary):
			continue
		var entry := raw as Dictionary
		if String(entry.get("component", "")) == "core:hunger":
			has_hunger = true
			aliases[String(entry.get("alias", ""))] = true
	_check(has_hunger, "%s: catalog contains core:hunger" % stage)
	for alias_name in HUNGER_ALIASES:
		_check(aliases.has(alias_name), "%s: catalog exposes %s" % [stage, alias_name])
	_check(int(batch.get("observer", -1)) == 1, "%s: frame targets local observer" % stage)
	_check(int(batch.get("session", -1)) > 0, "%s: frame carries live session id" % stage)


func _read_file(path: String) -> PackedByteArray:
	if not FileAccess.file_exists(path):
		return PackedByteArray()
	return FileAccess.get_file_as_bytes(path)


func _read_package(path: String) -> PackedByteArray:
	var result: Dictionary = WORLD_SAVE.read_package(path)
	if not bool(result.get("ok", false)):
		_fail("read_package failed for %s: %s" % [path, result.get("error", "?")])
		return PackedByteArray()
	return result.get("data", PackedByteArray())


func _remove_save_file() -> void:
	_remove_save_at(SAVE_PATH)


func _remove_save_at(path: String) -> void:
	var absolute := ProjectSettings.globalize_path(path)
	if FileAccess.file_exists(absolute):
		DirAccess.remove_absolute(absolute)
	var chunks_absolute := ProjectSettings.globalize_path(
		WORLD_SAVE.chunk_directory(path))
	if DirAccess.dir_exists_absolute(chunks_absolute):
		for file in DirAccess.get_files_at(chunks_absolute):
			DirAccess.remove_absolute(chunks_absolute.path_join(file))
		DirAccess.remove_absolute(chunks_absolute)


func _on_started(_session: int) -> void:
	_started_count += 1


func _on_paused(_session: int) -> void:
	_paused_count += 1


func _on_stopped(exit_code: int, _session: int) -> void:
	_stopped_codes.append(exit_code)


func _on_error(code: String, message: String, session: int) -> void:
	_error_code = code
	_error_message = message
	_error_session = session


func _finish() -> void:
	if _client != null:
		if _client.get_parent() == root:
			root.remove_child(_client)
		_client.free()
		_client = null
	if _manager != null:
		if _manager.has_method("stop_bevy"):
			_manager.stop_bevy()
		if _manager.get_parent() == root:
			root.remove_child(_manager)
		_manager.free()
		_manager = null
	_remove_save_file()
	_remove_content_fixture()
	_cleanup_debug_isolation()
	if _failures.is_empty():
		print("[compiled_survival_snapshot_test] %d checks passed" % _checks)
		quit(0)
	else:
		for failure in _failures:
			printerr("[compiled_survival_snapshot_test] FAIL: " + failure)
		printerr("[compiled_survival_snapshot_test] %d/%d checks failed" % [
			_failures.size(), _checks])
		quit(1)


func _check(condition: bool, message: String) -> bool:
	_checks += 1
	if condition:
		print("[compiled_survival_snapshot_test] ok   " + message)
	else:
		_failures.append(message)
	return condition


func _fail(message: String) -> void:
	_check(false, message)
