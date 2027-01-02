class_name BevyBridge
extends RefCounted
## 唯一认识 BevyAppManager 的地方：取帧 / 取事件 / 采样 alpha / 授权表现字段。

var _mgr: Object

## 当前授权字段值：稳定主体 ID -> { 别名 -> 值 }。
var _field_values: Dictionary = {}
var _field_session: int = -1
var _field_catalog_version: int = -1
var _field_public_catalog_version: int = -1
## 最近一次已接受表现帧的会话与序号；同会话 seq 必须单调递增。
var _stream_session: int = 0
var _stream_seq: int = -1
## 新会话第一帧可能先于延迟的 bev_started 到达：暂存到绑定会话后再交付。
var _stream_pending: Dictionary = {}

func _init(mgr: Object) -> void:
	_mgr = mgr

## 空字典 = 本 tick 无新帧；扩展直接返回 SoA 平行数组 + 帧头。
## 消费前集中校验字段类型、批形状、偏移范围、会话绑定与同会话 seq 单调；
## 无效整批直接拒绝，不交给 dispatcher 做部分应用。
## 延迟的 bev_started 到达前收到的更高会话首帧先保留，绑定后才返回。
func take_frame(session_ticket: int) -> Dictionary:
	if _mgr == null:
		return {}
	if not _stream_pending.is_empty():
		var pending_session := int(_stream_pending.get("session", 0))
		if session_ticket > 0 and pending_session == session_ticket:
			var pending := _stream_pending
			_stream_pending = {}
			return _accept_stream_frame(pending)
		if session_ticket > pending_session:
			_stream_pending = {}
		else:
			return {}
	var raw: Variant = _mgr.take_packed_streams()
	if typeof(raw) != TYPE_DICTIONARY:
		push_warning("[BevyBridge] take_packed_streams 返回非字典，已拒绝")
		return {}
	var frame := raw as Dictionary
	if frame.is_empty():
		return {}
	if not _validate_stream_frame(frame):
		push_warning("[BevyBridge] 拒绝无效表现帧批次（字段/长度/偏移范围非法）")
		return {}
	var session := int(frame["session"])
	if session != session_ticket:
		if session_ticket > 0 and session < session_ticket:
			push_warning("[BevyBridge] 拒绝旧会话表现帧 session=%d current=%d" % [
				session, session_ticket])
			return {}
		_stream_pending = frame
		return {}
	return _accept_stream_frame(frame)

## 停止 / 换会话时丢弃暂存帧与序号历史。
func clear_stream_state() -> void:
	_stream_session = 0
	_stream_seq = -1
	_stream_pending = {}

func _accept_stream_frame(frame: Dictionary) -> Dictionary:
	var session := int(frame["session"])
	var seq := int(frame["seq"])
	if session == _stream_session and seq <= _stream_seq:
		push_warning("[BevyBridge] 拒绝非递增表现帧 seq=%d（session=%d last=%d）" % [
			seq, session, _stream_seq])
		return {}
	_stream_session = session
	_stream_seq = seq
	return frame

