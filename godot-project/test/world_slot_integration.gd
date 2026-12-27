extends SceneTree
## 真实扩展的建档 / 读档集成探针。
##
## 建档只列出可选玩法包，不暴露引擎 profile；参数 schema 只包含世界参数，
## 未选的包不贡献参数。A 不选包，B 选包并冻结参数 7；交替读档只需要存档路径。
## 同时验证参数越界 / 非法键、重复建档、收紧参数范围与缺包时的拒绝行为。
##
## 探针在隔离的用户数据目录里写 mods/probe_knobs/mod.json，验证
## 「勾选玩法包 → 填参数 → 落盘 → 按存档恢复」整条链路。
##
## 运行（隔离用户数据目录）：
##   D=$(mktemp -d); XDG_DATA_HOME=$D /path/to/godot --headless \
##     --path godot-project --script res://test/world_slot_integration.gd
## 需要 godot-project/bin/debug 下已构建 GDExtension（会真实启动 Bevy 后端）。

const START_TIMEOUT_MS := 90000
const LAUNCHER := preload("res://ui/world/world_launcher.gd")
const PACKAGE_ID := "probe_knobs"
const PACKAGE_OPTION := "package:" + PACKAGE_ID
const PACKAGE_KEY := PACKAGE_ID + ".speed"
const PACKAGE_DEBUG_KEY := PACKAGE_ID + ".debug_flag"
const FROZEN_SPEED := 7

