extends SceneTree
## take_packed_streams SoA 接收端验收：夹具驱动生产分发、解码、实体记录和显示。

const CLIENT := preload("res://bevy_client/bevy_client.gd")
const HEALTH_BAR := preload("res://ui/widgets/health_bar.tscn")
const INTERACT_PROMPT := preload("res://ui/widgets/interact_prompt.tscn")
const ENTITY_ID := 4101
const PRIVATE_FIELD := 0x0101
const PUBLIC_FIELD := 0x0102

var _manager := StreamFixture.new()
var _client := CLIENT.new()
var _hud: HealthBar
var _bar: ProgressBar
var _value: Label
var _tick := 0
var _checks := 0
var _failures := 0


func _initialize() -> void:
	_run.call_deferred()


func _run() -> void:
	_manager.name = "StreamFixture"
	root.add_child(_manager)
	_client.manager_path = _manager.get_path()
	_client.autostart = false
	_client.enable_input = false
	root.add_child(_client)
	_client.set_process(false) # 由夹具逐帧驱动生产 _process，不让场景树抢先消费。
	_client._on_bevy_started(1)

	var host := HudHost.new()
	host.client = _client
	root.add_child(host)
	_hud = HEALTH_BAR.instantiate() as HealthBar
	host.add_child(_hud)
	_hud.attach(host)
	_bar = _hud.get_node("Bar") as ProgressBar
	_value = _hud.get_node("Value") as Label

	_test_bridge_field_channel()
	var allowed := _test_permission_cycle()
	if allowed != null:
		var reattached := _test_detach_and_reattach(allowed)
		if reattached != null:
			_test_coalesced_reattach(reattached)

	_test_voxel_target(host)
	_test_client_field_channel()
	_test_stream_validation()
	await _test_compiled_survival_mode()
	_hud.detach()
	host.free()
	_client.free()
	_manager.free()
	print("[presentation_access] checks=%d failures=%d" % [_checks, _failures])
	quit(0 if _failures == 0 else 1)


func _test_permission_cycle() -> EntityData:
	_consume(_snapshot(9, 7, [53.0, 105.0]))
	var record := _client.get_entity(ENTITY_ID)
	if not _check(record != null, "allowed: entity attached"):
		return null
	_expect_public("allowed", record, 9)
	_check(_client.codec.ext_field(record, PRIVATE_FIELD) == 7, "allowed: private EXT field decoded")
	_expect_health("allowed", record, [53.0, 105.0])

	# 仅权限变化：HEALTH 移除，EXT 仍发完整快照，但仅含 public 字段。
	_consume([
		_command(BevyEnums.Cmd.REMOVE, BevyEnums.Payload.HEALTH),
		_command(BevyEnums.Cmd.UPDATE, BevyEnums.Payload.EXT, _ext_fields(9)),
	])
	_check(_client.get_entity(ENTITY_ID) == record, "revoked: same entity record remains")
	_check(_client.input_context.controlled_entity() == record, "revoked: control remains unchanged")
	_expect_public("revoked", record, 9)
	_check(_client.codec.ext_field(record, PRIVATE_FIELD) == null, "revoked: private EXT field removed")
	_expect_health("revoked", record)

	# 恢复帧携带当前值；接收端此前没有见过这组私有值。
	_consume([
		_command(BevyEnums.Cmd.ADD, BevyEnums.Payload.HEALTH, [], [76.0, 125.0]),
		_command(BevyEnums.Cmd.UPDATE, BevyEnums.Payload.EXT, _ext_fields(9, 12)),
	])
	_check(_client.get_entity(ENTITY_ID) == record, "restored: same entity record remains")
	_expect_public("restored", record, 9)
	_check(_client.codec.ext_field(record, PRIVATE_FIELD) == 12, "restored: current private EXT value")
	_expect_health("restored", record, [76.0, 125.0])
	return record


func _test_detach_and_reattach(prior: EntityData) -> EntityData:
	_consume([_command(BevyEnums.Cmd.DETACH)])
	_check(_client.get_entity(ENTITY_ID) == null and _client.entity_count() == 0,
		"left view: entity absent from registry")
	_check(prior.component_kinds().is_empty(), "left view: retained record has no old components")
	_check(_client.input_context.controlled_entity() == null, "left view: no controlled entity")
	_expect_hidden_health("left view")

	_consume(_snapshot(15, 21, [88.0, 140.0]))
	var current := _client.get_entity(ENTITY_ID)
	if not _check(current != null and current != prior, "re-entered: new record for same entity ID"):
		return null
	_expect_public("re-entered", current, 15)
	_check(_client.codec.ext_field(current, PRIVATE_FIELD) == 21, "re-entered: current private EXT value")
	_expect_health("re-entered", current, [88.0, 140.0])
	return current


