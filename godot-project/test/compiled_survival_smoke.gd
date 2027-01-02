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
const BEVY_INPUT := preload("res://bevy_client/input/bevy_input.gd")


class InputProxy extends RefCounted:
	var manager = null
	var packets: Array[PackedByteArray] = []

	func get_action_table() -> Array:
		return manager.get_action_table()

	func submit_input_frame(packet: PackedByteArray) -> void:
		packets.append(packet)
		manager.submit_input_frame(packet)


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
	_validate_native_contract()

	for method in [
		"start_bevy_compiled_survival_with_options", "restore_bevy_compiled_survival",
		"request_save_bytes", "take_save_bytes", "take_field_frame",
		"take_packed_streams", "drain_presentation_events", "render_alpha",
		"submit_input_frame", "presentation_diagnostics", "streaming_diagnostics",
		"get_action_table", "get_mod_payload_table", "get_input_channels",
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
	for signal_name in [
		"bev_started", "bev_paused", "bev_resumed",
		"bev_stopped", "bev_error", "bev_custom",
	]:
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
	var rejected: Dictionary = _input_state()
	_check(int(rejected.get("input_seq", -1)) == 0
		and int(rejected.get("submitted_frames", -1)) == 0
		and int(rejected.get("unknown_actions", -1)) == 0,
		"invalid or mismatched input session ticket is rejected before intake")
	_manager.submit_input_frame(_input_packet(first_session))
	var accepted: Dictionary = _input_state()
	_check(int(accepted.get("input_seq", -1)) == 1
		and int(accepted.get("submitted_frames", -1)) == 1
		and int(accepted.get("unknown_actions", -1)) == 0,
		"current session ticket submits exactly one input frame")

	var actions: Array = _manager.get_action_table()
	_check(_has_action(actions, "jump"),
		"session action table exposes core jump action with a nonzero id and bit")
	_check(_manager.get_mod_payload_table() is Array,
		"session mod payload table is an array")
	var action_rows := _valid_action_rows(actions)
	if not _check(action_rows.size() >= 2,
			"session action table exposes at least two actions with stable IDs"):
		_finish()
		return
	var first_row := action_rows[action_rows.size() - 2] as Dictionary
	var second_row := action_rows[action_rows.size() - 1] as Dictionary
	var first_id := int(first_row.get("id", 0))
	var second_id := int(second_row.get("id", 0))
	var first_name := String(first_row.get("name", ""))
	var second_name := String(second_row.get("name", ""))
	var valid_batch := _input_packet(first_session, 1, 1234,
		[first_id], [second_id], [first_id])
	_manager.submit_input_frame(valid_batch)
	var batch_state := _input_state()
	_check(int(batch_state.get("input_seq", -1)) == 2
		and int(batch_state.get("submitted_frames", -1)) == 2
		and int(batch_state.get("unknown_actions", -1)) == 0,
		"valid non-empty action batch passes the native input contract")
	_validate_malformed_packets(first_session, action_rows, valid_batch)
	_validate_bevy_input_path(first_session, first_name, second_name)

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
	var restarted: Dictionary = _input_state()
	_check(int(restarted.get("session", -1)) == second_session
		and int(restarted.get("input_seq", -1)) == 0
		and int(restarted.get("submitted_frames", -1)) == 0,
		"restarted session diagnostics start with an empty input count")
	var second_rows := _valid_action_rows(_manager.get_action_table())
	if not _check(second_rows.size() >= 2,
			"restarted session exposes at least two actions with stable IDs"):
		_finish()
		return
	var second_first_id := int((second_rows[second_rows.size() - 2] as Dictionary).get("id", 0))
	var second_second_id := int((second_rows[second_rows.size() - 1] as Dictionary).get("id", 0))
	_manager.submit_input_frame(_input_packet(first_session, 1, 0,
		[second_first_id], [], []))
	var old_ticket: Dictionary = _input_state()
	_check(int(old_ticket.get("session", -1)) == second_session
		and int(old_ticket.get("input_seq", -1)) == 0
		and int(old_ticket.get("submitted_frames", -1)) == 0
		and int(old_ticket.get("unknown_actions", -1)) == 0,
		"old session ticket with actions cannot write into the new session")
	var malformed_new := _input_packet(second_session, 1, 0,
		[second_first_id], [], [])
	malformed_new.encode_u16(_input_constant(&"INPUT_FRAME_OFFSET_VERSION"),
		_input_constant(&"INPUT_FRAME_VERSION") + 1)
	_submit_rejected("malformed packet in restarted session", malformed_new)
	_manager.submit_input_frame(_input_packet(second_session, 1, 0,
		[second_first_id], [second_second_id], [second_first_id]))
	var new_ticket: Dictionary = _input_state()
	_check(int(new_ticket.get("session", -1)) == second_session
		and int(new_ticket.get("input_seq", -1)) == 1
		and int(new_ticket.get("submitted_frames", -1)) == 1
		and int(new_ticket.get("unknown_actions", -1)) == 0,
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


func _validate_native_contract() -> void:
	_validate_native_methods()
	_validate_native_signals()
	_validate_input_contract()


func _validate_native_methods() -> void:
	_check_method_signature("submit_input_frame",
		[["packet", TYPE_PACKED_BYTE_ARRAY]], TYPE_NIL)
	for entry: Array in [
		["take_packed_streams", TYPE_DICTIONARY],
		["take_field_frame", TYPE_DICTIONARY],
		["drain_presentation_events", TYPE_ARRAY],
		["render_alpha", TYPE_FLOAT],
		["presentation_diagnostics", TYPE_DICTIONARY],
		["streaming_diagnostics", TYPE_DICTIONARY],
		["get_action_table", TYPE_ARRAY],
		["get_mod_payload_table", TYPE_ARRAY],
		["get_input_channels", TYPE_ARRAY],
	]:
		_check_method_signature(String(entry[0]), [], int(entry[1]))


func _validate_native_signals() -> void:
	_check_signal_signature("bev_started", [["session", TYPE_INT]])
	_check_signal_signature("bev_paused", [["session", TYPE_INT]])
	_check_signal_signature("bev_resumed", [["session", TYPE_INT]])
	_check_signal_signature("bev_stopped",
		[["exit_code", TYPE_INT], ["session", TYPE_INT]])
	_check_signal_signature("bev_error",
		[["code", TYPE_STRING], ["message", TYPE_STRING], ["session", TYPE_INT]])
	_check_signal_signature("bev_custom",
		[["message", TYPE_STRING], ["session", TYPE_INT]])


func _validate_input_contract() -> void:
	var constants := [
		&"INPUT_FRAME_MAGIC", &"INPUT_FRAME_VERSION", &"INPUT_FRAME_HEADER_LEN",
		&"INPUT_FRAME_PAYLOAD_OFFSET", &"INPUT_FRAME_COUNT_LEN",
		&"INPUT_FRAME_ACTION_ID_LEN", &"INPUT_FRAME_MAX_ACTIONS_PER_LIST",
		&"INPUT_FRAME_MAX_ACTION_IDS", &"INPUT_FRAME_MAX_BYTES",
		&"INPUT_FRAME_OFFSET_VERSION", &"INPUT_FRAME_OFFSET_LENGTH",
		&"INPUT_FRAME_OFFSET_SESSION", &"INPUT_FRAME_OFFSET_SOURCE",
		&"INPUT_FRAME_OFFSET_RENDER_CLOCK_MS",
		&"INPUT_FRAME_OFFSET_MOVE_X", &"INPUT_FRAME_OFFSET_MOVE_Y",
		&"INPUT_FRAME_OFFSET_LOOK_X", &"INPUT_FRAME_OFFSET_LOOK_Y",
		&"INPUT_FRAME_OFFSET_HELD_COUNT", &"INPUT_FRAME_OFFSET_PRESSED_COUNT",
		&"INPUT_FRAME_OFFSET_RELEASED_COUNT",
	]
	var missing: Array[String] = []
	for name in constants:
		if not ClassDB.class_has_integer_constant(&"BevyAppManager", name):
			missing.append(String(name))
	_check(missing.is_empty(),
		"BevyAppManager registers every input native constant (missing %s)" % [missing])
	var script_missing: Array[String] = []
	for name in BEVY_INPUT.INPUT_CONTRACT_CONSTANTS:
		if not ClassDB.class_has_integer_constant(&"BevyAppManager", name):
			script_missing.append(String(name))
	_check(script_missing.is_empty(),
		"BevyInput contract constants are backed by native constants (missing %s)"
		% [script_missing])
	if not missing.is_empty():
		return
	var offset_version := _input_constant(&"INPUT_FRAME_OFFSET_VERSION")
	var offset_length := _input_constant(&"INPUT_FRAME_OFFSET_LENGTH")
	var offset_session := _input_constant(&"INPUT_FRAME_OFFSET_SESSION")
	var offset_source := _input_constant(&"INPUT_FRAME_OFFSET_SOURCE")
	var offset_clock := _input_constant(&"INPUT_FRAME_OFFSET_RENDER_CLOCK_MS")
	var offset_move_x := _input_constant(&"INPUT_FRAME_OFFSET_MOVE_X")
	var offset_move_y := _input_constant(&"INPUT_FRAME_OFFSET_MOVE_Y")
	var offset_look_x := _input_constant(&"INPUT_FRAME_OFFSET_LOOK_X")
	var offset_look_y := _input_constant(&"INPUT_FRAME_OFFSET_LOOK_Y")
	var offset_held := _input_constant(&"INPUT_FRAME_OFFSET_HELD_COUNT")
	var offset_pressed := _input_constant(&"INPUT_FRAME_OFFSET_PRESSED_COUNT")
	var offset_released := _input_constant(&"INPUT_FRAME_OFFSET_RELEASED_COUNT")
	var header_len := _input_constant(&"INPUT_FRAME_HEADER_LEN")
	var payload_offset := _input_constant(&"INPUT_FRAME_PAYLOAD_OFFSET")
	var count_len := _input_constant(&"INPUT_FRAME_COUNT_LEN")
	var action_id_len := _input_constant(&"INPUT_FRAME_ACTION_ID_LEN")
	var max_actions := _input_constant(&"INPUT_FRAME_MAX_ACTIONS_PER_LIST")
	var max_ids := _input_constant(&"INPUT_FRAME_MAX_ACTION_IDS")
	var max_bytes := _input_constant(&"INPUT_FRAME_MAX_BYTES")
	var contiguous := offset_version == 8 \
		and offset_length == offset_version + 2 \
		and offset_session == offset_length + 4 \
		and offset_source == offset_session + 8 \
		and offset_clock == offset_source + 8 \
		and offset_move_x == offset_clock + 8 \
		and offset_move_y == offset_move_x + 4 \
		and offset_look_x == offset_move_y + 4 \
		and offset_look_y == offset_look_x + 4 \
		and offset_held == offset_look_y + 4 \
		and offset_pressed == offset_held + count_len \
		and offset_released == offset_pressed + count_len \
		and header_len == offset_released + count_len
	_check(contiguous, "input native offsets form a contiguous header layout")
	_check(payload_offset == header_len,
		"input payload offset equals the native header length")
	_check(max_actions > 0 and action_id_len > 0 and count_len > 0
		and max_ids == 3 * max_actions
		and max_bytes == header_len + action_id_len * max_ids,
		"input native limits derive from header and action ID layout")
	_check(_input_constant(&"INPUT_FRAME_VERSION") > 0 and max_bytes > header_len,
		"input native version and total byte limit are usable")


func _check_method_signature(method_name: String, expected_args: Array,
		expected_return: int) -> void:
	var info := _method_info(method_name)
	if not _check(not info.is_empty(),
			"BevyAppManager declares method %s()" % method_name):
		return
	_check_arg_signature(info, expected_args, "method %s()" % method_name)
	var raw_return: Variant = info.get("return", {})
	var return_info: Dictionary = raw_return if raw_return is Dictionary else {}
	var return_type := int(return_info.get("type", TYPE_NIL))
	_check(return_type == expected_return,
		"method %s() returns variant type %d (expected %d)"
		% [method_name, return_type, expected_return])
	var raw_defaults: Variant = info.get("default_args", [])
	var default_args: Array = raw_defaults if raw_defaults is Array else []
	_check(default_args.is_empty(),
		"method %s() exposes no optional arguments" % method_name)


func _check_signal_signature(signal_name: String, expected_args: Array) -> void:
	var info := _signal_info(signal_name)
	if not _check(not info.is_empty(),
			"BevyAppManager declares signal %s" % signal_name):
		return
	_check_arg_signature(info, expected_args, "signal %s" % signal_name)


func _check_arg_signature(info: Dictionary, expected: Array, label: String) -> void:
	var raw_args: Variant = info.get("args", [])
	var actual_args: Array = raw_args if raw_args is Array else []
	var okay := actual_args.size() == expected.size()
	if okay:
		for index in expected.size():
			var raw_arg: Variant = actual_args[index]
			if not (raw_arg is Dictionary):
				okay = false
				break
			var arg := raw_arg as Dictionary
			var pair: Array = expected[index]
			if String(arg.get("name", "")) != String(pair[0]) \
					or int(arg.get("type", -1)) != int(pair[1]):
				okay = false
				break
	_check(okay, "%s carries expected argument names and types %s"
		% [label, str(expected)])


func _method_info(method_name: String) -> Dictionary:
	for raw in ClassDB.class_get_method_list(&"BevyAppManager"):
		if raw is Dictionary \
				and String((raw as Dictionary).get("name", "")) == method_name:
			return raw as Dictionary
	return {}


func _signal_info(signal_name: String) -> Dictionary:
	for raw in ClassDB.class_get_signal_list(&"BevyAppManager"):
		if raw is Dictionary \
				and String((raw as Dictionary).get("name", "")) == signal_name:
			return raw as Dictionary
	return {}


func _valid_action_rows(actions: Array) -> Array:
	var rows: Array = []
	for raw in actions:
		if not (raw is Dictionary):
			continue
		var row := raw as Dictionary
		if int(row.get("id", 0)) > 0 and int(row.get("bit", 0)) > 0:
			rows.append(row)
	return rows


func _input_state() -> Dictionary:
	var diag: Dictionary = _manager.presentation_diagnostics()
	return {
		"session": int(diag.get("session", -1)),
		"input_seq": int(diag.get("input_seq", -1)),
		"submitted_frames": int(diag.get("submitted_frames", -1)),
		"unknown_actions": int(diag.get("unknown_actions", -1)),
		"input_suspended": bool(diag.get("input_suspended", false)),
	}


func _same_input_state(before: Dictionary, after: Dictionary) -> bool:
	return int(before.get("session", -1)) == int(after.get("session", -1)) \
		and int(before.get("input_seq", -1)) == int(after.get("input_seq", -1)) \
		and int(before.get("submitted_frames", -1))
			== int(after.get("submitted_frames", -1)) \
		and int(before.get("unknown_actions", -1))
			== int(after.get("unknown_actions", -1)) \
		and bool(before.get("input_suspended", false))
			== bool(after.get("input_suspended", false))


func _submit_rejected(label: String, packet: PackedByteArray) -> void:
	var before := _input_state()
	_manager.submit_input_frame(packet)
	var after := _input_state()
	_check(_same_input_state(before, after),
		"%s is rejected without side effects (before=%s after=%s)"
		% [label, before, after])


func _validate_malformed_packets(session: int, action_rows: Array,
		valid_packet: PackedByteArray) -> void:
	var header_len := _input_constant(&"INPUT_FRAME_HEADER_LEN")
	var max_actions := _input_constant(&"INPUT_FRAME_MAX_ACTIONS_PER_LIST")
	var max_bytes := _input_constant(&"INPUT_FRAME_MAX_BYTES")
	var action_id_len := _input_constant(&"INPUT_FRAME_ACTION_ID_LEN")
	var offset_version := _input_constant(&"INPUT_FRAME_OFFSET_VERSION")
	var offset_length := _input_constant(&"INPUT_FRAME_OFFSET_LENGTH")
	var offset_held := _input_constant(&"INPUT_FRAME_OFFSET_HELD_COUNT")
	var first_id := int((action_rows[0] as Dictionary).get("id", 0))

	_submit_rejected("truncated header",
		valid_packet.slice(0, header_len - 1))
	var payload_truncated := valid_packet.slice(0,
		valid_packet.size() - action_id_len)
	payload_truncated.encode_u32(offset_length, payload_truncated.size())
	_submit_rejected("truncated action payload", payload_truncated)
	var trailing := valid_packet.duplicate()
	trailing.append(0)
	trailing.encode_u32(offset_length, trailing.size())
	_submit_rejected("trailing byte with declared length", trailing)
	var stale_length := valid_packet.duplicate()
	stale_length.append(0)
	_submit_rejected("trailing byte with stale declared length", stale_length)
	var bad_version := valid_packet.duplicate()
	bad_version.encode_u16(offset_version,
		_input_constant(&"INPUT_FRAME_VERSION") + 1)
	_submit_rejected("unsupported input frame version", bad_version)
	var bad_magic := valid_packet.duplicate()
	bad_magic[0] = (int(bad_magic[0]) ^ 0xFF) & 0xFF
	_submit_rejected("bad input frame magic", bad_magic)
	var oversized := valid_packet.duplicate()
	oversized.resize(max_bytes + 1)
	_submit_rejected("oversized input frame", oversized)
	var too_many := valid_packet.duplicate()
	too_many.encode_u32(offset_held, max_actions + 1)
	_submit_rejected("held action count above limit", too_many)
	var duplicate := _input_packet(session, 1, 0,
		[first_id, first_id], [], [])
	_submit_rejected("duplicate action id within a list", duplicate)
	var max_id := 0
	for raw in action_rows:
		max_id = maxi(max_id, int((raw as Dictionary).get("id", 0)))
	var invalid_id := max_id + 1
	if invalid_id <= 0 or invalid_id > BEVY_INPUT.MAX_ACTION_ID:
		invalid_id = 0
	var invalid := _input_packet(session, 1, 0, [invalid_id], [], [])
	_submit_rejected("action id outside the session action table", invalid)
	var float_offsets := {
		"move_x": _input_constant(&"INPUT_FRAME_OFFSET_MOVE_X"),
		"move_y": _input_constant(&"INPUT_FRAME_OFFSET_MOVE_Y"),
		"look_x": _input_constant(&"INPUT_FRAME_OFFSET_LOOK_X"),
		"look_y": _input_constant(&"INPUT_FRAME_OFFSET_LOOK_Y"),
	}
	for field in float_offsets:
		for value: float in [NAN, INF, -INF]:
			var bad_float := valid_packet.duplicate()
			bad_float.encode_float(int(float_offsets[field]), value)
			_submit_rejected("%s non-finite (%s)" % [String(field), str(value)],
				bad_float)
	var wrong_session := _input_packet(session + 1, 1, 0,
		[first_id], [], [])
	_submit_rejected("mismatched session ticket with actions", wrong_session)
	var zero_source := valid_packet.duplicate()
	zero_source.encode_s64(_input_constant(&"INPUT_FRAME_OFFSET_SOURCE"), 0)
	_submit_rejected("zero input source", zero_source)


func _validate_bevy_input_path(session: int, first_name: String,
		second_name: String) -> void:
	var proxy := InputProxy.new()
	proxy.manager = _manager
	var input = BEVY_INPUT.new()
	input.setup(proxy, 7)
	input.set_session_ticket(session)
	input.set_virtual_action(11, first_name, 1.0)
	input.pulse_virtual_action(12, second_name)
	input.on_look_delta(Vector2(4.0, -2.0))
	var before := _input_state()
	input.collect_and_submit()
	var after := _input_state()
	_check(proxy.packets.size() == 1,
		"BevyInput encodes and forwards exactly one input frame")
	var packet := PackedByteArray()
	if not proxy.packets.is_empty():
		packet = proxy.packets[0]
	var header_len := _input_constant(&"INPUT_FRAME_HEADER_LEN")
	if _check(packet.size() >= header_len,
			"BevyInput frame contains the full native header"):
		var held := int(packet.decode_u32(
			_input_constant(&"INPUT_FRAME_OFFSET_HELD_COUNT")))
		var pressed := int(packet.decode_u32(
			_input_constant(&"INPUT_FRAME_OFFSET_PRESSED_COUNT")))
		var released := int(packet.decode_u32(
			_input_constant(&"INPUT_FRAME_OFFSET_RELEASED_COUNT")))
		_check(held > 0 and pressed > 0 and released > 0,
			"BevyInput encodes a real non-empty held/pressed/released batch")
		_check(packet.decode_s64(
				_input_constant(&"INPUT_FRAME_OFFSET_SESSION")) == session,
			"BevyInput frame carries the bound session ticket")
		_check(packet.decode_s64(0) == _input_constant(&"INPUT_FRAME_MAGIC")
			and packet.decode_u16(_input_constant(&"INPUT_FRAME_OFFSET_VERSION"))
				== _input_constant(&"INPUT_FRAME_VERSION")
			and int(packet.decode_u32(_input_constant(&"INPUT_FRAME_OFFSET_LENGTH")))
				== packet.size(),
			"BevyInput frame header matches native protocol constants")
	_check(int(after.get("input_seq", -1)) == int(before.get("input_seq", -1)) + 1
		and int(after.get("submitted_frames", -1))
			== int(before.get("submitted_frames", -1)) + 1
		and int(after.get("unknown_actions", -1))
			== int(before.get("unknown_actions", -1)),
		"native backend accepts the BevyInput non-empty action batch")
	input.on_look_delta(Vector2(NAN, 0.0))
	var rejected_before := _input_state()
	input.collect_and_submit()
	var rejected_after := _input_state()
	_check(_same_input_state(rejected_before, rejected_after),
		"BevyInput non-finite look frame is rejected without side effects")
	input.discard_gameplay_input()


func _input_packet(session: int, source: int = 1, clock: int = 0,
		held: Array = [], pressed: Array = [], released: Array = []) -> PackedByteArray:
	var header_len := _input_constant(&"INPUT_FRAME_HEADER_LEN")
	var action_id_len := _input_constant(&"INPUT_FRAME_ACTION_ID_LEN")
	var payload_offset := _input_constant(&"INPUT_FRAME_PAYLOAD_OFFSET")
	var total_len := header_len + action_id_len * (
		held.size() + pressed.size() + released.size())
	var packet := PackedByteArray()
	packet.resize(total_len)
	packet.encode_s64(0, _input_constant(&"INPUT_FRAME_MAGIC"))
	packet.encode_u16(_input_constant(&"INPUT_FRAME_OFFSET_VERSION"),
		_input_constant(&"INPUT_FRAME_VERSION"))
	packet.encode_u32(_input_constant(&"INPUT_FRAME_OFFSET_LENGTH"), total_len)
	packet.encode_s64(_input_constant(&"INPUT_FRAME_OFFSET_SESSION"), session)
	packet.encode_s64(_input_constant(&"INPUT_FRAME_OFFSET_SOURCE"), source)
	packet.encode_s64(_input_constant(&"INPUT_FRAME_OFFSET_RENDER_CLOCK_MS"), clock)
	packet.encode_float(_input_constant(&"INPUT_FRAME_OFFSET_MOVE_X"), 0.0)
	packet.encode_float(_input_constant(&"INPUT_FRAME_OFFSET_MOVE_Y"), 0.0)
	packet.encode_float(_input_constant(&"INPUT_FRAME_OFFSET_LOOK_X"), 0.0)
	packet.encode_float(_input_constant(&"INPUT_FRAME_OFFSET_LOOK_Y"), 0.0)
	packet.encode_u32(_input_constant(&"INPUT_FRAME_OFFSET_HELD_COUNT"), held.size())
	packet.encode_u32(_input_constant(&"INPUT_FRAME_OFFSET_PRESSED_COUNT"), pressed.size())
	packet.encode_u32(_input_constant(&"INPUT_FRAME_OFFSET_RELEASED_COUNT"), released.size())
	var offset := payload_offset
	for ids in [held, pressed, released]:
		for action_id in ids:
			packet.encode_u32(offset, int(action_id))
			offset += action_id_len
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
