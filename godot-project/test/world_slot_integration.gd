extends SceneTree
## 真实扩展的建档 / 读档集成探针。
##
## 覆盖：两个存档各自保存不同的插件组合与世界参数，交替打开时互不串味；参数越界
## 时读档拒绝；重复建档被拒绝且不改写原存档；缺包时拒绝读取且不动原档；非世界
## 参数在请求阶段就被拒绝。
##
## 内置 mod 目前没有声明任何参数，所以这里的真实参数来自一个临时目录包：探针在
## 隔离的用户数据目录里写 \`mods/probe_knobs/mod.json\`，验证「勾选插件 → 填参数
## → 落盘 → 按存档恢复」整条链路。
##
## 运行（隔离用户数据目录）：
##   D=$(mktemp -d); XDG_DATA_HOME=$D /path/to/godot --headless \
##     --path godot-project --script res://test/world_slot_integration.gd
## 需要 godot-project/bin/debug 下已构建 GDExtension（会真实启动 Bevy 后端）。

const START_TIMEOUT_MS := 90000
const PACKAGE_ID := "probe_knobs"
const PACKAGE_KEY := "probe_knobs.speed"

var manager: Node
var _base := ""
var _started := false
var _stopped := 0
var _error_code := ""
var _error_message := ""
var _checks := 0
var _failures := 0


func _initialize() -> void:
	call_deferred("run")