func _test_coalesced_reattach(prior: EntityData) -> void:
	# 单槽合并后的形状：消费者没看到中间的 DETACH，收到最新 ATTACH 与公开快照。
	# 这里验证接收端消费该结果，不在夹具里重做合并逻辑。
	_consume(_snapshot(18), 2)
	var current := _client.get_entity(ENTITY_ID)
	if not _check(current != null and current != prior, "coalesced: ATTACH replaces the old record"):
		return
	_check(prior.component_kinds().is_empty(), "coalesced: old record has no surviving components")
	_check(_client.input_context.controlled_entity() == current, "coalesced: control follows replacement")
	_expect_public("coalesced", current, 18)
	_check(_client.codec.ext_field(current, PRIVATE_FIELD) == null, "coalesced: private EXT value absent")
	_expect_health("coalesced", current)


func _test_voxel_target(host: Node) -> void:
	var rig := CameraRig.new()
	rig.capture_mouse = false
	root.add_child(rig)
	rig.make_current()
	rig.bind(_client)
	var prompt := INTERACT_PROMPT.instantiate() as InteractPrompt
	host.add_child(prompt)
	prompt.attach(host)

	var corners := [4.0, 5.0, -6.0, 0.0, 0.0, -0.5, 0.0, 0.75, 0.0, 0.3, 0.0, 0.0]
	_consume([
		_command(BevyEnums.Cmd.ADD, BevyEnums.Payload.CAMERA, [], [0.0, 0.0]),
		_command(BevyEnums.Cmd.ADD, BevyEnums.Payload.INTERACTION, [10, 1, InputBindings.TARGET_BLOCK]),
		_command(BevyEnums.Cmd.ADD, BevyEnums.Payload.VOXEL_TARGET, [1], corners),
	])
	rig.set_ui_blocked(true) # 触屏释放鼠标，但不会隐藏体素轮廓。
	rig._process(0.0)
	var outline := rig.get_node_or_null("VoxelTargetOutline") as VoxelTargetOutline
	if _check(outline != null and outline.is_visible_in_tree(), "voxel: active outline on current camera"):
		_check(outline.global_position.is_equal_approx(Vector3(4, 5, -6)), "voxel: world origin decoded")
		var expected := Basis(Vector3(0, 0, -0.5), Vector3(0, 0.75, 0), Vector3(0.3, 0, 0))
		_check(outline.global_basis.is_equal_approx(expected), "voxel: oriented edges decoded")
		_check(outline.mesh.surface_get_arrays(0)[Mesh.ARRAY_VERTEX].size() == 24, "voxel: twelve edges")
		rig.set_voxel_target_blocked(true)
		_check(not outline.is_visible_in_tree(), "voxel: menu hides the outline immediately")
		rig.set_voxel_target_blocked(false)
		rig._process(0.0)
		_check(outline.is_visible_in_tree(), "voxel: outline returns when menu closes")
	var ctx := _client.input_context
	_check(ctx.interaction_target() == InputBindings.TARGET_BLOCK and ctx.interaction_enabled(),
		"voxel: block action context preserved")
	_check(not prompt.is_visible_in_tree(), "voxel: block doesn't display the entity prompt")

	_consume([
		_command(BevyEnums.Cmd.UPDATE, BevyEnums.Payload.VOXEL_TARGET, [0], corners),
		_command(BevyEnums.Cmd.UPDATE, BevyEnums.Payload.INTERACTION, [5, 1, InputBindings.TARGET_ENTITY]),
	])
	rig._process(0.0)
	if outline != null:
		_check(not outline.is_visible_in_tree(), "voxel: miss hides the outline")
	_check(prompt.is_visible_in_tree(), "voxel: unrelated entity interaction still shows its prompt")
	_consume([_command(BevyEnums.Cmd.REMOVE, BevyEnums.Payload.INTERACTION)])
	_check(not prompt.is_visible_in_tree(), "voxel: removing entity interaction hides its prompt")
	prompt.detach()
	prompt.free()
	rig.free()


func _expect_public(stage: String, record: EntityData, field_value: int) -> void:
	_check(record.get_component(BevyEnums.Payload.VISIBILITY) == {"visible": true},
		stage + ": public visibility remains true")
	_check(_client.codec.ext_field(record, PUBLIC_FIELD) == field_value, stage + ": public EXT value")


func _expect_health(stage: String, record: EntityData, expected: Array = []) -> void:
	var health: Variant = record.get_component(BevyEnums.Payload.HEALTH)
	if expected.is_empty():
		_check(health == null, stage + ": exact health removed from record")
		_expect_hidden_health(stage)
		return
	_check(health == {"current": expected[0], "max": expected[1]}, stage + ": exact health decoded")
	_check(_hud.is_visible_in_tree(), stage + ": health HUD is visible")
	_check(_value.text == "%d / %d" % expected, stage + ": health HUD shows current and max")
	_check(is_equal_approx(_bar.value, expected[0]) and is_equal_approx(_bar.max_value, expected[1]),
		stage + ": progress bar uses current and max")


