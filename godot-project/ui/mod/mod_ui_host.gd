class_name ModUiHost
extends Node
## 游戏客户端负责聚合、布局、溢出和玩家选中的固定项；描述符没有运行时回调。

signal open_changed(open: bool)
signal availability_changed(available: bool)

var drawer: ModUiDrawer
var _badge: ModUiBadge
var _registry: HudRegistry
var _actions: ActionButtonHost
var _safe_slot: HudSlot
var _client: Node
var _context: BevyInputContext
var _sink: BevyInput
var _entity: EntityData
var _catalog := {"status": [], "actions": []}
var _pinned := ""
var _pending := false
var _last_slots: Array = []


func setup(ui: Node, surface: Control, registry: HudRegistry, actions: ActionButtonHost, safe_slot: HudSlot, client: Node) -> void:
	_registry = registry
	_actions = actions
	_safe_slot = safe_slot
	_client = client
	_context = client.get("input_context") as BevyInputContext
	_sink = client.get("input") as BevyInput
	drawer = ModUiDrawer.new()
	drawer.name = "ModDrawer"
	surface.add_child(drawer)
	drawer.set_anchors_and_offsets_preset(Control.PRESET_FULL_RECT)
	drawer.close_requested.connect(close)
	drawer.pin_requested.connect(_toggle_pin)
	ui.connect(&"scheme_changed", _on_metrics_changed)
	ui.connect(&"compact_changed", _on_metrics_changed)
	ui.connect(&"menu_changed", _on_metrics_changed)
	_safe_slot.resized.connect(_queue_refresh)
	_client.connect(&"mod_ui_changed", _apply_snapshot)
	if _context != null:
		_context.controlled_changed.connect(_on_controlled_changed)
		_context.capabilities_changed.connect(_on_capabilities_changed)
		_on_controlled_changed(_context.controlled_entity())
	_apply_snapshot(_client.mod_ui_snapshot())


func is_open() -> bool:
	return is_instance_valid(drawer) and drawer.visible


func toggle() -> bool:
	if is_open():
		close()
		return true
	return open()


func has_entries() -> bool:
	return not (_catalog.status.is_empty() and _catalog.actions.is_empty())


func open() -> bool:
	if not has_entries() or UiState.is_menu_open():
		return false
	if is_open():
		return true
	if _sink != null:
		_sink.set_physical_input_blocked(true)
	drawer.open()
	open_changed.emit(true)
	_refresh()
	return true


func close() -> void:
	if not is_open():
		return
	drawer.close()
	if _sink != null:
		_sink.set_physical_input_blocked(false)
	open_changed.emit(false)
	_refresh()


func refresh_insets() -> void:
	drawer.refresh_insets()
	_queue_refresh()


func _apply_snapshot(snapshot: Dictionary) -> void:
	var previously_available := has_entries()
	close()
	_pinned = ""
	_set_slots([])
	_catalog = ModUiCatalog.resolve(snapshot)
	if _sink != null:
		var modes := {}
		for row: Dictionary in _catalog.actions:
			modes[row.action] = row.mode
		_sink.set_mod_action_modes(modes)
	drawer.set_catalog(_catalog, _sink)
	_sync_badge()
	_refresh()
	if previously_available != has_entries():
		availability_changed.emit(has_entries())


func _sync_badge() -> void:
	if not has_entries():
		if is_instance_valid(_badge):
			_registry.unregister(_badge.widget_id)
			_badge = null
		return
	if is_instance_valid(_badge):
		return
	_badge = ModUiBadge.new()
	_badge.open_requested.connect(open)
	if not _registry.register(_badge):
		_badge.queue_free()
		_badge = null


func _toggle_pin(id: String) -> void:
	_pinned = "" if _pinned == id else id
	_refresh()


func _on_controlled_changed(entity: EntityData) -> void:
	if _entity == entity:
		return
	if _entity != null:
		_entity.component_changed.disconnect(_on_component_changed)
		_entity.component_removed.disconnect(_on_component_changed)
	_entity = entity
	if _entity != null:
		_entity.component_changed.connect(_on_component_changed)
		_entity.component_removed.connect(_on_component_changed)
	if is_instance_valid(drawer):
		drawer.release_controls()
	_set_slots([])
	_queue_refresh()


func _on_component_changed(kind: int) -> void:
	if kind == BevyEnums.Payload.CUSTOM:
		_queue_refresh()


func _on_metrics_changed(_value: Variant) -> void:
	_queue_refresh()


func _on_capabilities_changed(_present: int, _available: int) -> void:
	_queue_refresh()


func _queue_refresh() -> void:
	if _pending:
		return
	_pending = true
	_refresh.call_deferred()


func _refresh() -> void:
	_pending = false
	if not is_inside_tree() or not is_instance_valid(drawer):
		return
	var present := _context.present_mask() if _context != null else 0
	var available := _context.available_mask() if _context != null else 0
	if is_instance_valid(_badge):
		_badge.refresh(_catalog.status, _entity, not is_open())
	if is_open():
		drawer.refresh(_entity, present, available, _pinned)
	_set_slots(_pinned_slots(present, available))


func _pinned_slots(present: int, available: int) -> Array:
	if _pinned.is_empty() or is_open() or UiState.is_menu_open():
		return []
	for row: Dictionary in _catalog.actions:
		if row.id != _pinned or (present & int(row.mask)) == 0:
			continue
		var active: Variant = ModUiCatalog.read_field(_entity, row.state)
		return [{"role": "mod:pinned", "action": row.action, "label": row.label,
			"mode": ModUiDrawer.widget_mode(row.mode), "visible": true, "size_role": "sub",
			"available": (available & int(row.mask)) != 0, "active": active is bool and active == true,
			"optional": true}]
	return []


func _set_slots(entries: Array) -> void:
	if _last_slots == entries:
		return
	_last_slots = entries
	if is_instance_valid(_actions):
		_actions.set_external_slots(entries)


func _exit_tree() -> void:
	# HUD 可独立卸载；存活的客户端不能继续被这个面板屏蔽物理输入。
	if _sink != null:
		if is_open():
			drawer.release_controls()
			_sink.set_physical_input_blocked(false)
		_sink.set_mod_action_modes({})