var manager: Node
var _base := ""
var _started := false
var _stop_codes: Array[int] = []
var _last_session := 0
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

	# 隔离目录只安装了这个包；底层 profile 插件不是可选项。
	var catalog: Array = manager.get_world_plugin_options()
	_check(catalog.size() == 1, "建档目录只列出已扫描的测试包（实际 %s）" % [catalog])
	for option: Dictionary in catalog:
		_check(option.get("id") == PACKAGE_OPTION and option.get("kind") == "package",
			"建档选项使用 package:<id> 且 kind 为 package（实际 %s）" % [option])

	var selection_a := PackedStringArray()
	var selection_b := PackedStringArray([PACKAGE_OPTION])

	# 1) 不选包时 schema 仍有效；只向选包的世界暴露该包的世界参数。
	var schema_a: Dictionary = manager.get_world_param_schema(selection_a)
	var schema_b: Dictionary = manager.get_world_param_schema(selection_b)
	if not _expect_ok(schema_a, "基础世界 schema") or not _expect_ok(schema_b, "选包世界 schema"):
		_finish()
		return
	_check(_find_entry(schema_a, PACKAGE_KEY) == null
		and _find_entry(schema_a, PACKAGE_DEBUG_KEY) == null, "未选的包不贡献参数")
	var entry: Variant = _find_entry(schema_b, PACKAGE_KEY)
	_check(entry != null, "选包后的建档 schema 含包声明的世界参数")
	if entry != null:
		_check(entry.get("scope") == "world" and int(entry.get("default", -1)) == 3
			and int(entry.get("min", -1)) == 1 and int(entry.get("max", -1)) == 9,
			"世界参数按声明暴露 min / max / default")
	_check(_find_entry(manager.get_param_schema(), PACKAGE_DEBUG_KEY) != null,
		"完整 schema 含测试包的调试参数")
	_check(_find_entry(schema_b, PACKAGE_DEBUG_KEY) == null, "建档 schema 不暴露调试参数")

	# 2) 越界的参数值在请求阶段就拒绝，不启动后端。
	_started = false
	_error_code = ""
	var out_of_range: Dictionary = manager.create_bevy_world(
		60, 60, base.path_join("OutOfRange"), selection_b, {PACKAGE_KEY: 99})
	_check(not bool(out_of_range.get("ok", false)), "超范围的世界参数被拒绝")
	_check(_first_error_code(out_of_range) == "param.out_of_range",
		"超范围参数报 param.out_of_range（实际 %s）" % _first_error_code(out_of_range))
	_check(not _started, "超范围参数没有启动后端")

	# 3) A 不选包，自动使用基础 profile；B 只选测试包并冻结数值 7。
	var created: Dictionary = manager.create_bevy_world(60, 60, slot_a, selection_a, {})
	if not _expect_ok(created, "建档 A"):
		_finish()
		return
	if not await _wait_started():
		_fail("建档 A 未启动：%s %s" % [_error_code, _error_message])
		_finish()
		return
	await _stop(true)

	created = manager.create_bevy_world(60, 60, slot_b, selection_b, {PACKAGE_KEY: FROZEN_SPEED})
	if not _expect_ok(created, "建档 B"):
		_finish()
		return
	if not await _wait_started():
		_fail("建档 B 未启动：%s %s" % [_error_code, _error_message])
		_finish()
		return
	await _stop()

	var meta_a := _read_meta(slot_a)
	_check(meta_a.size() >= 10 and meta_a.decode_u16(8) == 3,
		"普通建档即使未开饥饿也写出 v3 冻结规则与调度图")
	_check(not _read_meta(slot_b).is_empty(), "建档后 B 写出 world.meta")
	var basic_config := preload("res://ui/world/world_copy_config.gd").new()
	_check(basic_config.read_slot(manager, slot_a).is_empty(),
		"普通建档可复制冻结规则配置")
	_check(basic_config.rules.get("enabled") == false
		and basic_config.rules.get("interval_ticks") == 60
		and basic_config.rules.get("damage_amount") == 1,
		"普通建档冻结死亡规则且默认关闭饥饿")
	await _copy_draft(slot_b, "EditedB",
		{"enabled": false, "interval_ticks": 60, "damage_amount": 1})

	# 4) 交替读档，只传存档路径；包选择与世界参数随各自存档恢复。
	if not await _load(slot_b, "读档 B（首次）"):
		_finish()
		return
	if not await _load(slot_a, "读档 A（无玩法包）"):
		_finish()
		return

	# 5) 冻结值 7：上限 6 时拒绝，放宽到 7 时恢复。包默认值仍是 3。
	_write_package(package_dir.path_join("mod.json"), FROZEN_SPEED - 1)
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

	_write_package(package_dir.path_join("mod.json"), FROZEN_SPEED)
	_check(bool(manager.scan_mod_packages(mod_root).get("ok", false)), "重扫允许冻结值的包")
	if not await _load(slot_b, "读档 B（参数上限等于冻结值）"):
		_finish()
		return

	# 6) 已存在的目录不能再建档：必须报错，且不启动、不覆盖。
	_started = false
	_error_code = ""
	var before_duplicate := _read_meta(slot_a)
	var duplicate: Dictionary = manager.create_bevy_world(60, 60, slot_a, selection_a, {})
	_check(bool(duplicate.get("ok", false)), "重复建档的请求被接受（错误由后端异步回报）")
	var rejected := await _wait_error_or_start()
	_check(not _started, "重复建档没有启动新世界")
	_check(_error_code == "save.slot_exists",
		"重复建档报 save.slot_exists（实际 %s: %s）" % [_error_code, _error_message])
	_check(_read_meta(slot_a) == before_duplicate, "重复建档没有改写 A 的 world.meta")
	if rejected:
		manager.stop_bevy()

	# 7) 未知键和已选包的调试参数都不是建档可写的世界参数。
	_started = false
	_error_code = ""
	for key: String in ["bogus.key", PACKAGE_DEBUG_KEY]:
		var invalid: Dictionary = manager.create_bevy_world(
			60, 60, base.path_join("InvalidParams"), selection_b, {key: 1})
		_check(not bool(invalid.get("ok", false)), "非法参数键被拒绝：%s" % key)
		_check(_first_error_code(invalid) == "param.unknown_key",
			"非法参数键 %s 报 param.unknown_key（实际 %s）" % [key, _first_error_code(invalid)])
	_check(not _started, "非法参数没有启动后端")

	# 8) 缺失包：拒绝读取，且不改写原档。放在最后，因为它会删掉测试包。
	var before_missing := _read_meta(slot_b)
	DirAccess.remove_absolute(package_dir.path_join("mod.json"))
	DirAccess.remove_absolute(package_dir)
	_check(bool(manager.scan_mod_packages(mod_root).get("ok", false)), "删除包后重扫成功")
	var empty_catalog: Array = manager.get_world_plugin_options()
	_check(empty_catalog.is_empty(), "没有安装玩法包时建档目录为空")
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
	await _load(slot_a, "读档 A（删除未启用的包后仍可读取）")
	await _survival_roundtrip(base.path_join("Survival"), slot_a)

	_finish()


