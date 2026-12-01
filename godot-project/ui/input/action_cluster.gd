class_name ActionCluster
extends HudWidget
## 触屏动作簇：只占一个 HUD 槽，主按钮钉在右下（左手为左下）。
## 核心优先排布；Mod 快捷按钮只占剩余空间。

const WIDGET_ID := &"action_cluster"
const PADDING := 12.0
const BUTTON_GAP := 8.0
const ANCHOR_ROLE := "primary"
const TOUCH_REGION_NAME := &"action_cluster"
## 即使视口很大，也只占一侧拇指区域。
const MAX_FOOTPRINT := Vector2(640.0, 480.0)
## 允许核心在矮屏再占一行，但不盖住同侧 72 单位高的暂停 / Mod 入口。
const TOP_HUD_CLEARANCE := 92.0
const CORE_TWO_ROW_HEIGHT := ActionButton.MIN_SIZE * 2.0 + BUTTON_GAP + PADDING * 2.0
const CORE_SCALES := [1.0, 0.9, 0.8, 0.7, 0.6, 0.5, 0.0]

var _entries: Dictionary[String, Dictionary] = {}
var _order: Array[String] = []
var _buttons: Dictionary[String, ActionButton] = {}
var _rects: Dictionary = {}
var _button_scale := 1.0
var _opacity := 0.75
var _left_handed := false
var _updating := false
var _sink: Object = null
var _last_fit_size := Vector2(-1.0, -1.0)
var _last_core_fit_size := Vector2(-1.0, -1.0)
var _registered_rect := Rect2()
var _registered_left := false


func _init() -> void:
	widget_id = WIDGET_ID
	tray = HudWidget.Tray.BOTTOM
	align = HudWidget.Align.END
	priority = 10
	schemes = UiState.Scheme.TOUCH
	mouse_filter = Control.MOUSE_FILTER_IGNORE


func _ready() -> void:
	visibility_changed.connect(_on_visibility_changed)
	set_notify_transform(true)
	refresh_layout()


## 按 role 创建/复用按钮；已退出预设的核心角色清空并隐藏，Mod 角色删除。
func apply_slots(entries: Array) -> void:
	var previous := _entries
	_entries = {}
	_order.clear()
	for raw in entries:
		if not raw is Dictionary:
			continue
		var entry: Dictionary = raw
		var role := String(entry.get("role", ""))
		if role.is_empty() or _entries.has(role):
			continue
		_entries[role] = entry.duplicate()
		_order.append(role)
		_configure_button(_ensure_button(role), entry)
	for role in _buttons.keys():
		if _entries.has(role):
			continue
		var old_entry: Dictionary = previous.get(role, {})
		_reset_button(role, bool(old_entry.get("optional", false)))
	refresh_layout()


func _configure_button(button: ActionButton, entry: Dictionary) -> void:
	button.set_action(String(entry.get("action", "")))
	button.set_mode(String(entry.get("mode", "button")))
	button.set_label(String(entry.get("label", "")))
	button.set_available(bool(entry.get("available", false)))
	if entry.has("active"):
		button.set_active(bool(entry["active"]))


func _reset_button(role: String, remove: bool) -> void:
	var button := _buttons[role]
	button.set_channel_state(false, false)
	button.set_action("")
	button.set_active(false)
	if remove:
		_buttons.erase(role)
		remove_child(button)
		button.queue_free()


func set_virtual_input(sink: Object) -> void:
	if _sink == sink:
		return
	_sink = sink
	for button in _buttons.values():
		button.set_virtual_input(sink)


## 当前成功排布的按钮（稳定 role 顺序）。
func buttons() -> Array:
	var out: Array = []
	for role in _order:
		if _rects.has(role):
			out.append(_buttons[role])
	return out


## 按 role 取按钮（含隐藏的，测试 / 调试用）。
func button_for(role: String) -> ActionButton:
	return _buttons.get(role) as ActionButton


## role -> Control 的实际 Rect2（仅已排布的按钮，簇本地坐标）。
func slot_rects() -> Dictionary:
	return _rects.duplicate()


func set_button_scale(value: float) -> void:
	_button_scale = maxf(0.05, value)
	refresh_layout()


func button_scale() -> float:
	return _button_scale


func set_opacity(value: float) -> void:
	_opacity = clampf(value, 0.05, 1.0)
	for button in _buttons.values():
		button.set_opacity(_opacity)


func opacity() -> float:
	return _opacity


