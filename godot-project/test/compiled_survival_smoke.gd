extends SceneTree
## 编译生存 GDExtension headless 冒烟（真实 BevyAppManager）。
##
## 验证 start_bevy_compiled_survival_with_options(packages, seed) 能真实启动固定
## 60 Hz 编译生存会话（含编译流式体素地形，不假设非体素）：默认种子 + 无外部包、
## 指定种子两种情况均发布真实会话表与 owner 授权字段帧，并在 request_stop 后以
## 退出码 0 正常停机。所有等待都有有限超时。
##
## 运行（需 godot-project/bin/debug 下已构建 GDExtension）：
##   godot --headless --path godot-project --script res://test/compiled_survival_smoke.gd

const START_TIMEOUT_MS := 90000
## 流式体素世界首帧可能晚于纯逻辑会话；与后端编译生存集成测试的 45 秒预算一致。
const FIELD_TIMEOUT_MS := 45000
const STOP_TIMEOUT_MS := 45000
const LOCAL_OBSERVER := 1
const HUNGER_ALIASES := ["hunger_current", "hunger_max"]
const DEFAULT_WORLD_SEED := 0x00C0FFEE
const SPECIFIED_WORLD_SEED := 0x2A
const BRIDGE := preload("res://bevy_client/bridge/bevy_bridge.gd")