func _survival_roundtrip(slot: String, other_slot: String) -> void:
	var selection := PackedStringArray()
	var preview: Dictionary = manager.preview_bevy_survival(selection)
	_check(preview.get("ok", false) and int(preview.get("rules", 0)) >= 2
		and int(preview.get("batches", 0)) > 0
		and String(preview.get("fingerprint", "")).length() == 64, "生存预览返回规则、批次和指纹")
	var options := {"enabled": true, "interval_ticks": 29, "damage_amount": 7}
	var custom: Dictionary = manager.preview_bevy_survival_with_options(selection, options)
	_check(custom.get("ok", false) and custom.get("fingerprint") != preview.get("fingerprint"),
		"建档覆盖改变规则指纹")
	var values := {}
	for field in custom.get("fields", []):
		if field.rule == "core:starvation":
			values[field.key] = bool(field.value) if field.key == "enabled" else field.value
			_check(field.origin == "建档配置", "预览显示最终覆盖来源：%s" % field.key)
	_check(values == options, "预览显示最终建档值")
	for invalid in [{"enabled": 1}, {"interval_ticks": 1.0}, {"interval_ticks": 0},
			{"damage_amount": 2147483648}, {"damage_amount": null}, {"unknown": 1}]:
		var error: Dictionary = manager.preview_bevy_survival_with_options(selection, invalid)
		_check(not error.get("ok", true) and String(error.get("message", "")).contains(invalid.keys()[0]),
			"预览定位非法字段：%s" % [invalid])
		var refused: Dictionary = manager.create_bevy_survival_world_with_options(60, 60, slot, selection, {}, invalid)
		_check(_first_error_code(refused) == "world.rules", "建档拒绝非法字段：%s" % [invalid])
	_check(not DirAccess.dir_exists_absolute(slot), "预览和非法请求不占用存档目录")
	_started = false
	_error_code = ""
	if not _expect_ok(manager.create_bevy_survival_world_with_options(60, 60, slot, selection, {}, options), "生存建档"):
		return
	if not await _wait_started():
		_fail("生存建档未启动：%s %s" % [_error_code, _error_message])
		return
	var current := int(manager.presentation_diagnostics().get("session", 0))
	_started = false
	manager.load_bevy_world(60, 60, slot)
	var busy := await _wait_error_or_start()
	_check(busy and _error_code == "save.slot_in_use" and manager.is_bevy_running()
		and manager.presentation_diagnostics().get("session") == current, "同档候选被拒后保留原会话")
	_error_code = ""
	_started = false
	manager.load_bevy_world(60, 60, other_slot)
	if not await _wait_started():
		_fail("切换到旧档失败：%s %s" % [_error_code, _error_message])
		return
	_check(int(manager.presentation_diagnostics().get("session", 0)) > current, "候选就绪后切换会话")
	await _stop()
	var saved := _read_meta(slot)
	_check(saved.size() >= 10 and saved.decode_u16(8) == 3, "生存建档写出 v3")
	await _copy_draft(slot, "EditedSurvival", options)
	_error_code = ""
	manager.load_bevy_world(30, 60, slot)
	var rejected := await _wait_error_or_start()
	_check(rejected and not _started and _error_code == "save.fixed_step_mismatch",
		"拒绝不同固定步长：%s %s" % [_error_code, _error_message])
	manager.stop_bevy()
	_check(_read_meta(slot) == saved, "步长不匹配不覆盖生存档")
	await _load(slot, "按原步长恢复生存档")


