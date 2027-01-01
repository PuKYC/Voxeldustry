extends RefCounted
## 编译生存完整存档包（VXWORLD1）与 Godot 增量磁盘格式。
##
## 完整包：8 字节 "VXWORLD1" + u32 LE 全局快照长度 + 全局快照
## （VXSNAP01 v3）+ u32 LE 区块数 + 重复（u32 LE 长度 + 区块字节）。
## 磁盘上 `<path>` 保存原子替换的 JSON 清单（全局快照 + 区块 SHA256），
## `<path>.chunks/` 按内容哈希保存区块文件。读写均执行严格大小/数量/哈希校验。

const MANIFEST_FORMAT := 1
## 清单包含最多 65536 个哈希与 base64 全局快照；8 MiB 足够容纳合法清单。
const MAX_MANIFEST_BYTES := 8 * 1024 * 1024
## Rust 契约成功读取后一次性缓存；失败不缓存，缺扩展统一报告 ERR_UNAVAILABLE。
static var _contract_cache: Dictionary = {}


static func is_safe_save_path(path: String) -> bool:
	return path.begins_with("user://") and not path.get_file().is_empty() \
		and not path.ends_with("/") and not ".." in path and not "\\" in path


static func chunk_directory(path: String) -> String:
	return path + ".chunks"


## Rust 经 GDExtension 暴露的存档协议契约；返回只读缓存字典。
static func get_contract() -> Dictionary:
	if not _contract_cache.is_empty():
		return _contract_cache
	if not ClassDB.class_exists(&"BevyAppManager") \
			or not ClassDB.class_has_method(
				&"BevyAppManager", &"get_world_save_contract"):
		return _failure("缺少 BevyAppManager 扩展的存档协议契约入口。", ERR_UNAVAILABLE)
	var raw: Variant = ClassDB.class_call_static(
		&"BevyAppManager", &"get_world_save_contract")
	if not (raw is Dictionary):
		return _failure("BevyAppManager 扩展未返回有效的存档协议契约。", ERR_UNAVAILABLE)
	var source: Dictionary = raw
	var package_magic: Variant = source.get("package_magic")
	var snapshot_magic: Variant = source.get("snapshot_magic")
	var snapshot_version: Variant = source.get("snapshot_version")
	var max_package: Variant = source.get("max_package_bytes")
	var max_chunks: Variant = source.get("max_chunks")
	var max_chunk: Variant = source.get("max_chunk_bytes")
	var max_global: Variant = source.get("max_global_bytes")
	if not (package_magic is String) or not (snapshot_magic is String) \
			or typeof(snapshot_version) != TYPE_INT \
			or typeof(max_package) != TYPE_INT or typeof(max_chunks) != TYPE_INT \
			or typeof(max_chunk) != TYPE_INT or typeof(max_global) != TYPE_INT:
		return _failure("扩展存档协议契约字段无效。", ERR_UNAVAILABLE)
	var package_magic_text: String = package_magic
	var snapshot_magic_text: String = snapshot_magic
	if package_magic_text.length() != 8 or snapshot_magic_text.length() != 8 \
			or int(snapshot_version) < 0 or int(max_package) <= 0 \
			or int(max_chunks) <= 0 or int(max_chunk) <= 0 or int(max_global) <= 0:
		return _failure("扩展存档协议契约取值无效。", ERR_UNAVAILABLE)
	source["ok"] = true
	source.make_read_only()
	_contract_cache = source
	return _contract_cache


