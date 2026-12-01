extends SceneTree
## Isolated headless regression for BevyInput and the actual floating joystick GUI path.
## godot --headless --path godot-project --script res://test/virtual_gameplay_input_test.gd

const TOUCH_CONTROLS := preload("res://ui/touch/touch_controls.tscn")
const SOURCE_ID := 23
const JOYSTICK_FINGER := 1

class InputRecorder extends RefCounted:
	var last: Dictionary
	var count := 0

	func get_action_table() -> Array:
		var table := []
		for action: String in ["move_forward", "move_back", "move_left", "move_right", "sprint",
				"attack", "break_block", "jump", "interact", "mod_test_button", "mod_test_hold"]:
			table.append({"name": action})
		return table

	func submit_input_frame(held: PackedStringArray, pressed: PackedStringArray,
			released: PackedStringArray, axis: Vector2, look: Vector2, clock: int, source: int) -> void:
		last = {"held": held, "pressed": pressed, "released": released,
			"move": axis, "look": look, "clock": clock, "source": source}
		count += 1


class StubClient extends "res://bevy_client/bevy_client.gd":
	func _ready() -> void:
		# Inherit the real viewport _input route, but drive sampling with the recorder.
		set_process(false)


class RemapContext extends RefCounted:
	var target := InputBindings.TARGET_BLOCK

	func channels() -> Array:
		return [{"key": "break_block", "actions": ["break_block"]}]

	func channel_states() -> Dictionary:
		return {"break_block": [true, true]}

	func interaction_target() -> int:
		return target


var _recorder := InputRecorder.new()
var _input := BevyInput.new()
var _checks := 0
var _failures := 0


func _initialize() -> void:
	_run.call_deferred()


func _run() -> void:
	UiState.reset()
	_bind_action("mod_test_button", KEY_K)
	_bind_action("mod_test_hold", KEY_J)
	_input.setup(_recorder, SOURCE_ID)
	_bind_action("move_forward", KEY_UP)
	var client := StubClient.new()
	client.input = _input
	client.add_to_group("bevy_client")
	root.add_child(client)
	await _test_floating_joystick()
	_test_virtual_owners()
	_test_pulse()
	_test_physical_context()
	_test_physical_mod_modes()
	_test_physical_rearm_multiple_bindings()
	_test_physical_taps_after_gate()
	await _test_menu()
	_test_focus_and_stop()
	client.queue_free()
	await process_frame
	print("VIRTUAL_GAMEPLAY_INPUT checks=%d failures=%d" % [_checks, _failures])
	quit(1 if _failures else 0)


func _test_floating_joystick() -> void:
	UiState.set_scheme(UiState.Scheme.TOUCH)
	UiState.joystick_mode = UiState.JoystickMode.FLOATING
	var touch := TOUCH_CONTROLS.instantiate() as Control
	touch.size = Vector2(640, 360)
	touch.joystick_radius = 56.0
	root.add_child(touch)
	await process_frame
	await process_frame
	var joystick: Control = touch.joystick()
	var edge := Vector2(2, 160)
	var drag_end := edge + Vector2(12, 0)
	_push_touch(edge, true)
	_sample()
	_check(joystick.visible and joystick.is_active() and is_zero_approx(joystick.position.x),
		"edge touch activates and clamps the visual ring in bounds")
	_check(_move() == Vector2.ZERO, "floating press is neutral despite clamped visual center")
	var drag := InputEventScreenDrag.new()
	drag.index = JOYSTICK_FINGER
	drag.position = drag_end
	drag.relative = drag_end - edge
	root.push_input(drag, true)
	_sample()
	_check(_move().x > 0.1 and _move().x < 0.5 and is_zero_approx(_move().y),
		"tiny drag from left edge produces partial right movement")
	_action("move_right", true, true, false, "tiny right drag")
	_action("move_left", false, false, false, "tiny right drag is not left")
	_action("sprint", false, false, false, "tiny right drag does not sprint")
	_check(not Input.is_action_pressed("move_right"), "live joystick does not write global InputMap state")
	_push_touch(drag_end, false)
	_sample()
	_check(_move() == Vector2.ZERO and not joystick.visible, "release hides and centers floating ring")
	_action("move_right", false, false, true, "float release")
	_test_keyboard_overlap(edge)
	touch.queue_free()
	await process_frame
	UiState.reset()


func _test_keyboard_overlap(edge: Vector2) -> void:
	_push_touch(edge, true)
	var up := InputEventScreenDrag.new()
	up.index = JOYSTICK_FINGER
	up.position = edge + Vector2(0, -80)
	up.relative = up.position - edge
	root.push_input(up, true)
	_sample()
	_check(_move() == Vector2(0, 1), "live stick reaches full forward")
	_action("sprint", true, true, false, "full forward triggers sprint")
	_key(KEY_W, true)
	_check(Input.is_physical_key_pressed(KEY_W) and Input.is_action_pressed("move_forward"),
		"Godot receives actual physical W event")
	_sample()
	_action("move_forward", true, false, false, "W adds owner without duplicate press")
	_push_touch(up.position, false)
	_sample()
	_check(Input.is_action_pressed("move_forward") and _move() == Vector2(0, 1),
		"physical W survives joystick release")
	_action("move_forward", true, false, false, "touch release leaves physical owner")
	_action("sprint", false, false, true, "touch-only sprint releases")
	_key(KEY_W, false)
	_sample()
	_check(_move() == Vector2.ZERO, "last forward owner releases movement")
	_action("move_forward", false, false, true, "actual W release")