func run() -> void:
	manager = ClassDB.instantiate("BevyAppManager")
	if manager == null:
		push_error("[world_slot] 无法实例化 BevyAppManager（扩展未构建或未启用）")
		quit(1)
		return
	root.add_child(manager)
	manager.connect("bev_started", _on_started)
	manager.connect("bev_stopped", _on_stopped)
	manager.connect("bev_error", _on_error)

	var base := ProjectSettings.globalize_path("user://slot_probe_%s_%s" % [
		OS.get_process_id(), Time.get_ticks_usec()])
	_base = base
	var slot_a := base.path_join("A")
	var slot_b := base.path_join("B")
	var mod_root := base.path_join("mods")
	var package_dir := mod_root.path_join(PACKAGE_ID)
	if DirAccess.make_dir_recursive_absolute(package_dir) != OK:
		_fail("无法创建测试包目录")
		_finish()
		return
	_write_package(package_dir.path_join("mod.json"), 9)
	if not _expect_ok(manager.scan_mod_packages(mod_root), "扫描测试包"):
		_finish()
		return

	# A 用默认 profile；B 去掉一个可选插件（prediction 无人依赖），两份存档的
	# 装配序列因此不同。读档若偷偷回落到「当前默认选择」，B 必然装配顺序不符。
	var selection_a := PackedStringArray()
	var droppable := false
	var has_package := false
	for option in manager.get_world_plugin_options():
		if option.required or option.selected_by_default:
			selection_a.append(String(option.id))
		if String(option.id) == "prediction" and not bool(option.required):
			droppable = true
		if String(option.id) == "package:" + PACKAGE_ID:
			has_package = true
	if not droppable or not selection_a.has("prediction"):
		_fail("prediction 不是可选插件，无法构造两个不同 profile")
		_finish()
		return
	_check(has_package, "可用插件列表里出现目录包")
	selection_a.append("package:" + PACKAGE_ID)
	var selection_b := selection_a.duplicate()
	selection_b.remove_at(selection_b.find("prediction"))

	var params_a := _world_params(selection_a)
	var params_b := _world_params(selection_b)
	params_b[PACKAGE_KEY] = 7

	# 1) 世界参数必须真的来自所选包：勾上才出现，未勾选不贡献。
	var entry: Variant = _find_entry(manager.get_world_param_schema(selection_a), PACKAGE_KEY)
	_check(entry != null, "建档 schema 含包声明的世界参数")
	if entry != null:
		_check(int(entry.get("default", -1)) == 3 and int(entry.get("min", -1)) == 1
			and int(entry.get("max", -1)) == 9, "包参数按声明暴露 min / max / default")
	var without_package := selection_a.duplicate()
	without_package.remove_at(without_package.find("package:" + PACKAGE_ID))
	_check(_find_entry(manager.get_world_param_schema(without_package), PACKAGE_KEY) == null,
		"未勾选的包不贡献世界参数")

	# 2) 越界的参数值在请求阶段就拒绝，不启动后端。
	_started = false
	_error_code = ""
	var out_of_range: Dictionary = manager.create_bevy_world(
		60, 60, base.path_join("OutOfRange"), selection_a, {PACKAGE_KEY: 99})
	_check(not bool(out_of_range.get("ok", false)), "超范围的世界参数被拒绝")
	_check(_first_error_code(out_of_range) == "param.out_of_range",
		"超范围参数报 param.out_of_range（实际 %s）" % _first_error_code(out_of_range))
	_check(not _started, "超范围参数没有启动后端")

	# 3) 建档 A：基础 profile，参数取默认值；建档 B：少一个插件、参数 7。
	var created: Dictionary = manager.create_bevy_world(60, 60, slot_a, selection_a, params_a)
	if not _expect_ok(created, "建档 A"):
		_finish()
		return
	if not await _wait_started():
		_fail("建档 A 未启动：%s %s" % [_error_code, _error_message])
		_finish()
		return
	_stop()

	created = manager.create_bevy_world(60, 60, slot_b, selection_b, params_b)
	if not _expect_ok(created, "建档 B"):
		_finish()
		return
	if not await _wait_started():
		_fail("建档 B 未启动：%s %s" % [_error_code, _error_message])
		_finish()
		return
	_stop()

	var meta_a := _read_meta(slot_a)
	var meta_b := _read_meta(slot_b)
	_check(not meta_a.is_empty(), "建档后 A 写出 world.meta")
	_check(not meta_b.is_empty(), "建档后 B 写出 world.meta")
	_check(meta_a != meta_b, "A / B 的存档内容不同（插件组合与参数已落盘）")

	# 4) 交替读档：先 B 后 A，两次都必须按各自存档装配。
	if not await _load(slot_b, "读档 B（首次）"):
		_finish()
		return
	if not await _load(slot_a, "读档 A（另一份 profile）"):
		_finish()
		return
	if not await _load(slot_b, "读档 B（再次）"):
		_finish()
		return
	# 读档会正常保存退出（tick / body 变化），所以这里比对的是「两份存档仍各自
	# 不同」，而不是字节不变：若读档把 A 的配置写进了 B，下一轮读档就会装配失败。
	_check(_read_meta(slot_a) != _read_meta(slot_b), "三次读档后 A / B 的配置仍各自不同")

	# 5) 参数确实随存档恢复：把包声明收紧到 1..5，B 里存的是 7，读档必须拒绝。
	_write_package(package_dir.path_join("mod.json"), 5)
	_check(bool(manager.scan_mod_packages(mod_root).get("ok", false)), "重扫收紧后的包")
	_started = false
	_error_code = ""
	manager.load_bevy_world(60, 60, slot_b)
	var narrowed := await _wait_error_or_start()
	_check(narrowed and not _started, "存档参数超出当前声明时读档被拒绝")
	_check(_error_code == "save.param",
		"越界读档报 save.param（实际 %s: %s）" % [_error_code, _error_message])
	if narrowed:
		manager.stop_bevy()

	_write_package(package_dir.path_join("mod.json"), 9)
	_check(bool(manager.scan_mod_packages(mod_root).get("ok", false)), "恢复包声明")
	if not await _load(slot_b, "读档 B（声明恢复后）"):
		_finish()
		return

	# 6) 已存在的目录不能再建档：必须报错，且不启动、不覆盖。
	_started = false
	_error_code = ""
	var before_duplicate := _read_meta(slot_a)
	var duplicate: Dictionary = manager.create_bevy_world(60, 60, slot_a, selection_a, params_a)
	_check(bool(duplicate.get("ok", false)), "重复建档的请求被接受（错误由后端异步回报）")
	var rejected := await _wait_error_or_start()
	_check(not _started, "重复建档没有启动新世界")
	_check(_error_code == "save.slot_exists",
		"重复建档报 save.slot_exists（实际 %s: %s）" % [_error_code, _error_message])
	_check(_read_meta(slot_a) == before_duplicate, "重复建档没有改写 A 的 world.meta")
	if rejected:
		manager.stop_bevy()

	# 7) 非世界参数在请求阶段就拒绝，不启动后端。
	_started = false
	_error_code = ""
	var invalid: Dictionary = manager.create_bevy_world(
		60, 60, base.path_join("C"), selection_a, {"bogus.key": 1})
	_check(not bool(invalid.get("ok", false)), "非法参数键被拒绝")
	_check(not Array(invalid.get("errors", [])).is_empty(), "非法参数键返回了错误码")
	_check(not _started, "非法参数没有启动后端")

	# 8) 缺失包：拒绝读取，且不改写原档。放在最后，因为它会删掉测试包。
	var before_missing := _read_meta(slot_b)
	DirAccess.remove_absolute(package_dir.path_join("mod.json"))
	DirAccess.remove_absolute(package_dir)
	_check(bool(manager.scan_mod_packages(mod_root).get("ok", false)), "删除包后重扫为空")
	_started = false
	_error_code = ""
	manager.load_bevy_world(60, 60, slot_b)
	var missing := await _wait_error_or_start()
	_check(missing and not _started, "缺包时读档被拒绝")
	_check(_error_code == "save.missing_mod",
		"缺包报 save.missing_mod（实际 %s）" % _error_code)
	if missing:
		manager.stop_bevy()
	_check(_read_meta(slot_b) == before_missing, "缺包没有改写 B 的 world.meta")

	_finish()


