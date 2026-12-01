class_name BevyInput
extends RefCounted
## 输入采集门面（Godot -> game-core）。
##
## 自动从 game-core 拉取动作表并注册 / 校验 Godot 的 InputMap，
## 业务侧只面对「语义动作名」，不再手拼 held/pressed/released。
##
## 物理 InputMap 和虚拟来源在这里合并；玩法能力过滤仍由后台决定。

signal action_pressed(action: String)
signal action_released(action: String)

## 物理绑定令牌 -> Godot 物理键。
##
## 「哪个物理键」是 Godot 自己的配置：game-core 只给「动作名 -> 通道位」，
## 不含按键（改键不影响逻辑）。这里的表只用于首次注册动作时的默认绑定；
## 已存在的动作不覆盖，改键请直接在 Project Settings → Input Map 里改。
const KEY_BY_BINDING := {
	"W": KEY_W,
	"A": KEY_A,
	"S": KEY_S,
	"D": KEY_D,
	"Space": KEY_SPACE,
	"Shift": KEY_SHIFT,
	"F": KEY_F,
	"E": KEY_E,
	"Ctrl": KEY_CTRL,
	"C": KEY_C,
	"R": KEY_R,
	"Q": KEY_Q,
}

const MOUSE_BY_BINDING := {
	"MouseLeft": MOUSE_BUTTON_LEFT,
	"MouseMiddle": MOUSE_BUTTON_MIDDLE,
	"MouseRight": MOUSE_BUTTON_RIGHT,
}

## 输入绑定层（槽位 / 提示 / 上下文重映射）。用 preload 避免依赖全局类名缓存。
const INPUT_BINDINGS := preload("res://ui/input/input_bindings.gd")

## 动作名 -> 首次注册时的默认绑定令牌（game-core 的动作表只有 name / bit）。
## 表里没有的动作（例如 mod 新增）只注册动作名，请在编辑器里手动绑定。
const DEFAULT_BINDING_BY_ACTION := {
	"move_forward": "W",
	"move_back": "S",
	"move_left": "A",
	"move_right": "D",
	"jump": "Space",
	"glide": "Shift",
	"flight_toggle": "F",
	"interact": "E",
	"attack": "MouseLeft",
	"break_block": "MouseMiddle",
	"place_block": "MouseRight",
	"sprint": "Ctrl",
	"crouch": "C",
	"reload": "R",
	"drop_item": "Q",
}

const EDGE_PRESS := 1
const EDGE_RELEASE := 2

## 本帧原始轴值（死区/曲线在 game-core，Godot 传原始值）。
var move: Vector2 = Vector2.ZERO
## 本帧累计的视角像素位移。
var look_delta: Vector2 = Vector2.ZERO
## 后端输入源 ID，不是各控件的所有者 ID。
var source_id: int = 1

# _manager 不能标注成 Node —— 扩展方法在 Node 上不存在。
var _manager = null
## 输入能力上下文（BevyClient 在 input_context 就绪后注入）。
var _input_context = null
var _action_names := PackedStringArray()
var _held := {}
var _pressed := {}
var _released := {}
var _virtual_owners := {} # action -> { source: strength }
var _virtual_edges := {} # aggregate virtual press/release flags
var _virtual_pulses := {}
var _physical_edges := {} # native action edges since the last sample or gate transition
var _last_physical_raw_held := {}
var _last_physical_held := {}
var _last_virtual_held := {}
var _last_native_edge_frame := -1
var _mod_action_modes := {}
var _gameplay_enabled := true
var _focused := true
var _physical_blocked := false
var _physical_wait_release := {}
var _mouse_look_accum := Vector2.ZERO
var _virtual_look_accum := Vector2.ZERO


func setup(manager, p_source_id: int = 1) -> void:
	_manager = manager
	source_id = p_source_id
	_register_actions()


## 仅将物理键鼠 / 手柄输入按当前交互目标重映射；虚拟动作已经是语义动作。
func set_input_context(ctx) -> void:
	_input_context = ctx


## 第一个虚拟所有者按下，最后一个释放；同方向取最大强度而不是累加。
func set_virtual_action(source: int, action: String, strength: float) -> void:
	if not _accepts_input() or not _action_names.has(action) or not is_finite(strength):
		return
	var owners: Dictionary = _virtual_owners.get(action, {})
	var was_held := not owners.is_empty()
	if strength > 0.0:
		owners[source] = minf(strength, 1.0)
		_virtual_owners[action] = owners
	elif owners.erase(source) and owners.is_empty():
		_virtual_owners.erase(action)
	var held := not owners.is_empty()
	if held != was_held:
		var edge := EDGE_PRESS if held else EDGE_RELEASE
		_virtual_edges[action] = int(_virtual_edges.get(action, 0)) | edge


## 一次性请求：在下次采集同时提交 press + release，不改变任何持有状态。
## 同一帧同一动作的多个请求与后端位掩码一样合并。
func pulse_virtual_action(source: int, action: String) -> void:
	if _accepts_input() and _action_names.has(action):
		_virtual_pulses[action] = source