var _manager: Node
var _checks := 0
var _failures: Array[String] = []
var _started := false
var _error_code := ""
var _error_message := ""
var _started_sessions: Array[int] = []
var _stop_codes: Array[int] = []
var _stopped_sessions: Array[int] = []
var _field_frame_note := "no field frame yet"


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

	for method in [
		"start_bevy_compiled_survival_with_options", "restore_bevy_compiled_survival",
		"request_save_bytes", "take_save_bytes", "take_field_frame",
		"take_packed_streams", "submit_input_frame", "presentation_diagnostics",
		"get_action_table", "get_mod_payload_table",
		"request_stop", "stop_bevy", "is_bevy_running",
	]:
		_check(_manager.has_method(method), "native node exposes %s()" % method)
	_check(not _manager.has_method("start_bevy_compiled_survival"),
		"native node no longer exposes legacy start_bevy_compiled_survival()")
	for removed_method in [
		"start_bevy", "start_bevy_with_rate",
		"scan_mod_packages", "verify_mod", "verify_mods", "get_param_schema",
		"get_world_param_schema", "preview_bevy_survival",
		"preview_bevy_survival_with_options", "get_active_mod_ui",
		"take_presentation_frame", "take_packed_presentation_frame",
		"parse_packed_presentation_streams", "parse_packed_presentation_frame",
		"parse_packed_frame_header",
	]:
		_check(not _manager.has_method(removed_method),
			"native node no longer exposes legacy %s()" % removed_method)
	for signal_name in ["bev_started", "bev_stopped", "bev_error"]:
		_check(_manager.has_signal(signal_name),
			"native node exposes %s signal" % signal_name)
	if not _failures.is_empty():
		_finish()
		return

	_manager.connect("bev_started", _on_started)
	_manager.connect("bev_stopped", _on_stopped)
	_manager.connect("bev_error", _on_error)

	_manager.start_bevy_compiled_survival_with_options(PackedStringArray(), DEFAULT_WORLD_SEED)
	if not await _wait_started():
		_fail("compiled survival did not start within %d ms (error=%s: %s)" % [
			START_TIMEOUT_MS, _error_code, _error_message])
		_finish()
		return
	_check(true, "compiled survival emitted bev_started")
	_check(_manager.is_bevy_running(), "backend is running after bev_started")
	var first_session: int = _started_sessions.back()
	_check(first_session > 0, "bev_started carries a nonzero session ticket")
	var diagnostics: Dictionary = _manager.presentation_diagnostics()
	_check(int(diagnostics.get("session", -1)) == first_session,
		"presentation diagnostics reports the started session ticket")
	_manager.submit_input_frame(_input_packet(0))
	_manager.submit_input_frame(_input_packet(first_session + 1))
	var rejected: Dictionary = _manager.presentation_diagnostics()
	_check(int(rejected.get("input_seq", -1)) == 0
		and int(rejected.get("submitted_frames", -1)) == 0,
		"invalid or mismatched input session ticket is rejected before intake")
	_manager.submit_input_frame(_input_packet(first_session))
	var accepted: Dictionary = _manager.presentation_diagnostics()
	_check(int(accepted.get("input_seq", -1)) == 1
		and int(accepted.get("submitted_frames", -1)) == 1,
		"current session ticket submits exactly one input frame")

	var actions: Array = _manager.get_action_table()
	_check(_has_action(actions, "jump"),
		"session action table exposes core jump action with a nonzero id and bit")
	_check(_manager.get_mod_payload_table() is Array,
		"session mod payload table is an array")

	await _validate_real_stream_frame(first_session)

	var field_frame := await _wait_field_frame()
	if field_frame.is_empty():
		_fail("no authorized hunger field frame within %d ms (%s)" % [
			FIELD_TIMEOUT_MS, _field_frame_note])
		_finish()
		return
	_validate_field_frame(field_frame)

	_stop_codes.clear()
	_manager.request_stop()
	if not await _wait_stopped():
		_fail("compiled survival did not emit bev_stopped within %d ms" %
			STOP_TIMEOUT_MS)
		_finish()
		return
	_check(_stop_codes == [0], "normal shutdown reports exit code 0: %s" % [_stop_codes])
	_check(_stopped_sessions.back() == first_session,
		"bev_stopped carries the active session ticket")
	_check(not _manager.is_bevy_running(),
		"backend thread is reclaimed after bev_stopped")

	_manager.stop_bevy()
	_check(not _manager.is_bevy_running(), "blocking stop releases backend handles")
	_check(_manager.take_field_frame().is_empty(),
		"blocking stop clears the field frame channel")

	# 指定参数：自定义种子 + 无外部包，同样通过 with_options 正常启动和停机。
	_started = false
	_error_code = ""
	_error_message = ""
	_stop_codes.clear()
	_stopped_sessions.clear()
	_manager.start_bevy_compiled_survival_with_options(
		PackedStringArray(), SPECIFIED_WORLD_SEED)
	if not await _wait_started():
		_fail("specified-seed compiled survival did not start within %d ms (error=%s: %s)" % [
			START_TIMEOUT_MS, _error_code, _error_message])
		_finish()
		return
	_check(true, "specified-seed compiled survival emitted bev_started")
	var second_session: int = _started_sessions.back()
	_check(second_session > first_session,
		"restarted session receives a fresh ticket (%d -> %d)" % [
			first_session, second_session])
	var restarted: Dictionary = _manager.presentation_diagnostics()
	_check(int(restarted.get("session", -1)) == second_session
		and int(restarted.get("submitted_frames", -1)) == 0,
		"restarted session diagnostics start with an empty input count")
	_manager.submit_input_frame(_input_packet(first_session))
	var old_ticket: Dictionary = _manager.presentation_diagnostics()
	_check(int(old_ticket.get("input_seq", -1)) == 0
		and int(old_ticket.get("submitted_frames", -1)) == 0,
		"old session ticket cannot write into the new session")
	_manager.submit_input_frame(_input_packet(second_session))
	var new_ticket: Dictionary = _manager.presentation_diagnostics()
	_check(int(new_ticket.get("input_seq", -1)) == 1
		and int(new_ticket.get("submitted_frames", -1)) == 1,
		"new session ticket submits to the new session")
	_manager.request_stop()
	if not await _wait_stopped():
		_fail("specified-seed compiled survival did not emit bev_stopped within %d ms" %
			STOP_TIMEOUT_MS)
		_finish()
		return
	_check(_stop_codes == [0],
		"specified-seed shutdown reports exit code 0: %s" % [_stop_codes])
	_check(_stopped_sessions.back() == second_session,
		"specified-seed bev_stopped carries its session ticket")
	_manager.stop_bevy()
	_check(not _manager.is_bevy_running(),
		"specified-seed blocking stop releases backend handles")

	_finish()


func _on_started(session: int) -> void:
	_started = true
	_started_sessions.append(session)


func _on_stopped(exit_code: int, session: int) -> void:
	_stop_codes.append(exit_code)
	_stopped_sessions.append(session)