func _expect_hidden_health(stage: String) -> void:
	_check(not _hud.is_visible_in_tree(), stage + ": health HUD hides")
	_check(_value.text.is_empty() and _bar.value == 0.0 and _bar.max_value == 1.0,
		stage + ": HUD controls retain no stale exact health")


func _snapshot(public_value: int, private_value: Variant = null, health: Array = []) -> Array[Dictionary]:
	var commands: Array[Dictionary] = [
		_command(BevyEnums.Cmd.ATTACH),
		_command(BevyEnums.Cmd.ADD, BevyEnums.Payload.VISIBILITY, [1]),
		_command(BevyEnums.Cmd.ADD, BevyEnums.Payload.EXT, _ext_fields(public_value, private_value)),
	]
	if not health.is_empty():
		commands.append(_command(BevyEnums.Cmd.ADD, BevyEnums.Payload.HEALTH, [], health))
	# INPUTCAPS 使真实 BevyInputContext 在血条载荷到达后选择同一个受控实体。
	commands.append(_command(BevyEnums.Cmd.ADD, BevyEnums.Payload.INPUTCAPS, [0, 0, 1, 1, 1]))
	return commands


func _ext_fields(public_value: int, private_value: Variant = null) -> Array:
	var tag := BevyEnums.EXT_TAG_I32
	if private_value == null:
		return [1, PUBLIC_FIELD, tag, public_value]
	return [2, PRIVATE_FIELD, tag, private_value, PUBLIC_FIELD, tag, public_value]


func _command(kind: int, payload: int = BevyEnums.PAYLOAD_NONE, ints: Array = [], floats: Array = []) -> Dictionary:
	return {"kind": kind, "payload": payload, "ints": ints, "floats": floats}


func _consume(commands: Array[Dictionary], ticks_elapsed: int = 1) -> void:
	_tick += ticks_elapsed
	_manager.next_frame = _packed_frame(commands)
	_client._process(0.0)


func _packed_frame(commands: Array[Dictionary], session: int = 1, seq: int = -1) -> Dictionary:
	var kinds := PackedInt32Array()
	var entity_ids := PackedInt64Array()
	var payload_kinds := PackedInt32Array()
	var f32_pool := PackedFloat32Array()
	var i32_pool := PackedInt64Array()
	var f32_offsets := PackedInt64Array()
	var f32_counts := PackedInt64Array()
	var i32_offsets := PackedInt64Array()
	var i32_counts := PackedInt64Array()
	for command in commands:
		kinds.append(command["kind"])
		entity_ids.append(ENTITY_ID)
		payload_kinds.append(command["payload"])
		var floats := PackedFloat32Array(command["floats"])
		f32_offsets.append(f32_pool.size())
		f32_counts.append(floats.size())
		f32_pool.append_array(floats)
		var ints := PackedInt64Array(command["ints"])
		i32_offsets.append(i32_pool.size())
		i32_counts.append(ints.size())
		i32_pool.append_array(ints)
	var frame_seq := _tick if seq < 0 else seq
	var frame_tick := _tick if seq < 0 else seq
	return {
		"session": session, "seq": frame_seq, "tick": frame_tick,
		"render_clock_ms": frame_tick * 16,
		"timestep_ms": 16.0, "command_count": kinds.size(), "kinds": kinds,
		"entity_ids": entity_ids, "payload_kinds": payload_kinds,
		"f32_pool": f32_pool, "f32_offsets": f32_offsets, "f32_counts": f32_counts,
		"i32_pool": i32_pool, "i32_offsets": i32_offsets, "i32_counts": i32_counts,
	}


func _field_entry(short_id: int, alias_name: String) -> Dictionary:
	return {
		"short_id": short_id, "component": "test", "component_type_id": 1,
		"source_field_id": short_id, "source_name": alias_name, "alias": alias_name,
		"source_type": 0, "display_type": 0, "source_unit": "",
		"audience": 2, "sample": 0,
	}


func _field_sample(entity: int, field: int, value: float,
		generation: int = 1, resolution: int = 0) -> Dictionary:
	return {
		"entity": entity, "field": field, "generation": generation,
		"value": value, "resolution": resolution,
	}


func _field_frame(fields: Array, session: int, catalog_version: int,
		public_version: int, samples: Array, expired: Array = []) -> Dictionary:
	return {
		"catalog": {
			"version": catalog_version,
			"public_catalog_version": public_version,
			"fields": fields,
		},
		"batch": {
			"observer": 1, "session": session, "catalog_version": catalog_version,
			"public_catalog_version": public_version, "render_tick": 1.0,
			"samples": samples, "expired": expired,
		},
	}