## 把完整包增量写入磁盘。失败时不替换旧清单、不清理旧区块。
static func write_package(path: String, data: PackedByteArray) -> Dictionary:
	var c := get_contract()
	if not bool(c.get("ok", false)):
		return c
	if not is_safe_save_path(path):
		return _failure("存档路径必须位于 user:// 下。", ERR_INVALID_PARAMETER)
	var parsed := parse_package(data)
	if not bool(parsed.get("ok", false)):
		return _failure(String(parsed.get("error", "存档包损坏。")), ERR_FILE_CORRUPT)
	var global_snapshot: PackedByteArray = parsed.get("global", PackedByteArray())
	var chunks: Array = parsed.get("chunks", [])
	# 所有哈希必须在任何磁盘写入前完成；哈希失败时不创建目录或文件。
	var global_hash := sha256_hex(global_snapshot)
	if not _is_hash_name(global_hash):
		return _failure("全局快照哈希计算失败。", ERR_FILE_CORRUPT)
	var hashes: Array = []
	var referenced := {}
	var pending_chunks: Array = []
	for raw_chunk in chunks:
		var chunk: PackedByteArray = raw_chunk
		var chunk_hash := sha256_hex(chunk)
		if not _is_hash_name(chunk_hash):
			return _failure("存档区块哈希计算失败。", ERR_FILE_CORRUPT)
		hashes.append(chunk_hash)
		if referenced.has(chunk_hash):
			continue
		referenced[chunk_hash] = true
		pending_chunks.append([chunk_hash, chunk])

	var chunks_dir := chunk_directory(path)
	if DirAccess.make_dir_recursive_absolute(
			ProjectSettings.globalize_path(chunks_dir)) != OK:
		return _failure("无法创建存档区块目录。", ERR_CANT_CREATE)
	for entry in pending_chunks:
		var chunk_hash: String = entry[0]
		var chunk: PackedByteArray = entry[1]
		var chunk_path := chunks_dir.path_join(chunk_hash)
		if _existing_chunk_matches(chunk_path, chunk):
			continue
		var write_error := _write_atomic(chunk_path, chunk)
		if write_error != OK:
			return _failure("写入存档区块失败。", write_error)

	var manifest := {
		"format": MANIFEST_FORMAT,
		"global": Marshalls.raw_to_base64(global_snapshot),
		"global_sha256": global_hash,
		"chunks": hashes,
	}
	var manifest_text := JSON.stringify(manifest)
	var manifest_bytes := manifest_text.to_utf8_buffer()
	if manifest_bytes.size() > MAX_MANIFEST_BYTES:
		return _failure("存档清单超过大小上限（%d 字节）。" % MAX_MANIFEST_BYTES,
			ERR_FILE_CORRUPT)
	var manifest_error := _write_atomic(path, manifest_bytes)
	if manifest_error != OK:
		return _failure("写入存档清单失败。", manifest_error)
	_cleanup_unreferenced_chunks(chunks_dir, referenced)
	return {"ok": true, "error": "", "error_code": OK}