func _test_virtual_owners() -> void:
	_input.set_virtual_action(11, "move_right", 0.3)
	_input.set_virtual_action(12, "move_right", 0.7)
	_sample()
	_action("move_right", true, true, false, "two owners of same action")
	_check(is_equal_approx(_move().x, 0.7), "same-direction strengths take maximum")
	_input.set_virtual_action(99, "move_right", 0.0)
	_input.set_virtual_action(12, "move_right", 0.0)
	_sample()
	_action("move_right", true, false, false, "releasing one owner leaves the other")
	_check(is_equal_approx(_move().x, 0.3), "remaining owner's exact strength survives")
	_input.set_virtual_action(11, "move_right", 0.0)
	_sample()
	_action("move_right", false, false, true, "last virtual owner releases")
	_check(_move() == Vector2.ZERO, "last virtual strength is removed")


func _test_pulse() -> void:
	_input.pulse_virtual_action(11, "jump")
	_sample()
	_action("jump", false, true, true, "single pulse submits both edges, not held")
	_check(_recorder.last.source == SOURCE_ID and _recorder.last.clock >= 0,
		"wire still uses the Bevy input source ID and a monotonic clock sample")
	_sample()
	_action("jump", false, false, false, "pulse does not repeat next collect in the same render frame")
	_input.set_virtual_action(12, "jump", 1.0)
	_input.set_virtual_action(12, "jump", 0.0)
	_sample()
	_action("jump", false, true, true, "short virtual hold preserves both edges before a sample")
	_sample()
	_action("jump", false, false, false, "short virtual hold does not repeat")


func _test_physical_context() -> void:
	var context := RemapContext.new()
	_input.set_input_context(context)
	_mouse_button(true)
	_input.set_virtual_action(11, "attack", 1.0)
	_sample()
	_action("attack", true, true, false, "virtual attack remains semantic attack on block target")
	_action("break_block", true, true, false, "physical attack alone remaps in CONTEXT")
	_mouse_button(false)
	context.target = InputBindings.TARGET_ENTITY
	_sample()
	_action("attack", true, false, false, "changing target never remaps virtual hold")
	_action("break_block", false, false, true, "physical release pairs with last submitted action")
	_input.set_virtual_action(11, "attack", 0.0)
	_sample()
	_action("attack", false, false, true, "virtual source releases the original semantic ID")
	_input.set_input_context(null)


func _test_physical_mod_modes() -> void:
	_input.set_mod_action_modes({"mod_test_button": "toggle", "mod_test_hold": "hold", "jump": "button"})
	_key(KEY_K, true)
	_key(KEY_J, true)
	_key(KEY_SPACE, true)
	_sample()
	_action("mod_test_button", false, true, true, "physical mod toggle binding uses pulse")
	_action("mod_test_hold", true, true, false, "physical mod hold binding remains held")
	_action("jump", true, true, false, "mod mode cannot override core hold")
	_input.on_mouse_motion(Vector2(8, 7))
	_input.set_physical_input_blocked(true)
	_input.on_mouse_motion(Vector2(6, 5))
	_input.on_look_delta(Vector2(2, 3))
	_input.pulse_virtual_action(11, "mod_test_button")
	_sample()
	_action("mod_test_button", false, true, true, "blocked physical input still accepts virtual mod pulse")
	_action("mod_test_hold", false, false, true, "drawer releases physical mod hold")
	_action("jump", false, false, true, "drawer releases physical core hold")
	_check(_recorder.last.look == Vector2(2, 3), "drawer drops only physical look")
	_input.set_physical_input_blocked(false)
	_sample()
	_action("mod_test_button", false, false, false, "closing drawer does not replay held toggle")
	_action("jump", false, false, false, "closing drawer does not replay held physical jump")
	_key(KEY_K, false)
	_key(KEY_J, false)
	_key(KEY_SPACE, false)
	# Release and fresh down can arrive before the next sample.
	_key(KEY_K, true)
	_key(KEY_SPACE, true)
	_sample()
	_action("mod_test_button", false, true, true, "toggle works after real physical release and re-press")
	_action("jump", true, true, false, "core hold works after real physical release and re-press")
	_key(KEY_K, false)
	_key(KEY_SPACE, false)
	_sample()
	_action("mod_test_button", false, false, false, "mod toggle physical release has no duplicate edges")
	_input.set_mod_action_modes({})


