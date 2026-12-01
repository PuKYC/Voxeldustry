class_name ModUiCatalog
extends RefCounted
## V1 通用数据描述符。只接受当前世界装配好的动作与本 Mod 的公开 CUSTOM 字段。

const MAX_BYTES := 65536
const MAX_PER_KIND := 8
const MAX_STATUS := 24
const MAX_ACTIONS := 48
const MAX_LABEL := 48
const MODES := ["button", "hold", "toggle"]


static func resolve(snapshot: Dictionary) -> Dictionary:
	var result := {"status": [], "actions": []}
	var bits := _action_bits(snapshot.get("actions", []))
	var fields := _fields_by_mod(snapshot.get("payloads", []))
	var seen := {}
	for pkg: Variant in snapshot.get("packages", []):
		if not pkg is Dictionary:
			continue
		var id: Variant = pkg.get("id")
		if not id is String or id.is_empty() or seen.has(id):
			continue
		seen[id] = true
		var data := _parse(pkg.get("descriptor"))
		if data.is_empty():
			push_warning("[Mod UI] %s: ignoring invalid or unsupported ui.json" % id)
			continue
		var invalid_rows := 0
		var own_fields: Dictionary = fields.get(id, {})
		for raw: Variant in _rows(data.get("status")):
			if result.status.size() >= MAX_STATUS:
				break
			var status := _status_row(raw, own_fields)
			if status.is_empty():
				invalid_rows += 1
			else:
				result.status.append(status)
		var names: Variant = pkg.get("actions")
		var declared: PackedStringArray = names if names is PackedStringArray else PackedStringArray()
		var actions_seen := {}
		for raw: Variant in _rows(data.get("actions")):
			if result.actions.size() >= MAX_ACTIONS:
				break
			var action := _action_row(raw, own_fields, declared, bits, id)
			if action.is_empty() or actions_seen.has(action.action):
				invalid_rows += 1
			else:
				actions_seen[action.action] = true
				result.actions.append(action)
		if invalid_rows > 0:
			push_warning("[Mod UI] %s: ignoring %d invalid or duplicate ui.json rows" % [id, invalid_rows])
	return result


## 只从受控实体的同步载荷取值，字段缺失和 false/0 是不同状态。
static func read_field(entity: EntityData, field: Dictionary) -> Variant:
	if entity == null or field.is_empty():
		return null
	var payload: Variant = entity.get_component(BevyEnums.Payload.CUSTOM)
	if not payload is Dictionary:
		return null
	for group: Dictionary in payload.get("groups", []):
		if group.sub_kind != field.kind:
			continue
		for item: Dictionary in group.fields:
			if item.key == field.key:
				return item.value
	return null


static func _parse(raw: Variant) -> Dictionary:
	if not raw is String or raw.length() > MAX_BYTES or raw.to_utf8_buffer().size() > MAX_BYTES:
		return {}
	var json := JSON.new()
	if json.parse(raw) != OK or not json.data is Dictionary:
		return {}
	var version: Variant = json.data.get("version")
	if not (version is int or version is float) or version != 1:
		return {}
	return json.data


static func _rows(raw: Variant) -> Array:
	return raw.slice(0, MAX_PER_KIND) if raw is Array else []


static func _text(raw: Variant) -> String:
	if not raw is String or raw.length() > MAX_LABEL:
		return ""
	return raw.replace("\n", " ").replace("\r", " ").replace("\t", " ").strip_edges()


static func _status_row(raw: Variant, fields: Dictionary) -> Dictionary:
	if not raw is Dictionary:
		return {}
	var label := _text(raw.get("label"))
	var field := _field_ref(raw, fields)
	var maximum: Variant = raw.get("max")
	if label.is_empty() or field.is_empty():
		return {}
	if not maximum is float and not maximum is int:
		return {}
	if not is_finite(float(maximum)) or maximum <= 0 or maximum > 2147483647 or floorf(maximum) != maximum:
		return {}
	return {"label": label, "field": field, "max": int(maximum)}


static func _action_row(raw: Variant, fields: Dictionary, declared: PackedStringArray, bits: Dictionary, id: String) -> Dictionary:
	if not raw is Dictionary:
		return {}
	var action: Variant = raw.get("action")
	var mode: Variant = raw.get("mode", "button")
	if not action is String or not declared.has(action) or not bits.has(action) or mode not in MODES:
		return {}
	var label := _text(raw.get("label", action.left(MAX_LABEL)))
	if label.is_empty():
		return {}
	var state := {}
	if raw.has("state"):
		state = _field_ref(raw.state, fields)
		if mode != "toggle" or state.is_empty():
			return {}
	return {"id": id + "/" + action, "mod_id": id, "action": action, "label": label,
		"mode": mode, "mask": bits[action], "state": state}


static func _field_ref(raw: Variant, fields: Dictionary) -> Dictionary:
	if not raw is Dictionary or not raw.get("group") is String or not raw.get("field") is String:
		return {}
	var group: Dictionary = fields.get(raw.group, {})
	return group.get(raw.field, {})


static func _action_bits(rows: Array) -> Dictionary:
	var result := {}
	for row: Dictionary in rows:
		var bit := int(row.get("bit", -1))
		# 声明只可引用 Mod 自己的动作。通道表中的核心动作不得再声明触发方式。
		if not row.has("channel") and bit >= 0 and bit < 64:
			result[row.name] = 1 << bit
	return result


static func _fields_by_mod(rows: Array) -> Dictionary:
	var result := {}
	for group: Dictionary in rows:
		var fields := {}
		for field: Dictionary in group.fields:
			if int(field.vis) != 2:
				fields[field.name] = {"kind": group.sub_kind, "key": field.key}
		if not result.has(group.mod_id):
			result[group.mod_id] = {}
		result[group.mod_id][group.name] = fields
	return result