## 读取清单、校验所有区块与限额，并重组完整包字节。损坏一律拒绝。
static func read_package(path: String) -> Dictionary:
	var c := get_contract()
	if not bool(c.get("ok", false)):
		return c
	if not is_safe_save_path(path):
		return _failure("存档路径必须位于 user:// 下。", ERR_INVALID_PARAMETER)
	var max_global: int = c["max_global_bytes"]
	var max_chunks: int = c["max_chunks"]
	var max_package: int = c["max_package_bytes"]
	var max_chunk: int = c["max_chunk_bytes"]
	var file := FileAccess.open(path, FileAccess.READ)
	if file == null:
		return _failure("无法打开存档文件。", FileAccess.get_open_error())
	var length := file.get_length()
	if length <= 0:
		file.close()
		return _failure("存档文件为空，无法读取。", ERR_FILE_CORRUPT)
	if length > MAX_MANIFEST_BYTES:
		file.close()
		return _failure("存档清单超过大小上限（%d 字节）。" % MAX_MANIFEST_BYTES,
			ERR_FILE_CORRUPT)
	var bytes := file.get_buffer(int(length))
	file.close()
	if bytes.size() != int(length):
		return _failure("存档文件读取不完整。", ERR_FILE_CORRUPT)

	var parsed: Variant = JSON.parse_string(bytes.get_string_from_utf8())
	if not (parsed is Dictionary):
		return _failure("存档清单损坏，无法解析。", ERR_FILE_CORRUPT)
	var manifest: Dictionary = parsed
	var format_value: Variant = manifest.get("format")
	var format_type := typeof(format_value)
	if (format_type != TYPE_INT and format_type != TYPE_FLOAT) \
			or float(format_value) != float(MANIFEST_FORMAT):
		return _failure("存档清单版本不受支持。", ERR_FILE_CORRUPT)
	var global_value: Variant = manifest.get("global")
	var global_hash_value: Variant = manifest.get("global_sha256")
	var chunks_value: Variant = manifest.get("chunks")
	if not (global_value is String) or not (global_hash_value is String) \
			or not (chunks_value is Array):
		return _failure("存档清单缺少必要字段。", ERR_FILE_CORRUPT)
	var global_b64: String = global_value
	var global_hash: String = global_hash_value
	if not _is_hash_name(global_hash):
		return _failure("存档清单全局哈希无效。", ERR_FILE_CORRUPT)
	var global_snapshot := Marshalls.base64_to_raw(global_b64)
	if global_snapshot.is_empty() or global_snapshot.size() > max_global:
		return _failure("全局快照为空或超过大小上限（%d 字节）。" % max_global,
			ERR_FILE_CORRUPT)
	if Marshalls.raw_to_base64(global_snapshot) != global_b64:
		return _failure("全局快照编码损坏。", ERR_FILE_CORRUPT)
	if not _valid_snapshot(global_snapshot):
		return _failure("全局快照格式无效。", ERR_FILE_CORRUPT)
	var actual_global_hash := sha256_hex(global_snapshot)
	if actual_global_hash.is_empty() or actual_global_hash != global_hash:
		return _failure("全局快照校验和不匹配。", ERR_FILE_CORRUPT)

	var raw_hashes: Array = chunks_value
	if raw_hashes.size() > max_chunks:
		return _failure("存档区块数量超过上限（%d）。" % max_chunks,
			ERR_FILE_CORRUPT)
	var chunks_dir := chunk_directory(path)
	var chunks: Array = []
	var total_bytes := 8 + 4 + global_snapshot.size() + 4
	if total_bytes > max_package:
		return _failure("存档包超过大小上限（%d 字节）。" % max_package,
			ERR_FILE_CORRUPT)
	for raw_hash in raw_hashes:
		if not (raw_hash is String):
			return _failure("存档区块哈希无效。", ERR_FILE_CORRUPT)
		var chunk_hash: String = raw_hash
		if not _is_hash_name(chunk_hash):
			return _failure("存档区块哈希无效。", ERR_FILE_CORRUPT)
		var chunk_path := chunks_dir.path_join(chunk_hash)
		var chunk_file := FileAccess.open(chunk_path, FileAccess.READ)
		if chunk_file == null:
			return _failure("存档区块缺失或无法读取。", ERR_FILE_CORRUPT)
		var chunk_length := chunk_file.get_length()
		if chunk_length <= 0 or chunk_length > max_chunk:
			chunk_file.close()
			return _failure("存档区块为空或超过大小上限（%d 字节）。" % max_chunk,
				ERR_FILE_CORRUPT)
		total_bytes += 4 + chunk_length
		if total_bytes > max_package:
			chunk_file.close()
			return _failure("存档包超过大小上限（%d 字节）。" % max_package,
				ERR_FILE_CORRUPT)
		var chunk_bytes := chunk_file.get_buffer(int(chunk_length))
		chunk_file.close()
		if chunk_bytes.size() != int(chunk_length):
			return _failure("存档区块读取不完整。", ERR_FILE_CORRUPT)
		var actual_chunk_hash := sha256_hex(chunk_bytes)
		if actual_chunk_hash.is_empty() or actual_chunk_hash != chunk_hash:
			return _failure("存档区块校验和不匹配。", ERR_FILE_CORRUPT)
		chunks.append(chunk_bytes)
	return build_package(global_snapshot, chunks)


