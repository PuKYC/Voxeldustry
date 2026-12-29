class_name BevyBridge
extends RefCounted
## 唯一认识 BevyAppManager 的地方：取帧 / 取事件 / 采样 alpha / 授权表现字段。

var _mgr: Object
var channel: int = BevyEnums.Channel.PACKED_STREAMS

## 当前授权字段值：稳定主体 ID -> { 别名 -> 值 }。
var _field_values: Dictionary = {}
var _field_session: int = -1
var _field_catalog_version: int = -1
var _field_public_catalog_version: int = -1

func _init(mgr: Object) -> void:
	_mgr = mgr

## 空字典 = 本 tick 无新帧（先 take 再判空，避免对空字节 parse 刷 warning）。
func take_frame() -> Dictionary:
	if channel == BevyEnums.Channel.DICTIONARY:
		return _mgr.take_presentation_frame()
	# 快通道：新扩展直接给 SoA + 帧头，省掉字节拷贝与解码。
	if channel == BevyEnums.Channel.PACKED_STREAMS and _mgr.has_method("take_packed_streams"):
		return _mgr.take_packed_streams()
	var b: PackedByteArray = _mgr.take_packed_presentation_frame()
	if b.is_empty():
		return {}
	if channel == BevyEnums.Channel.PACKED_DICTIONARY:
		return _mgr.parse_packed_presentation_frame(b)
	return _mgr.parse_packed_presentation_streams(b)

## 独立字段帧通道：消费最新 { catalog, batch } 并原子替换授权目录与样本。
## 返回空字典 = 本 tick 无新帧且保留当前值；显式清空帧仍是非空字典并清空当前值。
## 旧扩展没有 take_field_frame() 时返回 {}，不影响现有 GPF 通道。
func take_field_frame() -> Dictionary:
	if _mgr == null or not _mgr.has_method("take_field_frame"):
		return {}
	var raw: Variant = _mgr.take_field_frame()
	if typeof(raw) != TYPE_DICTIONARY:
		clear_field_state()
		return {}
	var frame := raw as Dictionary
	if frame.is_empty():
		return {}
	_apply_field_frame(frame)
	return frame

## 停止 / 重置 / 换会话时清空，避免继续暴露旧权限值。
func clear_field_state() -> void:
	_field_values = {}
	_field_session = -1
	_field_catalog_version = -1
	_field_public_catalog_version = -1

## 只读批量查询授权表现值：按稳定主体 ID 与表现别名取交集。
## 返回 { 稳定主体 ID: { 别名: 值 } }；未授权、过期、未知主体/别名、已清空均不返回。
## 每次返回新字典，调用方不能借此修改内部状态。
func field_values(entities: Variant, aliases: Variant) -> Dictionary:
	if _field_values.is_empty():
		return {}
	if not (entities is Array or entities is PackedInt64Array or entities is PackedInt32Array):
		return {}
	if not (aliases is Array or aliases is PackedStringArray):
		return {}
	var out: Dictionary = {}
	for raw_entity in entities:
		var entity_id := int(raw_entity)
		var row: Variant = _field_values.get(entity_id)
		if typeof(row) != TYPE_DICTIONARY:
			continue
		var picked: Dictionary = {}
		for raw_alias in aliases:
			var alias_name := String(raw_alias)
			if (row as Dictionary).has(alias_name):
				picked[alias_name] = (row as Dictionary)[alias_name]
		if not picked.is_empty():
			out[entity_id] = picked
	return out