func _test_bridge_field_channel() -> void:
	if ClassDB.class_exists("BevyAppManager"):
		var native = ClassDB.instantiate("BevyAppManager")
		_check(native != null and native.has_method("take_field_frame"),
			"field bridge: native manager forwards take_field_frame")
		if native != null:
			native.free()

	var fixture := FieldFrameFixture.new()
	root.add_child(fixture)
	var bridge := BevyBridge.new(fixture)
	_check(bridge.take_field_frame().is_empty(), "field bridge: no new frame is empty")

	var clear := _field_frame([], -1, 0, -1, [])
	fixture.next_frame = clear
	var got := bridge.take_field_frame()
	_check(not got.is_empty(), "field bridge: cleared frame differs from no frame")
	_check(got == clear, "field bridge: full frame returned unchanged")
	_check(got.has("catalog") and got.has("batch"), "field bridge: catalog and batch present")
	_check(bridge.field_values([ENTITY_ID], ["hunger_current"]).is_empty(),
		"field bridge: cleared frame exposes no values")
	_check(bridge.take_field_frame().is_empty(), "field bridge: no stale catalog cached after clear")

	# 键名与 Rust field_catalog_to_dictionary / field_batch_to_dictionary 契约一致；
	# 编译生存饥饿视图别名来自 game-core views/survival.jsonc。
	var frame := _field_frame(
		[_field_entry(1, "hunger_current"), _field_entry(2, "hunger_max")],
		1, 7, 9,
		[_field_sample(ENTITY_ID, 1, 7.0), _field_sample(ENTITY_ID, 2, 10.0),
			_field_sample(77, 1, 4.0)])
	fixture.next_frame = frame
	bridge.take_field_frame()
	_check(bridge.field_values([ENTITY_ID, 999], ["hunger_current", "missing"])
		== {ENTITY_ID: {"hunger_current": 7.0}},
		"field bridge: batch read filters entity and alias")
	_check(bridge.field_values([ENTITY_ID], ["hunger_current", "hunger_max"])
		== {ENTITY_ID: {"hunger_current": 7.0, "hunger_max": 10.0}},
		"field bridge: hunger view aliases readable")
	_check(bridge.take_field_frame().is_empty(), "field bridge: empty dict means no new frame")
	_check(bridge.field_values([ENTITY_ID], ["hunger_current"]).has(ENTITY_ID),
		"field bridge: empty dict retains current values")

	# 目录换版本但样本引用旧短 ID：整帧失败关闭，不能留下旧权限值。
	fixture.next_frame = _field_frame(
		[_field_entry(9, "hunger_current")], 1, 8, 10,
		[_field_sample(ENTITY_ID, 1, 99.0)])
	bridge.take_field_frame()
	_check(bridge.field_values([ENTITY_ID], ["hunger_current"]).is_empty(),
		"field bridge: inconsistent catalog and batch fail closed")
	fixture.free()


func _test_client_field_channel() -> void:
	_client._on_bevy_started(1)
	_manager.next_frame = {}
	_manager.next_field_frame = _field_frame(
		[_field_entry(1, "hunger_current"), _field_entry(2, "hunger_max")], 1, 7, 9,
		[_field_sample(ENTITY_ID, 1, 7.0), _field_sample(ENTITY_ID, 2, 10.0)])
	_client._process(0.0)
	_check(_client.field_values([ENTITY_ID], ["hunger_current", "hunger_max"])
		== {ENTITY_ID: {"hunger_current": 7.0, "hunger_max": 10.0}},
		"field client: main loop consumes hunger view independently of presentation frames")
	_manager.next_field_frame = {}
	_client._process(0.0)
	_check(_client.field_values([ENTITY_ID], ["hunger_current"]).has(ENTITY_ID),
		"field client: no new frame keeps authorized values")
	_manager.next_field_frame = _field_frame(
		[_field_entry(2, "hunger_max")], 2, 11, 13,
		[_field_sample(ENTITY_ID, 2, 10.0)])
	_client._process(0.0)
	_check(_client.field_values([ENTITY_ID], ["hunger_current", "hunger_max"])
		== {ENTITY_ID: {"hunger_max": 10.0}},
		"field client: session change replaces catalog and samples")
	_manager.next_field_frame = _field_frame([], -1, 0, -1, [])
	_client._process(0.0)
	_check(_client.field_values([ENTITY_ID], ["hunger_max"]).is_empty(),
		"field client: explicit clear frame clears values")
	_manager.next_field_frame = _field_frame(
		[_field_entry(2, "hunger_max")], 3, 11, 13,
		[_field_sample(ENTITY_ID, 2, 10.0)])
	_client._process(0.0)
	_check(_client.field_values([ENTITY_ID], ["hunger_max"]).has(ENTITY_ID),
		"field client: values restored after clear")
	_client._start_backend()
	_check(_client.field_values([ENTITY_ID], ["hunger_max"]).is_empty(),
		"field client: reset/start clears values")
	_manager.next_field_frame = _field_frame(
		[_field_entry(2, "hunger_max")], 4, 11, 13,
		[_field_sample(ENTITY_ID, 2, 10.0)])
	_client._process(0.0)
	_check(_client.field_values([ENTITY_ID], ["hunger_max"]).has(ENTITY_ID),
		"field client: values present before stop")
	_client._on_bevy_stopped(0, 1)
	_check(_client.field_values([ENTITY_ID], ["hunger_max"]).is_empty(),
		"field client: stop clears authorized values")
	_check(_client.session_ticket() == 0 and _client.input.session_ticket() == 0,
		"field client: stop clears the active session ticket")


