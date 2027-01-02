extends SceneTree
## 真实玩法场景：Bevy 下发动作能力，视口触摸驱动暂停 / 恢复并等待后端确认。

const Client := preload("res://bevy_client/bevy_client.gd")
const TouchJoystick := preload("res://ui/touch/touch_joystick.gd")
const STARTUP_TIMEOUT_MS := 30000
const INPUT_TIMEOUT_MS := 5000
const STICK_FINGER := 1
const MENU_FINGER := 2

var _lifecycle: Array[String] = []
var _backend_failure := ""
var _checks := 0
var _failures := 0


func _initialize() -> void:
	_run.call_deferred()


func _run() -> void:
	UiState.reset()
	root.size = Vector2i(1280, 720)
	Engine.max_fps = 60
	var packed := load("res://test/gameplay_test.tscn") as PackedScene
	if _check(packed != null, "load the gameplay scene"):
		var scene := packed.instantiate()
		scene.set("load_persisted_ui_settings", false)
		var manager := scene.get_node_or_null("BevyAppManager")
		if _check(manager != null and manager.has_signal("bev_started"), "load the native Bevy manager"):
			_connect_lifecycle(manager)
			root.add_child(scene)
			await _exercise(scene)
		# Removing the gameplay scene also shuts down the native runner.
		scene.free()
	print("[ui_gameplay_probe] checks=%d failures=%d" % [_checks, _failures])
	quit(0 if _failures == 0 else 1)


func _connect_lifecycle(manager: Node) -> void:
	manager.connect("bev_started", func(_session: int) -> void: _lifecycle.append("started"))
	manager.connect("bev_paused", func(_session: int) -> void: _lifecycle.append("paused"))
	manager.connect("bev_resumed", func(_session: int) -> void: _lifecycle.append("resumed"))
	manager.connect("bev_error", func(code: String, message: String, _session: int) -> void:
		_backend_failure = "%s: %s" % [code, message])
	manager.connect("bev_stopped", func(code: int, _session: int) -> void:
		_backend_failure = "backend stopped (exit code %d)" % code if _backend_failure.is_empty() else _backend_failure)


func _exercise(scene: Node) -> void:
	var ui := scene.get_node_or_null("UiRoot") as UiRoot
	var client := scene.get_node_or_null("BevyClient") as Client
	var camera := scene.get_node_or_null("Camera3D") as CameraRig
	if not _check(ui != null and client != null and ui.client == client and camera != null
			and ui.action_host != null and ui.touch_controls != null and ui.pause_menu != null,
			"mount UiRoot with the real client, action host, touch controls, pause menu and camera"):
		return
	var context := client.input_context
	var ready := func() -> bool:
		return "started" in _lifecycle and context.controlled_entity() != null and context.has_look()
	if not _check(await _wait_for(ready, STARTUP_TIMEOUT_MS), "Bevy starts and publishes local player input capabilities"):
		return

	ui._set_scheme(UiState.Scheme.TOUCH)
	for frame in 3:
		await process_frame # Deferred HUD layout after switching schemes.
	_check_action_table(ui.action_host)
	await _exercise_pause(ui, client, camera)
	_check(_backend_failure.is_empty(), "the backend did not stop or report an error during gameplay")


func _check_action_table(host: ActionButtonHost) -> void:
	var channel_keys: Array[String] = []
	for row: Dictionary in host.channel_table():
		channel_keys.append(String(row.get("key", "")))
	var actions: Array[String] = []
	for button: ActionButton in host.buttons():
		if button.is_visible_in_tree() and button.available():
			actions.append(button.action_name())
	actions.sort()
	_check("attack" in channel_keys and "break_block" in channel_keys and "place_block" in channel_keys
			and "tool" not in channel_keys, "real input channels: %s" % str(channel_keys))
	_check(actions == ["attack", "jump", "place_block"], "usable touch actions: %s" % str(actions))


