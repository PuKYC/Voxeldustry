class_name HealthBar
extends HudWidget
## 受控实体血条：ProgressBar + 数值 Label。
##
## 数据源：BevyEnums.Payload.HEALTH（fields: current, max）。
## 只在「当前受控实体有 HEALTH 载荷」时显示；无 client / 无实体时隐藏。
## 全部信号驱动：跟踪受控 EntityData 的 HEALTH 写入和移除，不轮询、不写坐标。
##
## 角色映射（期 3）：键鼠 / 手柄落 BOTTOM + BEGIN（左下），
## TOUCH 方案通过 scheme_overrides 覆盖到 TOP + BEGIN（左上）。映射写在 .tscn 里。

## 数值文案：英文，避免本机缺 CJK 字体时显示方块。
const VALUE_FORMAT := "%d / %d"

## BevyClient；未 attach 时为 null。
var _client: Object = null
## 当前受控实体（controlled_entity_changed 的最近值）。
var _entity: EntityData = null
var _bar: ProgressBar = null
var _value_label: Label = null


func _on_attach() -> void:
	_resolve_nodes()
	_client = _resolve_client()
	if _client != null and _client.has_signal(&"controlled_entity_changed"):
		_client.connect(&"controlled_entity_changed", _on_controlled_entity_changed)
	# 已有受控实体时立即同步，不必等下一次载荷变化。
	var ctx: Variant = _client.get("input_context") if _client != null else null
	var e: EntityData = ctx.controlled_entity() if ctx != null and ctx.has_method("controlled_entity") else null
	_on_controlled_entity_changed(e)


func _on_detach() -> void:
	if _client != null and _client.is_connected(&"controlled_entity_changed", _on_controlled_entity_changed):
		_client.disconnect(&"controlled_entity_changed", _on_controlled_entity_changed)
	_client = null
	_on_controlled_entity_changed(null)


## 受控实体切换：只观察当前记录，包含仅撤下 HEALTH、不改变控制对象的情况。
func _on_controlled_entity_changed(e: EntityData) -> void:
	if e != _entity:
		if _entity != null:
			_entity.component_changed.disconnect(_on_component_changed)
			_entity.component_removed.disconnect(_on_component_changed)
		_entity = e
		if _entity != null:
			_entity.component_changed.connect(_on_component_changed)
			_entity.component_removed.connect(_on_component_changed)
	_apply()


func _on_component_changed(kind: int) -> void:
	if kind == BevyEnums.Payload.HEALTH:
		_apply()


func _apply() -> void:
	var health: Variant = _entity.get_component(BevyEnums.Payload.HEALTH) if _entity != null else null
	if not (health is Dictionary):
		# 缺少精确生命时隐藏并清空旧数值，而不是保留上次显示。
		set_data_visible(false)
		if _bar != null:
			_bar.value = 0.0
			_bar.max_value = 1.0
		if _value_label != null:
			_value_label.text = ""
		return
	var data: Dictionary = health as Dictionary
	var current := float(data.get("current", 0.0))
	var maximum := float(data.get("max", 0.0))
	if _bar != null:
		# ProgressBar 的 max 必须 > 0；display 仍用真实 max 显示。
		_bar.max_value = maxf(maximum, 1.0)
		_bar.value = clampf(current, 0.0, maxf(maximum, 1.0))
	if _value_label != null:
		_value_label.text = VALUE_FORMAT % [int(round(current)), int(round(maximum))]
	set_data_visible(true)


func _resolve_nodes() -> void:
	_bar = get_node_or_null("Bar") as ProgressBar
	_value_label = get_node_or_null("Value") as Label


## UiRoot 暴露 client 属性 / get_client()；都不存在时返回 null（headless 安全）。
func _resolve_client() -> Object:
	if ui_root == null:
		return null
	if ui_root.has_method("get_client"):
		return ui_root.get_client()
	var c: Variant = ui_root.get("client")
	return c if c != null else null