func _test_physical_rearm_multiple_bindings() -> void:
	_key(KEY_W, true)
	_key(KEY_UP, true)
	_input.set_physical_input_blocked(true)
	_input.set_physical_input_blocked(false)
	_key(KEY_W, false)
	_key(KEY_W, true)
	_sample()
	_action("move_forward", false, false, false, "a second binding still down keeps movement latched")
	_check(_move() == Vector2.ZERO, "latched bindings do not contribute movement strength")
	_key(KEY_UP, false)
	_key(KEY_W, false)
	_key(KEY_W, true)
	_sample()
	_action("move_forward", true, true, false, "last binding releases and fresh W re-arms before sampling")
	_check(_move() == Vector2(0.0, 1.0), "the fresh hold also reaches the movement axis")
	_sample()
	_action("move_forward", true, false, false, "new hold has no duplicate edge")
	_key(KEY_W, false)
	_sample()
	_action("move_forward", false, false, true, "re-armed movement releases normally")


func _test_physical_taps_after_gate() -> void:
	_input.set_mod_action_modes({"mod_test_button": "button"})
	_key(KEY_K, true)
	_key(KEY_K, false)
	_input.set_physical_input_blocked(true)
	_key(KEY_K, true)
	_key(KEY_K, false)
	_input.set_physical_input_blocked(false)
	_sample()
	_action("mod_test_button", false, false, false, "discard native taps before and during the gate")
	_key(KEY_K, true)
	_key(KEY_K, false)
	_sample()
	_action("mod_test_button", false, true, true, "a fresh native tap in the same frame still pulses")
	_sample()
	_action("mod_test_button", false, false, false, "fresh native tap does not replay at the next sample")
	_input.set_mod_action_modes({})


func _test_menu() -> void:
	var ui := UiRoot.new()
	ui.enable_touch_controls = false
	ui.enable_pause_menu = false
	ui.load_persisted_settings = false
	root.add_child(ui)
	await process_frame
	_key(KEY_SPACE, true)
	_sample()
	_action("jump", true, true, false, "space holds before pause")
	_input.pulse_virtual_action(11, "jump")
	_input.set_virtual_action(11, "move_left", 1.0)
	_input.on_look_delta(Vector2(2.0, 5.0))
	var before := _recorder.count
	ui.open_pause_menu()
	_input.pulse_virtual_action(11, "jump")
	_input.collect_and_submit()
	_check(_recorder.count == before, "open pause menu suppresses backend submission")
	ui.close_pause_menu()
	_sample()
	_action("jump", false, false, false, "pause open/close in one render frame discards taps")
	_check(_move() == Vector2.ZERO and _recorder.last.look == Vector2.ZERO,
		"pause discards pending movement and look")
	_key(KEY_SPACE, false)
	_key(KEY_SPACE, true)
	_sample()
	_action("jump", true, true, false, "fresh space re-press after pause close counts before sampling")
	_key(KEY_SPACE, false)
	_sample()
	ui.queue_free()
	await process_frame


func _test_focus_and_stop() -> void:
	_input.pulse_virtual_action(11, "interact")
	_input.set_gameplay_input_focused(false)
	_sample()
	_action("interact", false, false, false, "focus loss sends a neutral frame")
	_input.pulse_virtual_action(12, "interact")
	_input.set_gameplay_input_focused(true)
	_sample()
	_action("interact", false, false, false, "no tap while unfocused or replay on focus gain")
	_input.pulse_virtual_action(11, "interact")
	_input.set_gameplay_input_enabled(false)
	var before := _recorder.count
	_input.collect_and_submit()
	_check(_recorder.count == before, "backend stopped: no input submitted")
	_input.set_gameplay_input_enabled(true)
	_sample()
	_action("interact", false, false, false, "backend restart does not replay queued tap")


func _bind_action(action: String, physical_keycode: Key) -> void:
	if not InputMap.has_action(action):
		InputMap.add_action(action)
	var event := InputEventKey.new()
	event.physical_keycode = physical_keycode
	InputMap.action_add_event(action, event)


func _key(physical_keycode: Key, pressed: bool) -> void:
	var event := InputEventKey.new()
	event.physical_keycode = physical_keycode
	event.pressed = pressed
	Input.parse_input_event(event)
	Input.flush_buffered_events()


func _mouse_button(pressed: bool) -> void:
	var event := InputEventMouseButton.new()
	event.button_index = MOUSE_BUTTON_LEFT
	event.pressed = pressed
	Input.parse_input_event(event)
	Input.flush_buffered_events()


func _push_touch(position: Vector2, pressed: bool) -> void:
	var event := InputEventScreenTouch.new()
	event.index = JOYSTICK_FINGER
	event.position = position
	event.pressed = pressed
	root.push_input(event, true)


func _sample() -> void:
	var before := _recorder.count
	_input.collect_and_submit()
	_check(_recorder.count == before + 1, "collect submits exactly one frame")


func _move() -> Vector2:
	return _recorder.last.move


func _action(action: String, held: bool, pressed: bool, released: bool, label: String) -> void:
	var frame := _recorder.last
	_check(frame.held.has(action) == held and frame.pressed.has(action) == pressed
		and frame.released.has(action) == released, "%s: %s (%s)" % [label, action, frame])


func _check(condition: bool, label: String) -> void:
	_checks += 1
	if not condition:
		_failures += 1
		printerr("[virtual_gameplay_input] " + label)