func _copy_draft(source: String, name: String, rules: Dictionary) -> void:
	var before := _read_meta(source)
	var target := _base.path_join(name)
	var ui := LAUNCHER.new()
	ui.manager = manager
	ui.slot_root = _base
	ui.mod_root = _base.path_join("mods")
	root.add_child(ui)
	ui._slots.select(ui._slot_paths.find(source))
	ui._copy.pressed.emit()
	_check(ui.is_creating() and ui._columns.visible and not ui._panel.apply_button().disabled
		and not manager.is_bevy_running() and not DirAccess.dir_exists_absolute(target),
		"复制配置只打开可编辑草稿：%s" % ui._error.text)
	if not ui.is_creating() or not ui._columns.visible:
		ui.free()
		return
	if rules.is_empty():
		_check(ui._selection() == PackedStringArray([PACKAGE_OPTION])
			and ui._panel.collect_values() == {PACKAGE_KEY: FROZEN_SPEED}, "复制 v2 玩法包和世界参数")
		ui._panel.set_value(PACKAGE_KEY, 5)
	else:
		_check(ui._survival.button_pressed and ui._rule_options == rules and ui._preview.visible,
			"复制 v3 饥饿扣血最终值并重新预览")
		ui._rule_inputs.damage_amount.value = 4
	ui._name_input.text = name
	_started = false
	_error_code = ""
	ui._panel.apply_button().pressed.emit()
	var accepted := ui._busy
	_check(accepted, "复制配置后新建 %s：%s" % [name, ui._error.text])
	ui.free()
	if accepted and await _wait_started():
		await _stop()
		_check(_read_meta(source) == before, "新建 %s 未改写原档" % name)
		var config := preload("res://ui/world/world_copy_config.gd").new()
		_check(config.read_slot(manager, target).is_empty(), "新档可再次提取配置")
		if rules.is_empty():
			_check(config.params.get(PACKAGE_KEY, {}).get("value") == 5, "新档保存编辑后的世界参数")
		else:
			_check(config.rules.get("damage_amount") == 4, "新档保存编辑后的伤害值")
	elif accepted:
		_fail("新档 %s 未启动：%s %s" % [name, _error_code, _error_message])


func _on_started() -> void:
	_started = true


func _on_stopped(code: int) -> void:
	_stop_codes.append(code)


func _on_error(code: String, message: String) -> void:
	_error_code = code
	_error_message = message


## 最小目录包：世界参数用于落盘，调试参数用于验证建档过滤。
func _write_package(path: String, max_value: int) -> void:
	var text := ('{"id":"%s","version":1,"engine_api":1,"params":[' +
		'{"key":"speed","type":{"kind":"int","min":1,"max":%d,"step":1},' +
		'"default":3,"scope":"world","group":"probe"},' +
		'{"key":"debug_flag","type":{"kind":"bool"},"default":0,"scope":"debug"}]}') % [
		PACKAGE_ID, max_value]
	var file := FileAccess.open(path, FileAccess.WRITE)
	if file == null:
		_fail("无法写入测试包清单 %s" % path)
		return
	file.store_string(text)
	file.close()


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
	await _stop()
	return true


func _stop(by_request := false) -> void:
	var snapshot: Dictionary = manager.presentation_diagnostics()
	var session := int(snapshot.get("session", 0))
	_check(manager.is_bevy_running() and session > _last_session, "新会话已启动：%d" % session)
	_last_session = session
	_stop_codes.clear()
	if by_request:
		manager.request_stop()
		manager.request_stop()
	else:
		manager.stop_bevy()
		_check(not manager.is_bevy_running(), "阻塞停止已回收线程")
	var deadline := Time.get_ticks_msec() + START_TIMEOUT_MS
	while _stop_codes.is_empty() and Time.get_ticks_msec() < deadline:
		await process_frame
	await process_frame
	_check(_stop_codes == [0], "会话 %d 恰好收到一次正常停止：%s" % [session, _stop_codes])
	_check(not manager.is_bevy_running(), "停止信号后线程已回收")
	var final_snapshot: Dictionary = manager.presentation_diagnostics()
	if by_request:
		_check(final_snapshot.get("session") == session, "请求停止保留最终快照")
	else:
		_check(final_snapshot.is_empty(), "阻塞停止释放桥接快照")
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
