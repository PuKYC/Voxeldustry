extends SceneTree
## 规则诊断查询 FFI 的 headless 自检脚本（不启动后台后端）。
##
## 验证 BevyAppManager 的 set_rule_trace / get_rule_trace：
## - 默认关闭结构完整（enabled=false、默认上限、无过滤、entries 为空）；
## - 合法配置写入后能原样读回，无后端时始终无条目；
## - 非法阶段被拒绝且不修改当前配置；
## - stop_bevy 后回到默认关闭状态。
##
## 运行方式（有 Godot 的机器）：
##   godot --headless --path godot-project -s test/rule_trace_check.gd

var _checks := 0
var _failures: Array[String] = []


func _initialize() -> void:
	if not ClassDB.class_exists("BevyAppManager"):
		printerr("rule_trace_check: missing native class BevyAppManager")
		quit(1)
		return
	var manager = ClassDB.instantiate("BevyAppManager")
	if not _check(manager != null and manager.has_method("set_rule_trace")
			and manager.has_method("get_rule_trace"), "native node exposes rule trace FFI"):
		quit(1)
		return
	root.add_child(manager)

	var initial: Dictionary = manager.get_rule_trace()
	_check(initial.get("enabled", true) == false, "default trace is disabled")
	_check(int(initial.get("limit", -1)) == 4096, "default limit is 4096")
	_check(int(initial.get("subject", 0)) == -1, "default subject is unfiltered (-1)")
	_check(initial.get("rule", "x") == "", "default rule is unfiltered (empty)")
	_check(initial.get("phase", "x") == "", "default phase is unfiltered (empty)")
	var initial_entries = initial.get("entries", null)
	_check(initial_entries is Array and initial_entries.is_empty(), "default entries is empty")

	_check(not manager.set_rule_trace(true, 32, 42, "core:starvation", "bogus"),
			"invalid phase is rejected")
	var unchanged: Dictionary = manager.get_rule_trace()
	_check(unchanged.get("enabled", true) == false, "rejected phase leaves config unchanged")

	_check(manager.set_rule_trace(true, 32, 42, "core:starvation", "combat"),
			"valid filter config is accepted")
	var configured: Dictionary = manager.get_rule_trace()
	_check(configured.get("enabled", false) == true, "enabled reads back")
	_check(int(configured.get("limit", -1)) == 32, "limit reads back")
	_check(int(configured.get("subject", -1)) == 42, "subject reads back")
	_check(configured.get("rule", "") == "core:starvation", "rule reads back")
	_check(configured.get("phase", "") == "combat", "phase reads back")
	var configured_entries = configured.get("entries", null)
	_check(configured_entries is Array and configured_entries.is_empty(),
			"without a running backend there are no entries")

	_check(manager.set_rule_trace(true, -1, -1, "", ""),
			"negative limit/subject and empty filters use defaults")
	var defaults: Dictionary = manager.get_rule_trace()
	_check(int(defaults.get("limit", -1)) == 4096, "negative limit maps to default")
	_check(int(defaults.get("subject", 0)) == -1, "negative subject means unfiltered")
	_check(defaults.get("rule", "x") == "" and defaults.get("phase", "x") == "",
			"empty rule and phase mean unfiltered")

	_check(manager.set_rule_trace(true, 64, -1, "", "pre_combat"),
			"phase-only filter is accepted")
	manager.stop_bevy()
	var stopped: Dictionary = manager.get_rule_trace()
	_check(stopped.get("enabled", true) == false, "stop returns to default disabled")
	_check(int(stopped.get("limit", -1)) == 4096, "stop clears configured limit")
	_check(int(stopped.get("subject", 0)) == -1 and stopped.get("rule", "x") == ""
			and stopped.get("phase", "x") == "", "stop clears configured filters")
	var stopped_entries = stopped.get("entries", null)
	_check(stopped_entries is Array and stopped_entries.is_empty(),
			"stop keeps the shared snapshot empty")

	root.remove_child(manager)
	manager.free()
	if _failures.is_empty():
		print("rule_trace_check: %d checks passed" % _checks)
		quit(0)
	else:
		for failure in _failures:
			printerr("FAIL: %s" % failure)
		printerr("rule_trace_check: %d/%d checks failed" % [_failures.size(), _checks])
		quit(1)


func _check(condition: bool, message: String) -> bool:
	_checks += 1
	if not condition:
		_failures.append(message)
	return condition