func _on_error(code: String, message: String, _session: int) -> void:
	_error_code = code
	_error_message = message
	_fail("bev_error %s: %s" % [code, message])


func _wait_started() -> bool:
	var deadline := Time.get_ticks_msec() + START_TIMEOUT_MS
	while not _started and _error_code.is_empty() \
			and Time.get_ticks_msec() < deadline:
		await process_frame
	return _started


func _wait_stopped() -> bool:
	var deadline := Time.get_ticks_msec() + STOP_TIMEOUT_MS
	while _stop_codes.is_empty() and Time.get_ticks_msec() < deadline:
		await process_frame
	return not _stop_codes.is_empty()


func _validate_real_stream_frame(session: int) -> void:
	var bridge = BRIDGE.new(_manager)
	var deadline := Time.get_ticks_msec() + FIELD_TIMEOUT_MS
	var frame: Dictionary = {}
	while Time.get_ticks_msec() < deadline:
		await process_frame
		if not _error_code.is_empty():
			_fail("presentation stream backend error %s: %s" % [
				_error_code, _error_message])
			return
		frame = bridge.take_frame(session)
		if not frame.is_empty():
			break
	if frame.is_empty():
		_fail("no valid presentation stream frame within %d ms" % FIELD_TIMEOUT_MS)
		return
	_check(int(frame.get("session", -1)) == session,
		"real extension presentation stream frame carries the active session ticket")
	_check(int(frame.get("seq", 0)) > 0,
		"real extension presentation stream frame carries a positive sequence")
	_check(int(frame.get("command_count", 0)) > 0,
		"real extension presentation stream frame carries presentation commands")


func _wait_field_frame() -> Dictionary:
	var deadline := Time.get_ticks_msec() + FIELD_TIMEOUT_MS
	while Time.get_ticks_msec() < deadline:
		await process_frame
		if not _error_code.is_empty():
			_field_frame_note = "backend error %s: %s" % [_error_code, _error_message]
			return {}
		var frame: Dictionary = _manager.take_field_frame()
		if frame.is_empty():
			continue
		var catalog: Dictionary = frame.get("catalog", {})
		for entry in catalog.get("fields", []):
			if entry is Dictionary and entry.get("component") == "core:health":
				_fail("server-only health appeared before the first sampled batch")
				return {}
		var batch: Dictionary = frame.get("batch", {})
		if not batch.get("samples", []).is_empty():
			_field_frame_note = ""
			return frame
		_field_frame_note = "last non-empty frame lacked hunger catalog/samples"
	return {}


func _validate_field_frame(frame: Dictionary) -> void:
	var raw_catalog: Variant = frame.get("catalog")
	var raw_batch: Variant = frame.get("batch")
	if not _check(raw_catalog is Dictionary and raw_batch is Dictionary,
			"field frame carries catalog and batch"):
		return
	var catalog := raw_catalog as Dictionary
	var batch := raw_batch as Dictionary
	var raw_fields: Variant = catalog.get("fields")
	var raw_samples: Variant = batch.get("samples")
	if not _check(raw_fields is Array and raw_samples is Array,
			"field frame catalog.fields and batch.samples are arrays"):
		return

	var short_to_alias := {}
	var aliases := {}
	var has_hunger_component := false
	var has_health_component := false
	for raw in (raw_fields as Array):
		if not (raw is Dictionary):
			continue
		var entry := raw as Dictionary
		var short_id := int(entry.get("short_id", 0))
		var alias_name := String(entry.get("alias", ""))
		var component := String(entry.get("component", ""))
		if short_id <= 0 or alias_name.is_empty():
			continue
		short_to_alias[short_id] = alias_name
		if component == "core:hunger":
			aliases[alias_name] = true
			has_hunger_component = true
		elif component == "core:health":
			has_health_component = true

	_check(has_hunger_component, "field catalog contains core:hunger entries")
	for alias_name in HUNGER_ALIASES:
		_check(aliases.has(alias_name), "field catalog exposes alias %s" % alias_name)
	_check(not has_health_component, "field catalog omits server-only core:health")
	_check(int(catalog.get("version", -1)) == int(batch.get("catalog_version", -2)),
		"catalog and batch versions match")
	_check(int(catalog.get("public_catalog_version", -1)) ==
		int(batch.get("public_catalog_version", -2)),
		"public catalog versions match")
	_check(int(batch.get("public_catalog_version", -1)) >= 0,
		"public catalog version is published")
	_check(int(batch.get("observer", -1)) == LOCAL_OBSERVER,
		"field frame targets the local observer")
	_check(int(batch.get("session", -1)) > 0,
		"field frame carries a live session id")

	var sampled := {}
	var bad_sample := false
	for raw in (raw_samples as Array):
		if not (raw is Dictionary):
			bad_sample = true
			continue
		var sample := raw as Dictionary
		var field_id := int(sample.get("field", 0))
		var value := float(sample.get("value", NAN))
		if not short_to_alias.has(field_id) or not is_finite(value):
			bad_sample = true
			continue
		var alias_name: String = short_to_alias[field_id]
		if HUNGER_ALIASES.has(alias_name):
			sampled[alias_name] = true
	_check(not (raw_samples as Array).is_empty(), "field frame carries field samples")
	_check(not bad_sample, "all field samples reference authorized finite values")
	_check(sampled.size() == HUNGER_ALIASES.size(), "field samples include both hunger values")