## 只接收后端已注册的非核心动作；不改动 InputMap 的物理绑定。
func set_mod_action_modes(modes: Dictionary) -> void:
	_mod_action_modes.clear()
	for name in modes:
		if not (name is String or name is StringName):
			continue
		var action := String(name)
		if not _action_names.has(action) or DEFAULT_BINDING_BY_ACTION.has(action):
			continue
		var mode: Variant = modes[name]
		if mode in ["hold", "toggle", "button", "pulse"]:
			_mod_action_modes[action] = mode


## 非暂停的 UI（例如 mod 抽屉）只屏蔽物理输入，仍提交虚拟输入。
func set_physical_input_blocked(blocked: bool) -> void:
	if _physical_blocked == blocked:
		return
	_physical_blocked = blocked
	_mouse_look_accum = Vector2.ZERO
	_wait_for_physical_release()


func set_gameplay_input_enabled(enabled: bool) -> void:
	if _gameplay_enabled != enabled:
		_gameplay_enabled = enabled
		discard_gameplay_input()


func set_gameplay_input_focused(focused: bool) -> void:
	if _focused != focused:
		_focused = focused
		discard_gameplay_input()


## 同步作废尚未提交的输入；菜单进出、失焦和后端停止不会重放点按。
func discard_gameplay_input() -> void:
	_virtual_owners.clear()
	_virtual_edges.clear()
	_virtual_pulses.clear()
	_last_physical_held.clear()
	_last_virtual_held.clear()
	_held.clear()
	_pressed.clear()
	_released.clear()
	_mouse_look_accum = Vector2.ZERO
	_virtual_look_accum = Vector2.ZERO
	move = Vector2.ZERO
	look_delta = Vector2.ZERO
	_wait_for_physical_release()


func _accepts_input() -> bool:
	return _manager != null and _gameplay_enabled and _focused and UiState.accepts_gameplay_input()


func _wait_for_physical_release() -> void:
	_physical_wait_release.clear()
	_physical_edges.clear()
	_last_physical_raw_held.clear()
	_last_native_edge_frame = Engine.get_process_frames()
	for action in _action_names:
		if Input.is_action_pressed(action):
			_physical_wait_release[action] = true


## Godot has updated InputMap before _input. Observe each event so an up + down
## between samples can re-arm the action without replaying events from behind a gate.
func on_physical_input(event: InputEvent) -> void:
	if _physical_blocked or not _accepts_input() or event.is_echo():
		return
	if not (event is InputEventKey or event is InputEventMouseButton or event is InputEventJoypadButton
			or event is InputEventJoypadMotion or event is InputEventAction):
		return
	for action in _action_names:
		if _physical_wait_release.has(action):
			# Only the last binding's release returns the whole action to neutral.
			if not Input.is_action_pressed(action):
				_physical_wait_release.erase(action)
			continue
		var edges := 0
		if Input.is_action_just_pressed_by_event(action, event):
			edges |= EDGE_PRESS
		if Input.is_action_just_released_by_event(action, event):
			edges |= EDGE_RELEASE
		if edges != 0:
			_physical_edges[action] = int(_physical_edges.get(action, 0)) | edges


## 由 BevyClient 在 _input 中转发。
func on_mouse_motion(relative: Vector2) -> void:
	if _accepts_input() and not _physical_blocked:
		_mouse_look_accum += relative


## 触屏视角走相同的后端通道，但不受物理屏蔽影响。
func on_look_delta(delta: Vector2) -> void:
	if _accepts_input():
		_virtual_look_accum += delta


func is_held(action: String) -> bool:
	return _held.has(action)


func just_pressed(action: String) -> bool:
	return _pressed.has(action)


func just_released(action: String) -> bool:
	return _released.has(action)


func action_names() -> PackedStringArray:
	return _action_names


## 一帧只提交一次；后端继续对 held / pressed / released 做权威能力过滤。
func collect_and_submit() -> void:
	if _manager == null or not _gameplay_enabled:
		return
	if not UiState.accepts_gameplay_input():
		discard_gameplay_input()
		return
	if _focused:
		_collect_actions()
		move = _movement_axis()
		look_delta = _mouse_look_accum + _virtual_look_accum
		_mouse_look_accum = Vector2.ZERO
		_virtual_look_accum = Vector2.ZERO
		_virtual_edges.clear()
		_virtual_pulses.clear()
		_physical_edges.clear()
	# 失焦时提交中性状态，避免后端继续使用最后一次移动/持有采样。
	_manager.submit_input_frame(
		PackedStringArray(_held.keys()),
		PackedStringArray(_pressed.keys()),
		PackedStringArray(_released.keys()),
		move,
		look_delta,
		Time.get_ticks_msec(),
		source_id
	)
	for action in _pressed:
		action_pressed.emit(action)
	for action in _released:
		action_released.emit(action)


