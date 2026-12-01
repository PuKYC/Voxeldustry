extends SceneTree
## 真实 HUD 和触屏；替换世界注册表及输入提交边界。

const TOGGLE := "demo_jetpack_toggle"
const HOLD := "demo_jetpack_hold"
const TAP := "demo_jetpack_tap"
const MOVE := "move_right"
const MOVE_BIT := 3
const MASK := (1 << 48) | (1 << 49) | (1 << 52) | (1 << MOVE_BIT)
const STICK_FINGER := 61
const LOOK_FINGER := 62
const PIN_FINGER := 63

var _checks := 0
var _failures := 0


func _initialize() -> void:
	_run.call_deferred()


func _run() -> void:
	UiState.reset()
	root.size = Vector2i(1280, 720)
	var client := StubClient.new()
	client.publish(_snapshot())
	var catalog := ModUiCatalog.resolve(client.mod_ui_snapshot())
	_check(catalog.status.size() == 1, "foreign/private/invalid fields rejected")
	_check(catalog.actions.size() == 3, "only registered owned actions with valid modes")
	_check(ModUiCatalog.resolve({"packages": [{"id": "bad", "descriptor": "{oops"}]}).actions.is_empty(), "bad JSON ignored")
	root.add_child(client)
	var ui := preload("res://ui/ui_root.tscn").instantiate() as UiRoot
	ui.load_persisted_settings = false
	root.add_child(ui)
	ui._set_scheme(UiState.Scheme.TOUCH)
	var entity := EntityData.new()
	entity.set_component(BevyEnums.Payload.INPUTCAPS, {"local": true, "present": MASK, "available": MASK, "look": true})
	client.update_caps(entity)
	await _check_aim(ui)
	await _check_desktop_controls(client, ui)
	ui._set_scheme(UiState.Scheme.TOUCH)
	await _check_actions(client, ui, entity)
	await _check_narrow_drawer(client, ui)
	await _check_pause_fallback(client, ui)
	ui.free()
	client.free()
	print("[mod_ui_test] checks=%d failures=%d" % [_checks, _failures])
	quit(0 if _failures == 0 else 1)


func _check_aim(ui: UiRoot) -> void:
	var safe: MarginContainer = ui.get("_safe")
	safe.add_theme_constant_override("margin_left", 120)
	safe.add_theme_constant_override("margin_right", 40)
	await process_frame
	await process_frame
	var aim := ui.registry.get_widget(&"crosshair")
	_check(aim != null and aim.is_visible_in_tree() and
		(aim.get_global_rect().get_center() - root.get_visible_rect().get_center()).length() <= 1.0,
		"asymmetric HUD safe insets do not move the crosshair")


func _check_desktop_controls(client: StubClient, ui: UiRoot) -> void:
	ui._set_scheme(UiState.Scheme.KBM)
	_key(KEY_F4, true)
	_key(KEY_F4, false)
	if not ui.mod_ui.is_open():
		_check(false, "F4 opens the same Mod drawer on desktop")
		return
	await process_frame
	var rows: Dictionary = ui.mod_ui.drawer.get("_controls")
	if not rows.has("jetpack/" + TAP) or not rows.has("jetpack/" + HOLD):
		_check(false, "drawer provides default button and hold rows")
		return
	var tap: ActionButton = rows["jetpack/" + TAP].button
	tap.grab_focus()
	_key(KEY_ENTER, true)
	client.input.collect_and_submit()
	_check(TAP in client.sink.pressed and TAP in client.sink.released and TAP not in client.sink.held,
		"focused keyboard activation of default button is a single pulse")
	_key(KEY_ENTER, false)
	client.input.collect_and_submit()
	_check(TAP not in client.sink.pressed and TAP not in client.sink.released, "keyboard button does not retrigger on release")
	ui._set_scheme(UiState.Scheme.GAMEPAD)
	var hold: ActionButton = rows["jetpack/" + HOLD].button
	hold.grab_focus()
	_pad(JOY_BUTTON_A, true)
	client.input.collect_and_submit()
	_check(HOLD in client.sink.held and HOLD in client.sink.pressed, "gamepad confirm holds the focused action")
	_pad(JOY_BUTTON_A, false)
	client.input.collect_and_submit()
	_check(HOLD not in client.sink.held and HOLD in client.sink.released, "gamepad confirm releases the hold")
	_pad(JOY_BUTTON_Y, true)
	_pad(JOY_BUTTON_Y, false)
	_check(not ui.mod_ui.is_open(), "gamepad shortcut closes the drawer")
	_pad(JOY_BUTTON_Y, true)
	_pad(JOY_BUTTON_Y, false)
	_check(ui.mod_ui.is_open(), "gamepad shortcut opens the drawer")
	_pad(JOY_BUTTON_B, true)
	_pad(JOY_BUTTON_B, false)
	_check(not ui.mod_ui.is_open(), "gamepad cancel routes Back to the drawer")