func _exercise_pause(ui: UiRoot, client: Client, camera: CameraRig) -> void:
	var pause := ui.registry.get_widget(&"pause_button") as Control
	var stick := ui.touch_controls.joystick() as TouchJoystick
	if not _check(_can_touch(pause) and _can_touch(stick), "Pause and the fixed joystick are reachable"):
		return
	var stick_start := _point(stick, Vector2(0.5, 0.5))
	var stick_end := _point(stick, Vector2(0.65, 0.5))
	var moving := func() -> bool: return client.input.move.x > 0.1
	_touch(STICK_FINGER, stick_start, true)
	_drag_stick(stick_start, stick_end)
	if not _check(await _wait_for(moving, INPUT_TIMEOUT_MS), "a viewport joystick touch reaches BevyInput"):
		return

	_tap(pause)
	if not _check(await _wait_for(func() -> bool: return "paused" in _lifecycle, INPUT_TIMEOUT_MS),
			"tapping HUD Pause receives bev_paused"):
		return
	_check(UiState.is_menu_open() and UiState.backend_paused and ui.pause_menu.is_visible_in_tree()
			and not ui.touch_controls.is_visible_in_tree() and camera._ui_blocked,
			"paused menu hides gameplay controls and blocks mouse capture")
	_check(not stick.is_active() and client.input.move.is_zero_approx(),
			"opening Pause clears the joystick while its finger is still down")

	var resume := ui.pause_menu.get_node_or_null("%ResumeButton") as Button
	var resume_ready := func() -> bool: return _can_touch(resume) and not resume.disabled
	if not _check(await _wait_for(resume_ready, INPUT_TIMEOUT_MS), "Resume can be touched in the pause menu"):
		return
	_tap(resume)
	if not _check(await _wait_for(func() -> bool: return "resumed" in _lifecycle, INPUT_TIMEOUT_MS),
			"tapping Resume receives bev_resumed"):
		return
	_check(_lifecycle == ["started", "paused", "resumed"], "one ordered backend lifecycle transition per tap")
	_check(not UiState.is_menu_open() and not UiState.backend_paused and not ui.pause_menu.is_visible_in_tree()
			and ui.touch_controls.is_visible_in_tree() and camera._ui_blocked,
			"resumed touch play restores its HUD without capturing the mouse")

	await _check_stick_after_resume(client, stick, stick_start, stick_end, moving)
	await _exercise_keyboard_pause(ui, client, camera)


func _exercise_keyboard_pause(ui: UiRoot, client: Client, camera: CameraRig) -> void:
	ui._set_scheme(UiState.Scheme.KBM)
	_check(not camera._ui_blocked and client.look_requires_mouse_capture and not ui.touch_controls.is_visible_in_tree(),
			"returning to keyboard/mouse restores the camera capture policy")
	_tap_escape()
	if not _check(await _wait_for(func() -> bool: return _lifecycle.count("paused") >= 2, INPUT_TIMEOUT_MS),
			"Esc pauses the desktop scene through Bevy"):
		return
	_check(UiState.is_menu_open() and ui.pause_menu.is_visible_in_tree() and camera._ui_blocked
			and not client.look_requires_mouse_capture, "desktop Pause releases camera capture")
	_tap_escape()
	if not _check(await _wait_for(func() -> bool: return _lifecycle.count("resumed") >= 2, INPUT_TIMEOUT_MS),
			"Esc resumes the desktop scene through Bevy"):
		return
	_check(not UiState.is_menu_open() and not ui.pause_menu.is_visible_in_tree() and not camera._ui_blocked
			and client.look_requires_mouse_capture, "desktop Resume restores camera capture")
	_check(_lifecycle == ["started", "paused", "resumed", "paused", "resumed"],
			"touch and keyboard each send exactly one pause and resume in order")


func _tap_escape() -> void:
	for down: bool in [true, false]:
		var event := InputEventKey.new()
		event.keycode = KEY_ESCAPE
		event.physical_keycode = KEY_ESCAPE
		event.pressed = down
		root.push_input(event, true)


func _check_stick_after_resume(client: Client, stick: TouchJoystick, start: Vector2, end: Vector2, moving: Callable) -> void:
	# A stale contact must not react even to a drag farther from the neutral point.
	_drag_stick(end, end + (end - start) * 0.25)
	await process_frame
	await process_frame
	_check(not stick.is_active() and client.input.move.is_zero_approx(), "Resume does not replay the old joystick contact")
	_touch(STICK_FINGER, start, false)
	_touch(STICK_FINGER, start, true)
	_drag_stick(start, end)
	_check(await _wait_for(moving, INPUT_TIMEOUT_MS), "a new joystick touch works after resume")
	_touch(STICK_FINGER, end, false)


func _wait_for(condition: Callable, timeout_ms: int) -> bool:
	var deadline := Time.get_ticks_msec() + timeout_ms
	while _backend_failure.is_empty():
		if condition.call():
			return true
		if Time.get_ticks_msec() >= deadline:
			break
		await process_frame
	return false


func _can_touch(control: Control) -> bool:
	return control != null and control.is_visible_in_tree() and control.size.x > 0.0 and control.size.y > 0.0 \
		and root.get_visible_rect().has_point(_point(control, Vector2(0.5, 0.5)))


func _point(control: Control, fraction: Vector2) -> Vector2:
	return control.get_global_transform_with_canvas() * (control.size * fraction)


func _tap(control: Control) -> void:
	var position := _point(control, Vector2(0.5, 0.5))
	_touch(MENU_FINGER, position, true)
	_touch(MENU_FINGER, position, false)


func _touch(index: int, position: Vector2, pressed: bool) -> void:
	var event := InputEventScreenTouch.new()
	event.index = index
	event.position = position
	event.pressed = pressed
	root.push_input(event, true)


func _drag_stick(from: Vector2, to: Vector2) -> void:
	var event := InputEventScreenDrag.new()
	event.index = STICK_FINGER
	event.position = to
	event.relative = to - from
	root.push_input(event, true)


func _check(condition: bool, message: String) -> bool:
	_checks += 1
	if not condition:
		_failures += 1
		printerr("[ui_gameplay_probe] FAIL %s (backend lifecycle=%s; error=%s)" % [message, _lifecycle, _backend_failure])
	return condition