## 把全局快照与有序区块编码成完整包；执行与读取相同的严格限额检查。
static func build_package(global_snapshot: PackedByteArray, chunks: Array) -> Dictionary:
	var c := get_contract()
	if not bool(c.get("ok", false)):
		return c
	var package_magic: String = c["package_magic"]
	var max_chunks: int = c["max_chunks"]
	var max_chunk: int = c["max_chunk_bytes"]
	var max_package: int = c["max_package_bytes"]
	if not _valid_snapshot(global_snapshot):
		return _failure("全局快照格式无效或超过大小上限。", ERR_FILE_CORRUPT)
	if chunks.size() > max_chunks:
		return _failure("存档区块数量超过上限（%d）。" % max_chunks,
			ERR_FILE_CORRUPT)
	var total := 8 + 4 + global_snapshot.size() + 4
	for raw_chunk in chunks:
		if not (raw_chunk is PackedByteArray):
			return _failure("存档区块格式无效。", ERR_FILE_CORRUPT)
		var chunk: PackedByteArray = raw_chunk
		if chunk.is_empty() or chunk.size() > max_chunk:
			return _failure("存档区块为空或超过大小上限（%d 字节）。" % max_chunk,
				ERR_FILE_CORRUPT)
		total += 4 + chunk.size()
		if total > max_package:
			return _failure("存档包超过大小上限（%d 字节）。" % max_package,
				ERR_FILE_CORRUPT)
	if total > max_package:
		return _failure("存档包超过大小上限（%d 字节）。" % max_package,
			ERR_FILE_CORRUPT)
	var out := PackedByteArray()
	out.append_array(package_magic.to_ascii_buffer())
	_append_u32_le(out, global_snapshot.size())
	out.append_array(global_snapshot)
	_append_u32_le(out, chunks.size())
	for raw_chunk in chunks:
		var chunk: PackedByteArray = raw_chunk
		_append_u32_le(out, chunk.size())
		out.append_array(chunk)
	return {"ok": true, "data": out, "error": "", "error_code": OK}


## 解析并校验完整包，只拆成全局快照与区块列表（不访问磁盘）。
static func parse_package(data: PackedByteArray) -> Dictionary:
	var c := get_contract()
	if not bool(c.get("ok", false)):
		return c
	var package_magic: String = c["package_magic"]
	var max_global: int = c["max_global_bytes"]
	var max_chunks: int = c["max_chunks"]
	var max_chunk: int = c["max_chunk_bytes"]
	var max_package: int = c["max_package_bytes"]
	if data.is_empty():
		return _failure("存档包为空。", ERR_FILE_CORRUPT)
	if data.size() > max_package:
		return _failure("存档包超过大小上限（%d 字节）。" % max_package,
			ERR_FILE_CORRUPT)
	if data.size() < 8 or data.slice(0, 8).get_string_from_ascii() != package_magic:
		return _failure("存档包魔数无效。", ERR_FILE_CORRUPT)
	var offset := 8
	if offset + 4 > data.size():
		return _failure("存档包被截断。", ERR_FILE_CORRUPT)
	var global_length := data.decode_u32(offset)
	offset += 4
	if global_length == 0 or global_length > max_global:
		return _failure("全局快照为空或超过大小上限（%d 字节）。" % max_global,
			ERR_FILE_CORRUPT)
	if offset + global_length > data.size():
		return _failure("存档包被截断。", ERR_FILE_CORRUPT)
	var global_snapshot := data.slice(offset, offset + global_length)
	if not _valid_snapshot(global_snapshot):
		return _failure("全局快照格式无效。", ERR_FILE_CORRUPT)
	offset += global_length
	if offset + 4 > data.size():
		return _failure("存档包被截断。", ERR_FILE_CORRUPT)
	var chunk_count := data.decode_u32(offset)
	offset += 4
	if chunk_count > max_chunks:
		return _failure("存档区块数量超过上限（%d）。" % max_chunks,
			ERR_FILE_CORRUPT)
	var chunks: Array = []
	for _index in chunk_count:
		if offset + 4 > data.size():
			return _failure("存档包被截断。", ERR_FILE_CORRUPT)
		var chunk_length := data.decode_u32(offset)
		offset += 4
		if chunk_length == 0 or chunk_length > max_chunk:
			return _failure("存档区块为空或超过大小上限（%d 字节）。" % max_chunk,
				ERR_FILE_CORRUPT)
		if offset + chunk_length > data.size():
			return _failure("存档包被截断。", ERR_FILE_CORRUPT)
		chunks.append(data.slice(offset, offset + chunk_length))
		offset += chunk_length
	if offset != data.size():
		return _failure("存档包尾部存在多余字节。", ERR_FILE_CORRUPT)
	return {"ok": true, "global": global_snapshot, "chunks": chunks,
		"error": "", "error_code": OK}