func _key(code: Key, down: bool) -> void:
	var event := InputEventKey.new()
	event.keycode = code
	event.pressed = down
	root.push_input(event, true)


func _pad(index: JoyButton, down: bool) -> void:
	var event := InputEventJoypadButton.new()
	event.button_index = index
	event.pressed = down
	root.push_input(event, true)


func _check_actions(client: StubClient, ui: UiRoot, entity: EntityData) -> void:
	var host := ui.mod_ui
	_check(host != null and ui.registry.get_widget(&"mod_ui_badge") != null, "late HUD reads active snapshot")
	if host == null or not host.open():
		_check(false, "Mod drawer opens")
		return
	_check(not UiState.is_menu_open() and not ui.touch_controls.visible, "drawer hides gameplay touch but does not pause")
	_set_payload(entity, 0, false)
	await process_frame
	await process_frame
	var rows: Dictionary = host.drawer.get("_controls")
	if not rows.has("jetpack/" + TOGGLE) or not rows.has("jetpack/" + HOLD):
		_check(false, "drawer exposes both actions")
		return
	var toggle: Dictionary = rows["jetpack/" + TOGGLE]
	var hold: Dictionary = rows["jetpack/" + HOLD]
	var meters: Array = host.drawer.get("_meters")
	_check("0 / 100" in meters[0].label.text and "Off" in toggle.label.text, "zero and false are actual payloads")
	_touch(toggle.button, 41, true)
	_touch(toggle.button, 41, false)
	client.input.collect_and_submit()
	_check(TOGGLE in client.sink.pressed and TOGGLE in client.sink.released and TOGGLE not in client.sink.held,
		"touch Toggle submits one pulse while drawer blocks physical input")
	client.input.collect_and_submit()
	_check(TOGGLE not in client.sink.pressed and not toggle.button.is_active(), "no repeat or optimistic on-state")
	_set_payload(entity, 75, true)
	await process_frame
	await process_frame
	_check("75 / 100" in meters[0].label.text and toggle.button.is_active(), "synchronized payload determines on-state")
	await _check_cleanup(client, ui, toggle, hold, entity)


func _check_cleanup(client: StubClient, ui: UiRoot, toggle: Dictionary, hold: Dictionary, entity: EntityData) -> void:
	entity.clear_component(BevyEnums.Payload.CUSTOM)
	await process_frame
	await process_frame
	_check(not toggle.button.is_active() and "On" not in toggle.label.text, "missing payload clears on-state")
	_touch(hold.pin, 43, true)
	_touch(hold.pin, 43, false)
	var hold_point := _center(hold.button)
	_screen_touch(42, hold_point, true)
	client.input.collect_and_submit()
	_check(HOLD in client.sink.held, "Hold submits held action")
	ui._handle_menu_back()
	client.input.collect_and_submit()
	_check(HOLD in client.sink.released and not ui.mod_ui.is_open(), "Back closes drawer and releases hold")
	_screen_touch(42, hold_point, false)
	await process_frame
	await process_frame
	var pin := ui.action_host.cluster().button_for("mod:pinned")
	if _check(pin != null and pin.is_visible_in_tree() and pin.available() and pin.action_name() == HOLD,
			"player pins a usable Hold into the touch HUD"):
		_check_multitouch(client, ui, pin)
		_unload_with_pin_down(client, pin)
	else:
		client.publish({})
	await process_frame
	await process_frame
	_check(not ui.mod_ui.open() and ui.registry.get_widget(&"mod_ui_badge") == null, "stop removes drawer entry")
	_check(not ui.action_host.cluster().slot_rects().has("mod:pinned"), "stop removes the pin")