## 左手模式改落 bottom_begin，水平镜像按钮位置。
func set_left_handed(value: bool) -> void:
	if _left_handed != value:
		_left_handed = value
		align = HudWidget.Align.BEGIN if value else HudWidget.Align.END
		_relocate_in_root()
	refresh_layout()


func left_handed() -> bool:
	return _left_handed


func refresh_settings() -> void:
	_button_scale = InputBindings.ui_button_scale()
	set_opacity(InputBindings.ui_button_opacity())
	set_left_handed(InputBindings.ui_left_handed())


func release_all() -> void:
	for button in _buttons.values():
		button.release()


func refresh_layout() -> void:
	if not is_inside_tree() or _updating:
		return
	_updating = true
	_last_fit_size = _fit_size()
	_last_core_fit_size = _fit_size(true)
	# 计算使用从主按钮的外侧/底部向内/向上的坐标，最后统一镜像和平移。
	var bounds := (_last_fit_size - Vector2.ONE * PADDING * 2.0).floor()
	var core: Array[String] = []
	var optional: Array[String] = []
	for role in _order:
		var entry := _entries[role]
		if bool(entry.get("visible", false)):
			var group := optional if bool(entry.get("optional", false)) else core
			group.append(role)
	if core.has(ANCHOR_ROLE):
		core.erase(ANCHOR_ROLE)
		core.push_front(ANCHOR_ROLE)
	var packed := _pack_core(core, bounds)
	if packed.size() < core.size() and _last_core_fit_size.y > _last_fit_size.y:
		var taller := _pack_core(core, (_last_core_fit_size - Vector2.ONE * PADDING * 2.0).floor())
		if taller.size() > packed.size():
			packed = taller
	if packed.size() == core.size():
		_pack_optional(packed, optional, bounds)
	_apply_packing(packed)
	_updating = false
	_sync_touch_region()
	var slot := get_parent() as HudSlot
	if slot != null:
		slot.mark_dirty()


func _fit_size(extend_core: bool = false) -> Vector2:
	var parent := get_parent() as Control
	var viewport_size := get_viewport_rect().size
	var limit := viewport_size
	if parent is HudSlot:
		limit = (parent as HudSlot).content_rect().size
		# UiRoot 槽位铺满安全区；摇杆占对侧，暂停键在上侧。
		if is_instance_valid(ui_root) and ui_root.has_method("update_touch_region"):
			var thumb_zone := parent.size * 0.5
			if extend_core:
				thumb_zone.y = maxf(thumb_zone.y, minf(CORE_TWO_ROW_HEIGHT, parent.size.y - TOP_HUD_CLEARANCE))
			limit = limit.min(thumb_zone)
	elif parent != null:
		limit = parent.size
	return limit.min(viewport_size).min(MAX_FOOTPRINT)


## 最多 CORE_SCALES 次，优先所有核心按钮；极窄时保留最长的角色前缀。
func _pack_core(roles: Array[String], bounds: Vector2) -> Dictionary:
	var best: Dictionary = {}
	for factor: float in CORE_SCALES:
		var packed: Dictionary = {}
		for role in roles:
			var rect := _find_space(packed, _desired_side(role, factor), bounds)
			if not rect.has_area():
				break
			packed[role] = rect
		if packed.size() == roles.size():
			return packed
		if packed.size() > best.size():
			best = packed
	return best


## 放不下的可选按钮不改变核心的位置或尺寸；面板仍提供这些动作。
func _pack_optional(packed: Dictionary, roles: Array[String], bounds: Vector2) -> void:
	for role in roles:
		var side := _desired_side(role, 1.0)
		var rect := _find_space(packed, side, bounds)
		if not rect.has_area() and side > ActionButton.MIN_SIZE:
			rect = _find_space(packed, ActionButton.MIN_SIZE, bounds)
		if not rect.has_area():
			break
		packed[role] = rect


func _desired_side(role: String, factor: float) -> float:
	var size_role := String(_entries[role].get("size_role", "sub"))
	var ratio := _button_scale / InputBindings.ui_button_scale()
	return ceilf(maxf(ActionButton.MIN_SIZE, InputBindings.ui_button_units(size_role) * ratio * factor))


## 候选点是边界和已放按钮的边缘，不扫描像素。只接受真实矩形及间距，选最近的空位。
func _find_space(occupied: Dictionary, side: float, bounds: Vector2) -> Rect2:
	if side > bounds.x or side > bounds.y:
		return Rect2()
	var xs: Array[float] = [0.0]
	var ys: Array[float] = [0.0]
	var barriers: Array[Rect2] = []
	for rect: Rect2 in occupied.values():
		barriers.append(rect.grow(BUTTON_GAP))
		var x := rect.end.x + BUTTON_GAP
		var y := rect.end.y + BUTTON_GAP
		if x + side <= bounds.x and not xs.has(x):
			xs.append(x)
		if y + side <= bounds.y and not ys.has(y):
			ys.append(y)
	var best := Rect2()
	var best_score := INF
	for y in ys:
		for x in xs:
			var item := Rect2(x, y, side, side)
			var score := item.position.length_squared()
			if score < best_score and _is_clear(item, barriers):
				best = item
				best_score = score
	return best