func _validate_stream_frame(frame: Dictionary) -> bool:
	var raw_session: Variant = frame.get("session")
	var raw_seq: Variant = frame.get("seq")
	var raw_tick: Variant = frame.get("tick")
	var raw_clock: Variant = frame.get("render_clock_ms")
	var raw_timestep: Variant = frame.get("timestep_ms")
	var raw_count: Variant = frame.get("command_count")
	if typeof(raw_session) != TYPE_INT or int(raw_session) <= 0 \
			or typeof(raw_seq) != TYPE_INT or int(raw_seq) < 0 \
			or typeof(raw_tick) != TYPE_INT or int(raw_tick) < 0 \
			or typeof(raw_clock) != TYPE_INT or int(raw_clock) < 0 \
			or typeof(raw_timestep) != TYPE_FLOAT or not is_finite(float(raw_timestep)) \
			or float(raw_timestep) < 0.0 \
			or typeof(raw_count) != TYPE_INT or int(raw_count) < 0:
		return false
	var raw_kinds: Variant = frame.get("kinds")
	var raw_ids: Variant = frame.get("entity_ids")
	var raw_payload_kinds: Variant = frame.get("payload_kinds")
	var raw_f32_offsets: Variant = frame.get("f32_offsets")
	var raw_f32_counts: Variant = frame.get("f32_counts")
	var raw_i32_offsets: Variant = frame.get("i32_offsets")
	var raw_i32_counts: Variant = frame.get("i32_counts")
	var raw_f32_pool: Variant = frame.get("f32_pool")
	var raw_i32_pool: Variant = frame.get("i32_pool")
	if typeof(raw_kinds) != TYPE_PACKED_INT32_ARRAY \
			or typeof(raw_ids) != TYPE_PACKED_INT64_ARRAY \
			or typeof(raw_payload_kinds) != TYPE_PACKED_INT32_ARRAY \
			or typeof(raw_f32_offsets) != TYPE_PACKED_INT64_ARRAY \
			or typeof(raw_f32_counts) != TYPE_PACKED_INT64_ARRAY \
			or typeof(raw_i32_offsets) != TYPE_PACKED_INT64_ARRAY \
			or typeof(raw_i32_counts) != TYPE_PACKED_INT64_ARRAY \
			or typeof(raw_f32_pool) != TYPE_PACKED_FLOAT32_ARRAY \
			or typeof(raw_i32_pool) != TYPE_PACKED_INT64_ARRAY:
		return false
	var count := int(raw_count)
	var kinds: PackedInt32Array = raw_kinds
	var entity_ids: PackedInt64Array = raw_ids
	var payload_kinds: PackedInt32Array = raw_payload_kinds
	var f32_offsets: PackedInt64Array = raw_f32_offsets
	var f32_counts: PackedInt64Array = raw_f32_counts
	var i32_offsets: PackedInt64Array = raw_i32_offsets
	var i32_counts: PackedInt64Array = raw_i32_counts
	var f32_pool: PackedFloat32Array = raw_f32_pool
	var i32_pool: PackedInt64Array = raw_i32_pool
	if kinds.size() != count or entity_ids.size() != count \
			or payload_kinds.size() != count or f32_offsets.size() != count \
			or f32_counts.size() != count or i32_offsets.size() != count \
			or i32_counts.size() != count:
		return false
	var f32_pool_size := f32_pool.size()
	var i32_pool_size := i32_pool.size()
	for index in count:
		var kind := int(kinds[index])
		var payload_kind := int(payload_kinds[index])
		var f32_off := int(f32_offsets[index])
		var f32_cnt := int(f32_counts[index])
		var i32_off := int(i32_offsets[index])
		var i32_cnt := int(i32_counts[index])
		if f32_off < 0 or f32_cnt < 0 or f32_off > f32_pool_size \
				or f32_cnt > f32_pool_size - f32_off:
			return false
		if i32_off < 0 or i32_cnt < 0 or i32_off > i32_pool_size \
				or i32_cnt > i32_pool_size - i32_off:
			return false
		match kind:
			BevyEnums.Cmd.ATTACH, BevyEnums.Cmd.DETACH, BevyEnums.Cmd.DESPAWN:
				if payload_kind != BevyEnums.PAYLOAD_NONE or f32_cnt != 0 or i32_cnt != 0:
					return false
			BevyEnums.Cmd.ADD, BevyEnums.Cmd.UPDATE:
				if not BevyEnums.PAYLOAD_SCHEMA.has(payload_kind):
					return false
			BevyEnums.Cmd.REMOVE:
				if not BevyEnums.PAYLOAD_SCHEMA.has(payload_kind) \
						or f32_cnt != 0 or i32_cnt != 0:
					return false
			_:
				return false
	return true

## 独立字段帧通道：消费最新 { catalog, batch } 并原子替换授权目录与样本。
## 返回空字典 = 本 tick 无新帧且保留当前值；显式清空帧仍是非空字典并清空当前值。
func take_field_frame() -> Dictionary:
	if _mgr == null:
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