func _check_multitouch(client: StubClient, ui: UiRoot, pin: ActionButton) -> void:
	var stick: Control = ui.touch_controls.joystick()
	var look_area: Control = ui.touch_controls.look_area()
	var stick_start := _center(stick)
	var stick_end := stick.get_global_transform_with_canvas() * (stick.size * Vector2(0.65, 0.5))
	# Stay above the action tray and below the top HUD so this contact starts in LookArea.
	var look_start := look_area.get_global_transform_with_canvas() * (look_area.size * Vector2(0.5, 0.3))
	var look_step := Vector2(18, -9)
	var sink := client.sink
	_screen_touch(PIN_FINGER, _center(pin), true)
	_screen_touch(STICK_FINGER, stick_start, true)
	_screen_touch(LOOK_FINGER, look_start, true)
	_screen_drag(STICK_FINGER, stick_start, stick_end)
	_screen_drag(LOOK_FINGER, look_start, look_start + look_step)
	client.input.collect_and_submit()
	var movement := sink.move
	var look := sink.look
	_check(HOLD in sink.held and HOLD in sink.pressed and HOLD not in sink.released,
		"third contact presses and holds the pinned action")
	_check(MOVE in sink.held and MOVE in sink.pressed and movement.x > 0.1 and movement.x < 0.9,
		"stick provides analog movement while the pin is held (move=%s, pressed=%s, held=%s)"
		% [movement, sink.pressed, sink.held])
	_check(look.x > 0.0 and look.y < 0.0, "look drag is delivered while moving and holding")

	# Terminate the pin over another control: Godot routes it to the original owner by index.
	_screen_touch(PIN_FINGER, look_start + look_step, false, true)
	_screen_drag(LOOK_FINGER, look_start + look_step, look_start + look_step * 2.0)
	client.input.collect_and_submit()
	_check(HOLD not in sink.held and HOLD not in sink.pressed and HOLD in sink.released,
		"cancel over LookArea releases the captured pin")
	_check(MOVE in sink.held and MOVE not in sink.released and sink.move.is_equal_approx(movement)
		and sink.look.is_equal_approx(look), "canceling the pin leaves movement and fresh look intact")

	_screen_touch(LOOK_FINGER, look_start + look_step * 2.0, false, true)
	_screen_drag(LOOK_FINGER, look_start, look_start + look_step)
	client.input.collect_and_submit()
	_check(sink.look.is_zero_approx() and sink.move.is_equal_approx(movement),
		"canceling the look finger ignores its orphan drag without stopping the stick")
	_check(HOLD not in sink.held and HOLD not in sink.pressed and HOLD not in sink.released,
		"pin cancel generates only one release frame")

	_screen_touch(STICK_FINGER, stick_end, false, true)
	_screen_drag(STICK_FINGER, stick_start, stick_end)
	client.input.collect_and_submit()
	_check(sink.move.is_zero_approx() and MOVE not in sink.held and MOVE not in sink.pressed
		and MOVE in sink.released, "stick cancel returns movement to neutral even after a stray drag")


func _unload_with_pin_down(client: StubClient, pin: ActionButton) -> void:
	var point := _center(pin)
	_screen_touch(PIN_FINGER, point, true)
	client.input.collect_and_submit()
	var sink := client.sink
	_check(HOLD in sink.pressed and HOLD in sink.held and MOVE not in sink.released,
		"canceled pin index can be reused and stick release is not repeated")
	client.publish({})
	client.input.collect_and_submit()
	_check(HOLD in sink.released and HOLD not in sink.held, "unloading the snapshot releases a live pin")
	_screen_touch(PIN_FINGER, point, false)
	client.input.collect_and_submit()
	_check(HOLD not in sink.held and HOLD not in sink.pressed and HOLD not in sink.released,
		"late finger-up after unloading neither repeats release nor replays the Mod action")