func _test_stream_validation() -> void:
	var manager := StreamFixture.new()
	manager.name = "ValidationFixture"
	root.add_child(manager)
	var client := CLIENT.new()
	client.manager_path = manager.get_path()
	client.autostart = false
	client.enable_input = false
	root.add_child(client)
	client.set_process(false)
	client._on_bevy_started(1)

	manager.next_frame = _packed_frame(_snapshot(7, null, [53.0, 105.0]), 1, 1)
	client._process(0.0)
	var record := client.get_entity(ENTITY_ID)
	if not _check(record != null, "validation: valid frame applies"):
		client.free()
		manager.free()
		return
	_check(record.get_component(BevyEnums.Payload.HEALTH) == {"current": 53.0, "max": 105.0}
		and client.codec.ext_field(record, PUBLIC_FIELD) == 7,
		"validation: valid frame decodes health and presentation fields")

	var changes: Array[Dictionary] = [
		_command(BevyEnums.Cmd.REMOVE, BevyEnums.Payload.HEALTH),
		_command(BevyEnums.Cmd.ADD, BevyEnums.Payload.VISIBILITY, [0]),
	]
	var bad_length := _packed_frame(changes, 1, 2)
	bad_length["kinds"] = PackedInt32Array([BevyEnums.Cmd.REMOVE])
	_expect_stream_rejected(manager, client, record, bad_length, 7, "column length mismatch")

	var bad_f32_offset := _packed_frame(changes, 1, 2)
	var f32_offsets: PackedInt64Array = bad_f32_offset["f32_offsets"]
	f32_offsets[1] = 1
	bad_f32_offset["f32_offsets"] = f32_offsets
	_expect_stream_rejected(manager, client, record, bad_f32_offset, 7,
		"f32 offset out of range")

	var bad_i32_count := _packed_frame(changes, 1, 2)
	var i32_counts: PackedInt64Array = bad_i32_count["i32_counts"]
	i32_counts[1] = -1
	bad_i32_count["i32_counts"] = i32_counts
	_expect_stream_rejected(manager, client, record, bad_i32_count, 7,
		"negative i32 count")

	var bad_i32_span := _packed_frame(changes, 1, 2)
	var i32_offsets: PackedInt64Array = bad_i32_span["i32_offsets"]
	i32_offsets[1] = 0
	bad_i32_span["i32_offsets"] = i32_offsets
	var i32_spans: PackedInt64Array = bad_i32_span["i32_counts"]
	i32_spans[1] = 2
	bad_i32_span["i32_counts"] = i32_spans
	_expect_stream_rejected(manager, client, record, bad_i32_span, 7,
		"i32 offset + count exceeds pool")

	var bad_missing := _packed_frame(changes, 1, 2)
	bad_missing.erase("i32_pool")
	_expect_stream_rejected(manager, client, record, bad_missing, 7,
		"missing required stream")

	var bad_type := _packed_frame(changes, 1, 2)
	bad_type["f32_pool"] = PackedInt64Array()
	_expect_stream_rejected(manager, client, record, bad_type, 7,
		"wrong stream array type")

	var bad_kind := _packed_frame(changes, 1, 2)
	var kinds: PackedInt32Array = bad_kind["kinds"]
	kinds[1] = 99
	bad_kind["kinds"] = kinds
	_expect_stream_rejected(manager, client, record, bad_kind, 7,
		"unknown command kind")

	var bad_payload := _packed_frame(changes, 1, 2)
	var payloads: PackedInt32Array = bad_payload["payload_kinds"]
	payloads[1] = 7
	bad_payload["payload_kinds"] = payloads
	_expect_stream_rejected(manager, client, record, bad_payload, 7,
		"unknown payload kind")

	var bad_sentinel := _packed_frame(
		[_command(BevyEnums.Cmd.ATTACH, BevyEnums.Payload.TRANSFORM)], 1, 2)
	_expect_stream_rejected(manager, client, record, bad_sentinel, 7,
		"non-payload command carries payload kind")

	var bad_session := _packed_frame(changes, 0, 2)
	_expect_stream_rejected(manager, client, record, bad_session, 7,
		"zero session rejected")

	manager.next_frame = _packed_frame(
		[_command(BevyEnums.Cmd.UPDATE, BevyEnums.Payload.EXT, _ext_fields(8))], 1, 2)
	client._process(0.0)
	_check(client.codec.ext_field(record, PUBLIC_FIELD) == 8,
		"validation: rejected batches do not advance last seq")

	_expect_stream_rejected(manager, client, record,
		_packed_frame([_command(BevyEnums.Cmd.UPDATE, BevyEnums.Payload.EXT, _ext_fields(9))], 1, 2),
		8, "duplicate seq rejected")
	_expect_stream_rejected(manager, client, record,
		_packed_frame([_command(BevyEnums.Cmd.UPDATE, BevyEnums.Payload.EXT, _ext_fields(10))], 1, 1),
		8, "decreasing seq rejected")

	manager.next_field_frame = _field_frame(
		[_field_entry(1, "hunger_current")], 1, 7, 9,
		[_field_sample(ENTITY_ID, 1, 8.0)])
	client._process(0.0)
	_check(client.field_values([ENTITY_ID], ["hunger_current"]).has(ENTITY_ID),
		"validation: field channel active before deferred new session")

	var takes_before := manager.stream_takes
	manager.next_frame = _packed_frame(_snapshot(11), 2, 1)
	client._process(0.0)
	_check(manager.stream_takes == takes_before + 1
		and client.get_entity(ENTITY_ID) == record
		and client.codec.ext_field(record, PUBLIC_FIELD) == 8,
		"validation: new session first frame held before deferred started")

	manager.next_frame = _packed_frame(_snapshot(99), 2, 2)
	manager.next_field_frame = _field_frame([], -1, 0, -1, [])
	client._process(0.0)
	_check(manager.stream_takes == takes_before + 1 and not manager.next_frame.is_empty(),
		"validation: pending new session frame does not consume newer frames early")
	_check(client.field_values([ENTITY_ID], ["hunger_current"]).is_empty(),
		"validation: field clear frame still consumed while stream pending")

	client._on_bevy_started(2)
	client._process(0.0)
	var pending_record := client.get_entity(ENTITY_ID)
	_check(manager.stream_takes == takes_before + 1 and not manager.next_frame.is_empty()
		and pending_record != null
		and client.codec.ext_field(pending_record, PUBLIC_FIELD) == 11,
		"validation: deferred started applies pending first frame without taking newer frame")

	client._process(0.0)
	var next_record := client.get_entity(ENTITY_ID)
	_check(next_record != null and client.codec.ext_field(next_record, PUBLIC_FIELD) == 99,
		"validation: next new session frame applies in order")

	manager.next_frame = _packed_frame(_snapshot(50), 1, 3)
	client._process(0.0)
	_check(client.get_entity(ENTITY_ID) == next_record
		and client.codec.ext_field(next_record, PUBLIC_FIELD) == 99,
		"validation: stale old session frame rejected")

	client.free()
	manager.free()