func _collect_actions() -> void:
	_pressed.clear()
	_released.clear()
	var physical_taps := {}
	var physical := _sample_physical(physical_taps)
	var virtual_held := _action_set(_virtual_owners.keys())
	var previous := _held
	_held = physical.duplicate()
	_held.merge(virtual_held)
	for action in _held:
		if not previous.has(action):
			_pressed[action] = true
	for action in previous:
		if not _held.has(action):
			_released[action] = true
	# A completed tap between samples still counts, unless another source holds it.
	for action in _virtual_edges:
		if _virtual_edges[action] == (EDGE_PRESS | EDGE_RELEASE):
			if not physical.has(action) and not _last_physical_held.has(action):
				_add_tap(action)
	for action in _remap(physical_taps.keys()):
		if not virtual_held.has(action) and not _last_virtual_held.has(action):
			_add_tap(action)
	for action in _virtual_pulses:
		_add_tap(action)
	_last_physical_held = physical
	_last_virtual_held = virtual_held


func _sample_physical(taps: Dictionary) -> Dictionary:
	if _physical_blocked:
		return {}
	var held: Array = []
	var raw_held := {}
	var process_frame := Engine.get_process_frames()
	var read_native := process_frame != _last_native_edge_frame
	_last_native_edge_frame = process_frame
	for action in _action_names:
		var down := Input.is_action_pressed(action)
		if _physical_wait_release.has(action):
			if not down:
				_physical_wait_release.erase(action)
			continue
		if down:
			raw_held[action] = true
		var edges := int(_physical_edges.get(action, 0))
		var tapped := (edges & EDGE_PRESS) != 0 and (not down or (edges & EDGE_RELEASE) != 0)
		# Preserve sampling for callers that set Input directly without a routed event.
		if edges == 0 and read_native:
			tapped = Input.is_action_just_pressed(action) and (not down or Input.is_action_just_released(action))
		var mode: String = _mod_action_modes.get(action, "hold")
		if mode != "hold":
			if tapped or (down and not _last_physical_raw_held.has(action)):
				_add_tap(action)
		else:
			if down:
				held.append(action)
			if tapped:
				taps[action] = true
	_last_physical_raw_held = raw_held
	return _action_set(_remap(held))


func _action_set(actions: Array) -> Dictionary:
	var out := {}
	for action in actions:
		out[action] = true
	return out


func _add_tap(action: String) -> void:
	_pressed[action] = true
	_released[action] = true


func _movement_axis() -> Vector2:
	# 和 Input.get_vector(..., 0.0) 一样用原始值并将对角线限制到单位圆。
	return Vector2(
		_movement_strength("move_right") - _movement_strength("move_left"),
		_movement_strength("move_forward") - _movement_strength("move_back")
	).limit_length()


func _movement_strength(action: String) -> float:
	var strength := 0.0
	if not _physical_blocked and not _physical_wait_release.has(action) and InputMap.has_action(action):
		strength = Input.get_action_raw_strength(action)
	var owners: Dictionary = _virtual_owners.get(action, {})
	for amount: float in owners.values():
		strength = maxf(strength, amount)
	return strength


## 按当前布局 / 通道状态 / 交互目标重映射动作名；context 为空时原样返回。
func _remap(actions: Array) -> Array:
	if _input_context == null or not is_instance_valid(_input_context):
		return actions
	var layout: int = int(INPUT_BINDINGS.ui_layout())
	var channels: Array = []
	var states: Dictionary = {}
	var target_kind := 0
	if _input_context.has_method("channels"):
		channels = _input_context.channels()
	if _input_context.has_method("channel_states"):
		states = _input_context.channel_states()
	if _input_context.has_method("interaction_target"):
		target_kind = int(_input_context.interaction_target())
	return INPUT_BINDINGS.remap_actions(actions, layout, channels, states, target_kind)


## 用 game-core 的动作表注册 / 校验 InputMap（已存在的动作不覆盖，尊重改键）。
func _register_actions() -> void:
	var table: Array = _manager.get_action_table()
	_action_names.clear()
	for row in table:
		var action_name: String = row["name"]
		_action_names.append(action_name)
		if InputMap.has_action(action_name):
			continue
		InputMap.add_action(action_name)
		var binding: String = String(DEFAULT_BINDING_BY_ACTION.get(action_name, ""))
		if binding.is_empty():
			push_warning(
				"[BevyInput] 动作「%s」没有默认绑定，请在 Project Settings → Input Map 里手动绑定"
				% action_name
			)
			continue
		var event: InputEvent = _make_event(binding)
		if event == null:
			push_warning("[BevyInput] 未知绑定令牌「%s」（动作 %s）" % [binding, action_name])
			continue
		InputMap.action_add_event(action_name, event)


## 后端启动后补拉一次动作表：`setup()` 跑在 Bevy 启动之前，那时只有核心表；
## mod 动作要等 App 装配完成、全局表发布后才可见。幂等：已存在的动作不覆盖。
func refresh_actions() -> void:
	if _manager == null:
		return
	_register_actions()


func _make_event(binding: String) -> InputEvent:
	if KEY_BY_BINDING.has(binding):
		var key := InputEventKey.new()
		key.physical_keycode = KEY_BY_BINDING[binding]
		return key
	if MOUSE_BY_BINDING.has(binding):
		var button := InputEventMouseButton.new()
		button.button_index = MOUSE_BY_BINDING[binding]
		return button
	return null