func _check_narrow_drawer(client: StubClient, ui: UiRoot) -> void:
	root.size = Vector2i(640, 280)
	ui.debug_force_mobile = true
	ui.set_ui_scale(1.3)
	client.publish(_large_snapshot())
	await process_frame
	await process_frame
	UiState.safe_insets = Vector4(72, 14, 18, 26)
	ui.mod_ui.refresh_insets()
	await process_frame
	var badge := ui.registry.get_widget(&"mod_ui_badge")
	var pause := ui.registry.get_widget(&"pause_button")
	if badge == null or pause == null:
		_check(false, "narrow touch HUD contains Mods and Pause")
		return
	_check(not badge.get_global_rect().intersects(pause.get_global_rect()) and pause.is_visible_in_tree(),
		"extra Mods do not overlap the core Pause control")
	var open_button: Button = badge.get("_open")
	_touch(open_button, 51, true)
	_touch(open_button, 51, false)
	var drawer := ui.mod_ui.drawer
	if not ui.mod_ui.is_open():
		_check(false, "Mods entry opens via direct screen touch at 640×280 and 130%")
		return
	await process_frame
	await process_frame
	var close_button: Button = drawer.get("_close")
	var scroll: TouchScrollContainer = drawer.get("_scroll")
	var safe_frame := root.get_visible_rect()
	safe_frame.position += Vector2(72, 14)
	safe_frame.size -= Vector2(90, 40)
	_check(safe_frame.encloses(close_button.get_global_rect()) and scroll.get_v_scroll_bar().visible,
		"Back is inside asymmetric safe area outside the overflow scroller")
	var region := scroll.get_global_rect()
	var start := region.position + Vector2(region.size.x * 0.48, region.size.y * 0.78)
	_swipe(52, start, start - Vector2(0, region.size.y * 0.60))
	_check(scroll.scroll_vertical > 0, "direct screen drag scrolls the overflow, without mouse emulation")
	await _check_pin_scroll(drawer, scroll)
	_touch(close_button, 54, true)
	_touch(close_button, 54, false)
	_check(not ui.mod_ui.is_open(), "fixed Back is still touch-reachable after scrolling")


func _check_pause_fallback(client: StubClient, ui: UiRoot) -> void:
	var safe: MarginContainer = ui.get("_safe")
	safe.add_theme_constant_override("margin_left", 280)
	await process_frame
	await process_frame
	await process_frame
	var badge := ui.registry.get_widget(&"mod_ui_badge")
	_check(badge != null and not badge.visible, "very narrow HUD hides the Mods badge before obscuring core controls")
	var pause := ui.registry.get_widget(&"pause_button")
	_touch(pause, 55, true)
	_touch(pause, 55, false)
	await process_frame
	await process_frame
	var mods := ui.pause_menu.get_node("%ModsButton") as Button
	_check(mods.is_visible_in_tree(), "pause menu supplies a touch fallback when the badge cannot fit")
	var scroll := ui.pause_menu.get_node("%PageScroll") as TouchScrollContainer
	scroll.ensure_control_visible(mods)
	await process_frame
	_touch(mods, 56, true)
	_touch(mods, 56, false)
	_check(ui.mod_ui.is_open() and not UiState.is_menu_open(), "pause fallback resumes before running the Mod drawer")
	client.publish({})
	_check(not ui.mod_ui.is_open() and not mods.visible, "unload removes the pause fallback as well")


func _check_pin_scroll(drawer: ModUiDrawer, scroll: TouchScrollContainer) -> void:
	scroll.scroll_vertical = int(scroll.get_v_scroll_bar().max_value)
	await process_frame
	var rows: Dictionary = drawer.get("_controls")
	var pin: Button = rows["jetpack/" + HOLD].pin
	var from := pin.get_global_rect().get_center()
	var previous := scroll.scroll_vertical
	_swipe(53, from, from + Vector2(0, 55))
	_check(scroll.scroll_vertical < previous and pin.text == "Pin",
		"drag starting on Pin scrolls and cancels the button press")


func _large_snapshot() -> Dictionary:
	var snapshot := _snapshot()
	var status: Array = []
	for number in 8:
		status.append({"label": "Status %d" % number, "group": "stats", "field": "count", "max": 100})
	snapshot.packages.append({"id": "extra", "descriptor": JSON.stringify({"version": 1, "status": status})})
	snapshot.payloads.append({"mod_id": "extra", "sub_kind": 10, "name": "stats", "fields": [
		{"name": "count", "key": 1, "vis": 0}]})
	return snapshot


func _touch(button: Control, index: int, down: bool) -> void:
	_screen_touch(index, _center(button), down)


func _center(control: Control) -> Vector2:
	return control.get_global_transform_with_canvas() * (control.size * 0.5)