func _expect_stream_rejected(manager, client, record: EntityData,
		frame: Dictionary, expected_public: int, label: String) -> void:
	manager.next_frame = frame
	client._process(0.0)
	_check(client.get_entity(ENTITY_ID) == record
		and record.get_component(BevyEnums.Payload.HEALTH) == {"current": 53.0, "max": 105.0}
		and record.get_component(BevyEnums.Payload.VISIBILITY) == {"visible": true}
		and client.codec.ext_field(record, PUBLIC_FIELD) == expected_public,
		"validation: %s rejected whole batch" % label)


func _test_compiled_survival_mode() -> void:
	# 追加在末尾，旧枚举值及默认模式保持不变。
	_check(int(CLIENT.Mode.DEMO) == 0 and int(CLIENT.Mode.STREAMING) == 4
		and int(CLIENT.Mode.COMPILED_SURVIVAL) == 5,
		"compiled survival: mode appended without renumbering")
	var saved_mode: int = _client.mode
	var saved_fixed: float = _client.fixed_hz
	var saved_runner: float = _client.runner_hz
	var saved_compiled: int = _manager.compiled_starts
	var saved_entity: int = _manager.entity_starts

	_check(not _client.has_method("scan_mod_packages")
		and not _client.has_method("get_param_schema")
		and not _client.has_method("_ensure_mod_packages"),
		"legacy mod assembly entry points removed from BevyClient")
	# 场景转发：显式模式调用 start_bevy_compiled_survival_with_options，且先清空旧字段值。
	_client.mode = CLIENT.Mode.COMPILED_SURVIVAL
	_client.fixed_hz = 60.0
	_client.runner_hz = 60.0
	_manager.next_frame = {}
	_manager.next_field_frame = _field_frame(
		[_field_entry(1, "hunger_current")], 5, 17, 19,
		[_field_sample(ENTITY_ID, 1, 7.0)])
	_client._process(0.0)
	_check(_client.field_values([ENTITY_ID], ["hunger_current"]).has(ENTITY_ID),
		"compiled survival: field values present before switch")
	_client._start_backend()
	_check(_manager.compiled_starts == saved_compiled + 1,
		"compiled survival: mode forwards to start_bevy_compiled_survival_with_options")
	_check(_manager.compiled_options.back() == [PackedStringArray(), 0x00C0FFEE],
		"compiled survival: default new world passes empty packages and default seed")
	_check(_manager.entity_starts == saved_entity,
		"compiled survival: mode does not fall back to old entity backend")
	_check(_client.field_values([ENTITY_ID], ["hunger_current"]).is_empty(),
		"compiled survival: start clears prior field values")
	_check(_client.start_world(PackedByteArray(), {
		"seed": 0x2A, "packages": PackedStringArray(["user://pkg_a", "user://pkg_b"]),
	}), "compiled survival: explicit content packages and seed accepted")
	_check(_manager.compiled_options.back() == [
		PackedStringArray([ProjectSettings.globalize_path("user://pkg_a"),
			ProjectSettings.globalize_path("user://pkg_b")]), 0x2A,
	], "compiled survival: content packages and seed forwarded to extension")
	_check(not _client.start_world(PackedByteArray(), {"seed": -1}),
		"compiled survival: negative seed rejected before extension")
	var compiled_before_reject := _manager.compiled_starts

	# 拒绝非 60Hz；不能偷偷启动或回退旧模式。
	_client.fixed_hz = 30.0
	_client._start_backend()
	_check(_manager.compiled_starts == compiled_before_reject,
		"compiled survival: rejects non-60 fixed_hz")
	_client.fixed_hz = 60.0
	_client.runner_hz = 30.0
	_client._start_backend()
	_check(_manager.compiled_starts == compiled_before_reject,
		"compiled survival: rejects non-60 runner_hz")
	_client.runner_hz = 60.0

	# 开发模式与隔离调试重建：必须显式开启，重建复用原种子/最新内容包路径，恢复正式世界清空调试参数。
	var saved_development_mode: bool = _client.development_mode_enabled()
	var starts_before_debug := _manager.compiled_starts
	_check(not _client.start_world(PackedByteArray(), {"debug": true}),
		"debug rebuild: requires development mode")
	_check(_manager.compiled_starts == starts_before_debug,
		"debug rebuild: disabled mode never launches backend")
	_client.set_development_mode(true)
	_check(_client.development_mode_enabled(), "debug rebuild: development mode toggle enables")
	_check(_client.start_world(PackedByteArray(), {
		"seed": 0x55, "packages": PackedStringArray(["user://pkg_dbg"]), "debug": true,
	}), "debug rebuild: debug world starts through new-world path")
	_check(_manager.compiled_options.back() == [
		PackedStringArray([ProjectSettings.globalize_path("user://pkg_dbg")]), 0x55,
	], "debug rebuild: forwards original seed and content packages")
	_check(_client.is_debug_world(), "debug rebuild: session marked as debug world")
	var debug_starts := _manager.compiled_starts
	_check(_client.rebuild_debug_world(),
		"debug rebuild: rebuild reuses original new-world options")
	_check(_manager.compiled_starts == debug_starts + 1
		and _manager.compiled_options.back() == [
			PackedStringArray([ProjectSettings.globalize_path("user://pkg_dbg")]), 0x55,
		], "debug rebuild: latest JSONC packages and same seed resubmitted")
	_check(await _client.save_world("user://worlds/Formal.save") == ERR_INVALID_PARAMETER,
		"debug rebuild: debug world rejects formal save paths")
	_client.set_development_mode(false)
	_check(not _client.rebuild_debug_world(),
		"debug rebuild: disabled development mode blocks rebuild")
	_client.set_development_mode(true)
	_check(_client.start_world(PackedByteArray([1, 2, 3])),
		"debug rebuild: restore path still accepted")
	_check(not _client.is_debug_world() and _client.current_debug_options().is_empty(),
		"debug rebuild: restored formal world clears debug rebuild options")
	_check(not _client.rebuild_debug_world(),
		"debug rebuild: restored formal world cannot quick-rebuild")
	_client.set_development_mode(saved_development_mode)

	# 旧扩展只有无参 start_bevy_compiled_survival、缺少 with_options：
	# 明确报错且绝不回退旧入口或实体演示，也不提前清空已有会话字段。
	var old_manager := LegacyExtensionFixture.new()
	old_manager.name = "LegacyCompiledFixture"
	old_manager.next_field_frame = _field_frame(
		[_field_entry(1, "hunger_current")], 6, 21, 23,
		[_field_sample(ENTITY_ID, 1, 9.0)])
	root.add_child(old_manager)
	var old_client := CLIENT.new()
	old_client.manager_path = old_manager.get_path()
	old_client.autostart = false
	old_client.enable_input = false
	old_client.mode = CLIENT.Mode.COMPILED_SURVIVAL
	root.add_child(old_client)
	old_client.set_process(false)
	old_client._process(0.0)
	_check(old_client.field_values([ENTITY_ID], ["hunger_current"]).has(ENTITY_ID),
		"compiled survival: existing session field values present before rejected start")
	old_client._start_backend()
	_check(old_manager.legacy_compiled_starts == 0 and old_manager.entity_starts == 0,
		"compiled survival: missing with_options never falls back to old or entity entry")
	_check(old_client.field_values([ENTITY_ID], ["hunger_current"]).has(ENTITY_ID),
		"compiled survival: rejected start preserves existing session field state")
	old_client.free()
	old_manager.free()

	# 非 DEMO 模式缺少指定接口：不回退实体演示，也不清空已有字段。
	for fallback_mode in [
		CLIENT.Mode.VOXEL_DEMO, CLIENT.Mode.VOXEL_PERF,
		CLIENT.Mode.GAMEPLAY_TEST, CLIENT.Mode.STREAMING,
	]:
		_client.mode = fallback_mode
		_manager.next_field_frame = _field_frame(
			[_field_entry(1, "hunger_current")], 7, 25, 27,
			[_field_sample(ENTITY_ID, 1, 11.0)])
		_client._process(0.0)
		_manager.next_field_frame = {}
		_check(_client.field_values([ENTITY_ID], ["hunger_current"]).has(ENTITY_ID),
			"mode %d: field values present before rejected start" % fallback_mode)
		var entity_before := _manager.entity_starts
		_client._start_backend()
		_check(_manager.entity_starts == entity_before,
			"mode %d: missing entry never falls back to entity demo" % fallback_mode)
		_check(_client.field_values([ENTITY_ID], ["hunger_current"]).has(ENTITY_ID),
			"mode %d: rejected start preserves existing field state" % fallback_mode)

	# 显式选择 DEMO 本身仍走实体演示入口。
	_client.mode = CLIENT.Mode.DEMO
	_manager.next_field_frame = {}
	var entity_before_demo := _manager.entity_starts
	_client._start_backend()
	_check(_manager.entity_starts == entity_before_demo + 1,
		"demo mode: explicit DEMO still starts entity backend")
	_client.mode = saved_mode
	_client.fixed_hz = saved_fixed
	_client.runner_hz = saved_runner