func _is_clear(item: Rect2, barriers: Array[Rect2]) -> bool:
	for barrier in barriers:
		if item.intersects(barrier):
			return false
	return true


func _apply_packing(packed: Dictionary) -> void:
	var footprint := Vector2.ZERO
	for rect: Rect2 in packed.values():
		footprint = footprint.max(rect.end)
	if not packed.is_empty():
		footprint += Vector2.ONE * PADDING * 2.0
	custom_minimum_size = footprint
	size = footprint
	_rects.clear()
	for role in _order:
		var button := _buttons[role]
		var placed := packed.has(role)
		if placed:
			var rect: Rect2 = packed[role]
			button.apply_size(rect.size.x)
			button.position = Vector2(
				PADDING + rect.position.x if _left_handed else footprint.x - PADDING - rect.end.x,
				footprint.y - PADDING - rect.end.y)
			_rects[role] = button.get_rect()
		button.set_channel_state(placed, bool(_entries[role].get("available", false)))


func _ensure_button(role: String) -> ActionButton:
	if _buttons.has(role):
		return _buttons[role]
	var button := ActionButton.new()
	button.name = ("btn_" + role).validate_node_name()
	button.widget_id = StringName("btn_" + role)
	button.set_virtual_input(_sink)
	button.set_opacity(_opacity)
	button.hide()
	add_child(button)
	_buttons[role] = button
	return button


## HudSlot 的 inset 可以变而节点尺寸不变；只在可用尺寸改变时重排。
func _process(_delta: float) -> void:
	if _entries.is_empty() or not is_visible_in_tree():
		return
	if _fit_size() != _last_fit_size or _fit_size(true) != _last_core_fit_size:
		refresh_layout()


func _on_attach() -> void:
	refresh_settings()


func _on_detach() -> void:
	release_all()
	_release_touch_region()


func _on_scheme_changed(current: int) -> void:
	if (current & UiState.Scheme.TOUCH) == 0:
		release_all()
	refresh_settings()


func _on_visibility_changed() -> void:
	if not is_visible_in_tree():
		release_all()
	_sync_touch_region()


func _notification(what: int) -> void:
	if what == NOTIFICATION_TRANSFORM_CHANGED or what == NOTIFICATION_RESIZED:
		if is_inside_tree() and not _updating:
			_sync_touch_region()
	elif what == NOTIFICATION_WM_WINDOW_FOCUS_OUT:
		release_all()


func _exit_tree() -> void:
	release_all()
	_release_touch_region()


func _relocate_in_root() -> void:
	if not is_instance_valid(ui_root):
		return
	var registry: Variant = ui_root.get("registry")
	if registry != null and registry.has_method("relocate"):
		registry.relocate(self, UiState.scheme)


func _sync_touch_region() -> void:
	if not is_instance_valid(ui_root) or not ui_root.has_method("update_touch_region"):
		return
	if not is_visible_in_tree() or _rects.is_empty():
		_release_touch_region()
		return
	var rect := get_global_rect()
	if rect == _registered_rect and _left_handed == _registered_left:
		return
	_registered_rect = rect
	_registered_left = _left_handed
	var reserves := {}
	# 簇占屏幕一侧，让底部中间槽位（快捷栏等）避开簇。
	if _left_handed:
		reserves["bottom_center"] = Vector4(rect.end.x + PADDING, 0.0, 0.0, 0.0)
	else:
		var right := maxf(0.0, get_viewport_rect().end.x - rect.position.x) + PADDING
		reserves["bottom_center"] = Vector4(0.0, 0.0, right, 0.0)
	ui_root.update_touch_region(TOUCH_REGION_NAME, rect, reserves)


func _release_touch_region() -> void:
	if not _registered_rect.has_area():
		return
	_registered_rect = Rect2()
	if not is_instance_valid(ui_root):
		return
	if ui_root.has_method("release_touch_region"):
		ui_root.release_touch_region(TOUCH_REGION_NAME)
	elif ui_root.has_method("update_touch_region"):
		ui_root.update_touch_region(TOUCH_REGION_NAME, Rect2(), {})