func _screen_touch(index: int, point: Vector2, down: bool, canceled := false) -> void:
	var event := InputEventScreenTouch.new()
	event.index = index
	event.pressed = down
	event.canceled = canceled
	event.position = point
	root.push_input(event, true)


func _screen_drag(index: int, start: Vector2, end: Vector2) -> void:
	var drag := InputEventScreenDrag.new()
	drag.index = index
	drag.position = end
	drag.relative = end - start
	root.push_input(drag, true)


func _swipe(index: int, start: Vector2, end: Vector2) -> void:
	_screen_touch(index, start, true)
	_screen_drag(index, start, end)
	_screen_touch(index, end, false)


func _set_payload(entity: EntityData, fuel: int, enabled: bool) -> void:
	entity.set_component(BevyEnums.Payload.CUSTOM, {"groups": [{"sub_kind": 5, "fields": [
		{"key": 1, "value": fuel}, {"key": 2, "value": enabled}]}]})


func _snapshot() -> Dictionary:
	var descriptor := JSON.stringify({"version": 1, "status": [
		{"label": "Fuel", "group": "stats", "field": "fuel", "max": 100},
		{"label": "X", "group": "other", "field": "fuel", "max": 100},
		{"label": "X", "group": "stats", "field": "secret", "max": 100}],
		"actions": [{"action": TOGGLE, "mode": "toggle", "state": {"group": "stats", "field": "enabled"}},
		{"action": TAP}, {"action": HOLD, "mode": "hold"}, {"action": "attack"},
		{"action": "foreign_action"}, {"action": "unknown"}, {"action": "bad_mode", "mode": "axis2d"}]})
	return {"packages": [{"id": "jetpack", "descriptor": descriptor,
		"actions": PackedStringArray([TOGGLE, HOLD, TAP, "attack", "unknown", "bad_mode"])}],
		"actions": StubSink.new().get_action_table(),
		"payloads": [{"mod_id": "jetpack", "sub_kind": 5, "name": "stats", "fields": [
			{"name": "fuel", "key": 1, "vis": 0}, {"name": "enabled", "key": 2, "vis": 0},
			{"name": "secret", "key": 3, "vis": 2}]},
			{"mod_id": "foreign", "sub_kind": 6, "name": "other", "fields": [{"name": "fuel", "key": 1, "vis": 0}]}]}


func _check(value: bool, message: String) -> bool:
	_checks += 1
	if not value:
		_failures += 1
		printerr("[mod_ui_test] FAIL " + message)
	return value


class StubClient extends Node:
	signal mod_ui_changed(snapshot: Dictionary)
	signal input_look_changed(available: bool)
	var input_context := BevyInputContext.new()
	var input := BevyInput.new()
	var sink := StubSink.new()
	var _snapshot: Dictionary
	var _caps_cb: Callable

	func _ready() -> void:
		add_to_group("bevy_client")
		input.setup(sink)
		input_context.bind(self)
		input_context.look_changed.connect(input_look_changed.emit)

	func listen_component(kind: int, receiver: Callable) -> void:
		if kind == BevyEnums.Payload.INPUTCAPS:
			_caps_cb = receiver

	func update_caps(entity: EntityData) -> void:
		_caps_cb.call(entity)

	func publish(snapshot: Dictionary) -> void:
		_snapshot = snapshot
		mod_ui_changed.emit(snapshot)

	func mod_ui_snapshot() -> Dictionary:
		return _snapshot


class StubSink extends RefCounted:
	var held: PackedStringArray
	var pressed: PackedStringArray
	var released: PackedStringArray
	var move: Vector2
	var look: Vector2

	func get_action_table() -> Array:
		return [{"name": TOGGLE, "bit": 48}, {"name": HOLD, "bit": 49}, {"name": TAP, "bit": 52},
			{"name": MOVE, "bit": MOVE_BIT}, {"name": "attack", "bit": 6, "channel": "attack"},
			{"name": "foreign_action", "bit": 50}, {"name": "bad_mode", "bit": 51}]

	func submit_input_frame(h: PackedStringArray, p: PackedStringArray, r: PackedStringArray,
		movement: Vector2, look_delta: Vector2, _ts: int, _source: int) -> void:
		held = h
		pressed = p
		released = r
		move = movement
		look = look_delta