func _has_action(actions: Array, action_name: String) -> bool:
	for raw in actions:
		if not (raw is Dictionary):
			continue
		var row := raw as Dictionary
		if String(row.get("name", "")) == action_name \
				and int(row.get("id", 0)) > 0 and int(row.get("bit", 0)) > 0:
			return true
	return false


func _input_constant(name: StringName) -> int:
	return ClassDB.class_get_integer_constant(&"BevyAppManager", name)


func _input_packet(session: int, source: int = 1, clock: int = 0) -> PackedByteArray:
	var header_len := _input_constant(&"INPUT_FRAME_HEADER_LEN")
	var packet := PackedByteArray()
	packet.resize(header_len)
	packet.encode_s64(0, _input_constant(&"INPUT_FRAME_MAGIC"))
	packet.encode_u16(_input_constant(&"INPUT_FRAME_OFFSET_VERSION"),
		_input_constant(&"INPUT_FRAME_VERSION"))
	packet.encode_u32(_input_constant(&"INPUT_FRAME_OFFSET_LENGTH"), header_len)
	packet.encode_s64(_input_constant(&"INPUT_FRAME_OFFSET_SESSION"), session)
	packet.encode_s64(_input_constant(&"INPUT_FRAME_OFFSET_SOURCE"), source)
	packet.encode_s64(_input_constant(&"INPUT_FRAME_OFFSET_RENDER_CLOCK_MS"), clock)
	packet.encode_float(_input_constant(&"INPUT_FRAME_OFFSET_MOVE_X"), 0.0)
	packet.encode_float(_input_constant(&"INPUT_FRAME_OFFSET_MOVE_Y"), 0.0)
	packet.encode_float(_input_constant(&"INPUT_FRAME_OFFSET_LOOK_X"), 0.0)
	packet.encode_float(_input_constant(&"INPUT_FRAME_OFFSET_LOOK_Y"), 0.0)
	packet.encode_u32(_input_constant(&"INPUT_FRAME_OFFSET_HELD_COUNT"), 0)
	packet.encode_u32(_input_constant(&"INPUT_FRAME_OFFSET_PRESSED_COUNT"), 0)
	packet.encode_u32(_input_constant(&"INPUT_FRAME_OFFSET_RELEASED_COUNT"), 0)
	return packet


func _finish() -> void:
	if _manager != null:
		if _manager.has_method("stop_bevy"):
			_manager.stop_bevy()
		if _manager.get_parent() == root:
			root.remove_child(_manager)
		_manager.free()
		_manager = null
	if _failures.is_empty():
		print("[compiled_survival_smoke] %d checks passed" % _checks)
		quit(0)
	else:
		for failure in _failures:
			printerr("[compiled_survival_smoke] FAIL: " + failure)
		printerr("[compiled_survival_smoke] %d/%d checks failed" % [
			_failures.size(), _checks])
		quit(1)


func _check(condition: bool, message: String) -> bool:
	_checks += 1
	if condition:
		print("[compiled_survival_smoke] ok   " + message)
	else:
		_failures.append(message)
	return condition


func _fail(message: String) -> void:
	_check(false, message)
