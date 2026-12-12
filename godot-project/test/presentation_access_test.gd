extends SceneTree
## PACKED_STREAMS 接收端验收：SoA 夹具驱动生产分发、解码、实体记录和显示。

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
	_client.channel = BevyEnums.Channel.PACKED_STREAMS
	_client.autostart = false
	_client.enable_input = false
	root.add_child(_client)
	_client.set_process(false) # 由夹具逐帧驱动生产 _process，不让场景树抢先消费。

	var host := HudHost.new()
	host.client = _client
	root.add_child(host)
	_hud = HEALTH_BAR.instantiate() as HealthBar
	host.add_child(_hud)
	_hud.attach(host)
	_bar = _hud.get_node("Bar") as ProgressBar
	_value = _hud.get_node("Value") as Label

	var allowed := _test_permission_cycle()
	if allowed != null:
		var reattached := _test_detach_and_reattach(allowed)
		if reattached != null:
			_test_coalesced_reattach(reattached)

	_test_voxel_target(host)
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


func _packed_frame(commands: Array[Dictionary]) -> Dictionary:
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
	return {
		"session": 1, "seq": _tick, "tick": _tick, "render_clock_ms": _tick * 16,
		"timestep_ms": 16.0, "command_count": kinds.size(), "kinds": kinds,
		"entity_ids": entity_ids, "payload_kinds": payload_kinds,
		"f32_pool": f32_pool, "f32_offsets": f32_offsets, "f32_counts": f32_counts,
		"i32_pool": i32_pool, "i32_offsets": i32_offsets, "i32_counts": i32_counts,
	}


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

	func take_packed_streams() -> Dictionary:
		var frame := next_frame
		next_frame = {}
		return frame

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