func _on_started() -> void:
	_started = true


func _on_stopped(code: int) -> void:
	_stopped = code


func _on_error(code: String, message: String) -> void:
	_error_code = code
	_error_message = message


## 最小目录包：一个 World 作用域的 int 参数，用于验证参数全链路。
func _write_package(path: String, max_value: int) -> void:
	var text := ('{"id":"%s","version":1,"engine_api":1,"params":[' +
		'{"key":"speed","type":{"kind":"int","min":1,"max":%d,"step":1},' +
		'"default":3,"scope":"world","group":"probe"}]}') % [PACKAGE_ID, max_value]
	var file := FileAccess.open(path, FileAccess.WRITE)
	if file == null:
		_fail("无法写入测试包清单 %s" % path)
		return
	file.store_string(text)
	file.close()


func _world_params(selection: PackedStringArray) -> Dictionary:
	var schema: Dictionary = manager.get_world_param_schema(selection)
	_check(bool(schema.get("ok", false)), "参数 schema 可用：%s" % [schema.get("errors", [])])
	var params := {}
	for entry in schema.get("schema", []):
		params[entry.key] = entry.default
	return params


func _find_entry(schema: Dictionary, key: String) -> Variant:
	for entry in schema.get("schema", []):
		if String(entry.get("key", "")) == key:
			return entry
	return null


func _first_error_code(result: Dictionary) -> String:
	var errors := Array(result.get("errors", []))
	if errors.is_empty() or not errors[0] is Dictionary:
		return ""
	return String(errors[0].get("code", ""))


func _load(slot: String, label: String) -> bool:
	_started = false
	_error_code = ""
	var result: Dictionary = manager.load_bevy_world(60, 60, slot)
	if not _expect_ok(result, label):
		return false
	if not await _wait_started():
		_fail("%s 未启动：%s %s" % [label, _error_code, _error_message])
		return false
	_stop()
	return true


func _stop() -> void:
	_stopped = 0
	manager.stop_bevy()
	_started = false


func _read_meta(slot: String) -> PackedByteArray:
	var path := slot.path_join("world.meta")
	if not FileAccess.file_exists(path):
		return PackedByteArray()
	return FileAccess.get_file_as_bytes(path)


func _expect_ok(result: Dictionary, label: String) -> bool:
	var ok := bool(result.get("ok", false))
	_check(ok, "%s 请求被接受：%s" % [label, result.get("errors", [])])
	return ok


func _wait_started() -> bool:
	var deadline := Time.get_ticks_msec() + START_TIMEOUT_MS
	while not _started and _error_code.is_empty() and Time.get_ticks_msec() < deadline:
		await process_frame
	return _started


func _wait_error_or_start() -> bool:
	var deadline := Time.get_ticks_msec() + START_TIMEOUT_MS
	while not _started and _error_code.is_empty() and Time.get_ticks_msec() < deadline:
		await process_frame
	return not _error_code.is_empty()


## 清理探针自己建的临时目录（用户数据目录里不留垃圾）。
func _remove_tree(path: String) -> void:
	if path.is_empty() or not DirAccess.dir_exists_absolute(path):
		return
	for name in DirAccess.get_directories_at(path):
		_remove_tree(path.path_join(name))
	for name in DirAccess.get_files_at(path):
		DirAccess.remove_absolute(path.path_join(name))
	DirAccess.remove_absolute(path)


func _check(condition: bool, label: String) -> void:
	_checks += 1
	if condition:
		print("[world_slot] ok   ", label)
	else:
		_failures += 1
		print("[world_slot] FAIL ", label)


func _fail(message: String) -> void:
	_failures += 1
	push_error("[world_slot] " + message)
	print("[world_slot] FAIL ", message)


func _finish() -> void:
	if manager != null:
		manager.stop_bevy()
	_remove_tree(_base)
	print("[world_slot] checks=%d failures=%d" % [_checks, _failures])
	quit(0 if _failures == 0 else 1)