func _apply_field_frame(frame: Dictionary) -> bool:
	var raw_catalog: Variant = frame.get("catalog")
	var raw_batch: Variant = frame.get("batch")
	if typeof(raw_catalog) != TYPE_DICTIONARY or typeof(raw_batch) != TYPE_DICTIONARY:
		clear_field_state()
		return false
	var catalog := raw_catalog as Dictionary
	var batch := raw_batch as Dictionary

	var cat_version: Variant = catalog.get("version")
	var cat_public: Variant = catalog.get("public_catalog_version")
	var fields: Variant = catalog.get("fields")
	var session: Variant = batch.get("session")
	var batch_version: Variant = batch.get("catalog_version")
	var batch_public: Variant = batch.get("public_catalog_version")
	var samples: Variant = batch.get("samples")
	var expired: Variant = batch.get("expired")
	if typeof(cat_version) != TYPE_INT or typeof(cat_public) != TYPE_INT \
			or typeof(fields) != TYPE_ARRAY \
			or typeof(session) != TYPE_INT or typeof(batch_version) != TYPE_INT \
			or typeof(batch_public) != TYPE_INT \
			or typeof(samples) != TYPE_ARRAY or typeof(expired) != TYPE_ARRAY:
		clear_field_state()
		return false
	if int(cat_version) != int(batch_version) or int(cat_public) != int(batch_public):
		clear_field_state()
		return false

	# 显式清空/失败关闭帧：无会话或无公共目录版本。任何目录/样本残留都失败关闭。
	if int(session) == -1 or int(cat_public) == -1:
		clear_field_state()
		return int(session) == -1 and int(cat_public) == -1

	var short_to_alias: Dictionary = {}
	var alias_to_short: Dictionary = {}
	for raw_entry in fields:
		if typeof(raw_entry) != TYPE_DICTIONARY:
			clear_field_state()
			return false
		var entry := raw_entry as Dictionary
		var short_id: Variant = entry.get("short_id")
		var alias: Variant = entry.get("alias")
		if typeof(short_id) != TYPE_INT or int(short_id) <= 0 \
				or typeof(alias) != TYPE_STRING or String(alias).is_empty():
			clear_field_state()
			return false
		var sid := int(short_id)
		var alias_name := String(alias)
		if short_to_alias.has(sid) or alias_to_short.has(alias_name):
			clear_field_state()
			return false
		short_to_alias[sid] = alias_name
		alias_to_short[alias_name] = sid

	var next_values: Dictionary = {}
	for raw_sample in samples:
		if typeof(raw_sample) != TYPE_DICTIONARY:
			clear_field_state()
			return false
		var sample := raw_sample as Dictionary
		var entity: Variant = sample.get("entity")
		var field: Variant = sample.get("field")
		var value: Variant = sample.get("value")
		var generation: Variant = sample.get("generation")
		var resolution: Variant = sample.get("resolution")
		if typeof(entity) != TYPE_INT or typeof(field) != TYPE_INT \
				or (typeof(value) != TYPE_FLOAT and typeof(value) != TYPE_INT) \
				or typeof(generation) != TYPE_INT or typeof(resolution) != TYPE_INT:
			clear_field_state()
			return false
		var sid := int(field)
		if not short_to_alias.has(sid):
			clear_field_state()
			return false
		var alias_name: String = short_to_alias[sid]
		var entity_id := int(entity)
		var row: Variant = next_values.get(entity_id)
		if typeof(row) != TYPE_DICTIONARY:
			row = {}
			next_values[entity_id] = row
		if (row as Dictionary).has(alias_name):
			clear_field_state()
			return false
		(row as Dictionary)[alias_name] = float(value)

	for raw_expired in expired:
		if typeof(raw_expired) != TYPE_DICTIONARY:
			clear_field_state()
			return false
		var field_row := raw_expired as Dictionary
		var entity: Variant = field_row.get("entity")
		var field: Variant = field_row.get("field")
		var generation: Variant = field_row.get("generation")
		if typeof(entity) != TYPE_INT or typeof(field) != TYPE_INT \
				or typeof(generation) != TYPE_INT:
			clear_field_state()
			return false
		if not short_to_alias.has(int(field)):
			clear_field_state()
			return false

	# 所有校验通过后一次性替换目录与样本，不留下旧目录/旧批次混合值。
	_field_session = int(session)
	_field_catalog_version = int(cat_version)
	_field_public_catalog_version = int(cat_public)
	_field_values = next_values
	return true

func drain_events() -> Array:
	return _mgr.drain_presentation_events()

func render_alpha() -> float:
	return _mgr.render_alpha()