func _check(condition: bool, message: String) -> bool:
	_checks += 1
	if not condition:
		_failures += 1
		printerr("[presentation_access] FAIL: " + message)
	return condition


class HudHost extends Node:
	var client: Node

	func get_client() -> Node:
		return client


class StreamFixture extends Node:
	var next_frame: Dictionary
	var next_field_frame: Dictionary = {}
	var compiled_starts := 0
	var compiled_options: Array = []
	var restore_calls := 0
	var entity_starts := 0
	var stream_takes := 0

	func take_packed_streams() -> Dictionary:
		stream_takes += 1
		var frame := next_frame
		next_frame = {}
		return frame

	func take_field_frame() -> Dictionary:
		var frame := next_field_frame
		next_field_frame = {}
		return frame

	func start_bevy_compiled_survival_with_options(packages: PackedStringArray, seed: int) -> void:
		compiled_starts += 1
		compiled_options.append([packages, seed])

	func restore_bevy_compiled_survival(_data: PackedByteArray) -> void:
		restore_calls += 1

	func start_bevy_with_config(_fixed_hz: float, _runner_hz: float, _enable_demo: bool) -> void:
		entity_starts += 1

	func get_prototype_table() -> Array:
		return []

	func get_action_table() -> Array:
		return []

	func get_input_channels() -> Array:
		return []

	func get_semantic_tables() -> Dictionary:
		return {}

	func drain_presentation_events() -> Array:
		return []

	func render_alpha() -> float:
		return 1.0


class LegacyExtensionFixture extends Node:
	var next_frame: Dictionary = {}
	var next_field_frame: Dictionary = {}
	var entity_starts := 0
	var legacy_compiled_starts := 0

	func take_packed_streams() -> Dictionary:
		var frame := next_frame
		next_frame = {}
		return frame

	func take_field_frame() -> Dictionary:
		var frame := next_field_frame
		next_field_frame = {}
		return frame

	func start_bevy_compiled_survival() -> void:
		legacy_compiled_starts += 1

	func start_bevy_with_config(_fixed_hz: float, _runner_hz: float, _enable_demo: bool) -> void:
		entity_starts += 1

	func get_prototype_table() -> Array:
		return []

	func get_action_table() -> Array:
		return []

	func get_input_channels() -> Array:
		return []

	func get_semantic_tables() -> Dictionary:
		return {}

	func drain_presentation_events() -> Array:
		return []

	func render_alpha() -> float:
		return 1.0


class FieldFrameFixture extends Node:
	var next_frame: Dictionary = {}

	func take_field_frame() -> Dictionary:
		var frame := next_frame
		next_frame = {}
		return frame
