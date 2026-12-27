extends RefCounted
## 只读提取建档表单可表达的字段。对应 game-engine/src/save/codec/header.rs
## 和 rules/codec.rs。跳过实体、区块、运行状态；不调用带恢复写入的读档路径。

const KINDS := ["bool", "int", "fixed", "enum"]
const MIX_SEED := -7046029254386353131
var packages := PackedStringArray()
var params: Dictionary = {}
var rules: Dictionary = {}
var _data := PackedByteArray()
var _pos := 0
var _end := 0


func read_slot(path: String) -> String:
	packages.clear()
	params.clear()
	rules.clear()
	# 与存档层一致，优先使用恢复文件；校验失败时明确报错，避免误复制较旧的配置。
	var meta := path.path_join("world.meta")
	if FileAccess.file_exists(meta + ".recovered"):
		meta += ".recovered"
	var file := FileAccess.open(meta, FileAccess.READ)
	if file == null:
		return "无法读取原档 world.meta。"
	var size := file.get_length()
	if size < 56 or size > 22 * 1024 * 1024:
		return "原档 world.meta 大小异常。"
	_data = file.get_buffer(size)
	file.close()
	_end = size - 8
	if _data.size() != size or _data.slice(0, 8).hex_encode() != "5658574f524c4400":
		return "原档 world.meta 文件头无效。"
	var version := _data.decode_u16(8)
	if version not in [2, 3] or _data.decode_u16(10) != 48 or _data.decode_u32(12) != 1:
		return "仅支持复制 v2、v3 世界配置。"
	if _data.decode_s64(_end) != _digest(_data, _end):
		return "原档 world.meta 校验失败。"
	var bodies := _data.decode_u32(40)
	_pos = 48 + bodies * 54
	if bodies > 65536 or not _tables():
		return "原档插件或世界参数表无效。"
	if version == 3 and not _sections():
		return "无法识别原档的 v3 生存规则。"
	if _pos != _end:
		return "原档 world.meta 长度不符。"
	return ""


func _tables() -> bool:
	var mods := _number(4)
	if mods < 0 or mods > 4096:
		return false
	for i in mods:
		var id := _text(255)
		if id.is_empty() or _number(4) < 0 or packages.has("package:" + id):
			return false
		packages.append("package:" + id)
	var count := _number(4)
	if count < 0 or count > 4096:
		return false
	for i in count:
		var key := _text(255)
		var kind := _number(1)
		var scale := _number(4)
		if key.is_empty() or params.has(key) or kind < 0 or kind >= KINDS.size() or _pos + 8 > _end:
			return false
		params[key] = {"kind": KINDS[kind], "scale": scale, "value": _data.decode_s64(_pos)}
		_pos += 8
	# 动作、底层 profile 和构建身份均由当前版本重新生成。
	var actions := _number(4)
	if actions < 0 or actions > 4096:
		return false
	for i in actions:
		if _text(64).is_empty():
			return false
		_pos += 8
	var plugins := _number(4)
	if plugins < 0 or plugins > 64:
		return false
	for i in plugins:
		if _text(64).is_empty():
			return false
	var length := _number(2)
	_pos += length + 4
	return length >= 0 and length <= 32 and _pos <= _end


func _sections() -> bool:
	if _number(2) != 1:
		return false
	_pos += 32 # 定义指纹
	var count := _number(2)
	if count < 1 or count > 64:
		return false
	for i in count:
		var id := _text(128)
		var schema := _number(2)
		var size := _number(4)
		if id.is_empty() or size < 0 or size > 8388608 or _pos + size > _end:
			return false
		if id == "core:program":
			var outer_end := _end
			_end = _pos + size
			if schema != 1 or not rules.is_empty() or not _program() or _pos != _end:
				return false
			_end = outer_end
		else:
			_pos += size
	return not rules.is_empty()


func _program() -> bool:
	var header := "core:program\u0001core.fixed.v1".to_utf8_buffer()
	header.append(0)
	if _pos + header.size() > _end or _data.slice(_pos, _pos + header.size()) != header:
		return false
	_pos += header.size()
	var count := _number(4)
	if count < 1 or count > 4096:
		return false
	for i in count:
		var id := _text(129, 4)
		var enabled := _number(1)
		_pos += 8 # phase, priority, attribute, lte
		var trigger := _number(1)
		if id.is_empty() or enabled not in [0, 1] or trigger not in [0, 1]:
			return false
		var ticks := _number(4) if trigger == 1 else 0
		var actions := _number(4)
		if actions < 1 or actions > 8:
			return false
		var damage := 0
		for j in actions:
			match _number(1):
				0: damage = _number(4)
				1: pass
				_: return false
		if id == "core:starvation":
			if not rules.is_empty() or ticks <= 0 or actions != 1 or damage <= 0:
				return false
			rules = {"enabled": bool(enabled), "interval_ticks": ticks, "damage_amount": damage}
	return true


func _number(width: int) -> int:
	if _pos + width > _end:
		return -1
	_pos += width
	match width:
		1: return _data[_pos - 1]
		2: return _data.decode_u16(_pos - 2)
		_: return _data.decode_u32(_pos - 4)


func _text(limit: int, width := 2) -> String:
	var length := _number(width)
	if length < 1 or length > limit or _pos + length > _end:
		return ""
	_pos += length
	var bytes := _data.slice(_pos - length, _pos)
	var text := bytes.get_string_from_utf8()
	return text if text.to_utf8_buffer() == bytes else ""


## save/format.rs 的小端摘要。GDScript 的 int 为有符号 64 位，右移后清除符号扩展。
static func _mix(value: int) -> int:
	value += MIX_SEED
	value = (value ^ ((value >> 30) & 0x3ffffffff)) * -4658895280553007687
	value = (value ^ ((value >> 27) & 0x1fffffffff)) * -7723592293110705685
	return value ^ ((value >> 31) & 0x1ffffffff)


static func _digest(bytes: PackedByteArray, length: int) -> int:
	var state := MIX_SEED
	var aligned := length - length % 8
	for offset in range(0, aligned, 8):
		state = _mix(state ^ bytes.decode_s64(offset))
	if aligned < length:
		var tail := 0
		for i in range(aligned, length):
			tail |= bytes[i] << ((i - aligned) * 8)
		state = _mix(state ^ tail)
	return _mix(state ^ length)