static func sha256_hex(data: PackedByteArray) -> String:
	var context := HashingContext.new()
	if context.start(HashingContext.HASH_SHA256) != OK:
		return ""
	if context.update(data) != OK:
		return ""
	return context.finish().hex_encode()


static func _valid_snapshot(bytes: PackedByteArray) -> bool:
	var c := get_contract()
	if not bool(c.get("ok", false)):
		return false
	var max_global: int = c["max_global_bytes"]
	var snapshot_magic: String = c["snapshot_magic"]
	var snapshot_version: int = c["snapshot_version"]
	return bytes.size() >= 18 and bytes.size() <= max_global \
		and bytes.slice(0, 8).get_string_from_ascii() == snapshot_magic \
		and (int(bytes[8]) | (int(bytes[9]) << 8)) == snapshot_version


static func _append_u32_le(buffer: PackedByteArray, value: int) -> void:
	buffer.append(value & 0xFF)
	buffer.append((value >> 8) & 0xFF)
	buffer.append((value >> 16) & 0xFF)
	buffer.append((value >> 24) & 0xFF)


static func _is_hash_name(name: String) -> bool:
	if name.length() != 64:
		return false
	for index in 64:
		var code := name.unicode_at(index)
		if not ((code >= 48 and code <= 57) or (code >= 97 and code <= 102)):
			return false
	return true


static func _existing_chunk_matches(path: String, expected: PackedByteArray) -> bool:
	var file := FileAccess.open(path, FileAccess.READ)
	if file == null:
		return false
	var length := file.get_length()
	if length != expected.size():
		file.close()
		return false
	var matches := true
	if length > 0:
		matches = file.get_buffer(int(length)) == expected
	file.close()
	return matches


static func _write_atomic(path: String, bytes: PackedByteArray) -> Error:
	var temp := "%s.%d.%d.tmp" % [path, OS.get_process_id(), Time.get_ticks_usec()]
	var file := FileAccess.open(temp, FileAccess.WRITE)
	if file == null:
		return FileAccess.get_open_error()
	var written := true
	if not bytes.is_empty():
		written = file.store_buffer(bytes)
	file.flush()
	var status := file.get_error()
	file.close()
	if not written or status != OK:
		DirAccess.remove_absolute(temp)
		return ERR_FILE_CANT_WRITE
	status = DirAccess.rename_absolute(temp, path)
	if status != OK:
		DirAccess.remove_absolute(temp)
	return status


static func _cleanup_unreferenced_chunks(chunks_dir: String, referenced: Dictionary) -> void:
	if not DirAccess.dir_exists_absolute(ProjectSettings.globalize_path(chunks_dir)):
		return
	for file in DirAccess.get_files_at(chunks_dir):
		if not _is_hash_name(file) or referenced.has(file):
			continue
		DirAccess.remove_absolute(ProjectSettings.globalize_path(
			chunks_dir.path_join(file)))


static func _failure(message: String, code: Error) -> Dictionary:
	return {"ok": false, "error": message, "error_code": code}
