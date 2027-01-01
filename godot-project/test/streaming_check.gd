extends Node3D
## 纯内存流式世界 / 体素流式检查场景（对应无 save_dir 的 `start_bevy_streaming`）。
##
## 覆盖五项：世界流式启动、体素流式加载、驻留升降档、内存软上限压力、
## 显示层与统计一致。不接存档层、不写盘，也不依赖编辑块持久化。
##
## 一个场景跑完整个流程后自己退出（headless 必须这样）：
##   ./build.sh --release
##   /tmp/Godot_v4.7.2-stable_linux.arm64 --headless --path godot-project test/streaming_check.tscn
## 必须用 release 库：debug（opt-level 0）下体素网格化每块要 1 s 量级，一批 33 块
## 会撑爆单帧（实测 debug 下 222 s 只推进 11 帧、约 2.3 s 仿真），阶段全部超时。
## release 下全程约 7 s。
## stdout 里每条断言是一行 `[streaming_check] CHECK PASS|FAIL`，末尾一行
## `RESULT PASS|FAIL`；退出码 0 = 全部通过，1 = 有失败。
##
## 断言口径与原始期望的偏差（引擎语义决定，不是阈值放宽）：
## 「冷启动初始 render_groups == 0」：首个快照到 Godot 时已经过至少一个 tick
## （流式每 tick 结算 8 块），所以断言「首个快照 <= 8 且随后增长」；「秒开」
## 用首快照延迟 < 3 s 表达。
##
## 观察者协议：扩展侧只在 start_bevy_streaming 下装配 ObserverDrivenStreamingPlayer，
## 它把 Godot 推进来的 voxel observer 位置写成玩家 Transform，于是
## set_voxel_observer 既驱动 LOD 也驱动世界流式的驻留锚点。

## 出生点附近（世界原点那块），也是回程落点。
const SPAWN_POS := Vector3(7.2, 20.0, 7.2)
## 远点：离出生点 600 m，足以让出生点周围的块全部卸载。
const FAR_POS := Vector3(600.0, 80.0, 0.0)
## 内存压力测试落点：既不是出生点也不是远点。
const PRESSURE_POS := Vector3(300.0, 40.0, 300.0)
## 单个阶段的墙钟超时。release 下全过程约 7 s；给到 120 s 只是留余量的保险丝。
const PHASE_TIMEOUT_MS := 120000
## 判断「显示一致」前先给表现层一帧同步时间。
const DISPLAY_SETTLE_MS := 400

enum Phase {
	BOOT,             ## 等首个流式快照
	LOAD,             ## generated 增长、queued / pending 回落
	DISPLAY,          ## VoxelGroupNode 数 == render_groups
	FLY_OUT,          ## 推远 → 远端块卸载释放
	FLY_BACK,         ## 飞回 → 重新流式装载
	PRESSURE,         ## memory_soft_limit=0 → 升档被压住
	PRESSURE_RECOVER, ## 撤销上限 → 升档恢复
	FINISHED,
}

var _client: Node
var _mgr: Node

var _phase: int = Phase.BOOT
var _phase_started_ms: int = 0
var _started_ms: int = 0
var _last_status_ms: int = 0

var _checks: Array[String] = []
var _failures: Array[String] = []

# 各阶段的快照（用于「增量」断言，避免绝对值受世界内容影响）。
var _boot: Dictionary = {}
var _spawn: Dictionary = {}
var _far: Dictionary = {}
var _back: Dictionary = {}
var _last_deferred := -1
var _stable_since_ms := 0

var _last_generated: int = -1
var _residency_budget_contract_checked: bool = false


func _enter_tree() -> void:
	# 父节点的 _enter_tree 早于子节点的 _ready：BevyClient 的 autostart 在
	# _ready 里跑，所以这些导出必须在这里写（仿 voxel_perf.gd）。
	var client := get_node_or_null(^"BevyClient")
	if client != null:
		client.set("manager_path", ^"../BevyAppManager")
		client.set("entity_parent", ^"..")
		client.set("mode", 4) # Mode.STREAMING
		client.set("channel", 2) # PACKED_STREAMS
		client.set("autostart", true)
		client.set("enable_demo", false)


func _ready() -> void:
	_started_ms = _now()
	_client = get_node_or_null(^"BevyClient")
	_mgr = get_node_or_null(^"BevyAppManager")
	if _client == null or _mgr == null:
		push_error("[streaming_check] 场景缺少 BevyClient / BevyAppManager")
		get_tree().quit(1)
		return
	_client.connect(&"bevy_error", _on_client_error)
	_enter(Phase.BOOT)


# ───────────────────────────── 主循环 / 阶段机 ─────────────────────────────

func _process(_delta: float) -> void:
	if _phase == Phase.FINISHED:
		return
	var age_ms := _now() - _phase_started_ms
	if age_ms > _phase_timeout_ms():
		_fail("阶段 %s 超时 %d ms（现状：%s）" % [_phase_name(), age_ms, _describe()])
		_finish()
		return
	if _now() - _last_status_ms >= 2000:
		_last_status_ms = _now()
		print("[streaming_check] t=%.1fs %s %s" % [(_now() - _started_ms) / 1000.0, _phase_name(), _describe()])
	match _phase:
		Phase.BOOT: _tick_boot()
		Phase.LOAD: _tick_load()
		Phase.DISPLAY: _tick_display()
		Phase.FLY_OUT: _tick_fly_out()
		Phase.FLY_BACK: _tick_fly_back()
		Phase.PRESSURE: _tick_pressure()
		Phase.PRESSURE_RECOVER: _tick_pressure_recover()


## 世界流式（启动）：扩展已起来、流式层已装配；纯内存启动，不等存档报告。
func _tick_boot() -> void:
	var diag := _diag()
	var stream := _dict(diag, "stream")
	if stream.is_empty():
		return
	_check_residency_budget_contract(stream)
	_boot = diag
	var groups := _int(stream, "render_groups")
	var elapsed := _now() - _started_ms
	_check(elapsed < 3000, "世界启动：首个流式快照在 %d ms 内到达（秒开）" % elapsed)
	# 每 tick 结算 8 块，所以首个快照最多一批；严格 ==0 在 Godot 侧不可观测。
	_check(groups <= 8, "世界启动：首个快照 render_groups=%d <= 8（尚未铺满）" % groups)
	_enter(Phase.LOAD)


## 体素流式（加载）：generated 单调增长，队列排空，分组数比启动时多。
func _tick_load() -> void:
	var diag := _diag()
	var stream := _dict(diag, "stream")
	if stream.is_empty():
		return
	var generated := _int(stream, "generated")
	if _last_generated >= 0 and generated < _last_generated:
		_fail("体素流式：generated 回退 %d -> %d" % [_last_generated, generated])
	_last_generated = generated
	var groups := _int(stream, "render_groups")
	if groups < 8 or not _queues_empty(stream):
		return
	var boot_stream := _dict(_boot, "stream")
	var residency := _dict(diag, "residency")
	_check(generated > 0 and generated > _int(boot_stream, "generated"), "体素流式：generated %d -> %d（单调增长）" % [_int(boot_stream, "generated"), generated])
	_check(groups > _int(boot_stream, "render_groups"), "体素流式：render_groups %d -> %d（分组增长）" % [_int(boot_stream, "render_groups"), groups])
	_check(_queues_empty(stream), "体素流式：queued / pending / staged 全部回落到 0")
	_check(_int(residency, "render_chunks") > 0, "体素流式：驻留 render_chunks=%d > 0" % _int(residency, "render_chunks"))
	_enter(Phase.DISPLAY)


## 显示一致：一个 chunk 一个 VoxelGroupNode，节点数应与 render_groups 相等。
func _tick_display() -> void:
	if _now() - _phase_started_ms < DISPLAY_SETTLE_MS:
		return
	var stream := _dict(_diag(), "stream")
	if stream.is_empty():
		return
	var groups := _int(stream, "render_groups")
	var nodes := _count_voxel_groups(self)
	if nodes != groups:
		return
	_check(true, "显示一致：VoxelGroupNode %d == render_groups %d" % [nodes, groups])
	var entities := int(_client.call("entity_count"))
	_check(entities >= groups, "显示一致：entity_count=%d >= render_groups=%d（含玩家 / 相机 / 树）" % [entities, groups])
	_spawn = _diag()
	_enter(Phase.FLY_OUT)


## 驻留（卸载）：推远 → 远端块离开驻留并释放；纯内存下不落盘。
func _tick_fly_out() -> void:
	_push_observer(FAR_POS)
	var diag := _diag()
	var stream := _dict(diag, "stream")
	if stream.is_empty():
		return
	var before := _int(_dict(_spawn, "stream"), "unloaded")
	var now := _int(stream, "unloaded")
	# 卸载分批进行；等到至少一批释放完、且队列与待卸载都回落，再测试回程。
	if now - before >= 8 and _int(stream, "pending_unloads") == 0 and _queues_empty(stream):
		_far = diag
		_check(true, "驻留卸载：unloaded %d -> %d，pending_unloads 归 0" % [before, now])
		_enter(Phase.FLY_BACK)


## 驻留（回程）：飞回出生点，被卸载的块重新流式生成并装载。
func _tick_fly_back() -> void:
	_push_observer(SPAWN_POS)
	var diag := _diag()
	var stream := _dict(diag, "stream")
	if stream.is_empty():
		return
	var before := _int(_dict(_far, "stream"), "generated")
	var now := _int(stream, "generated")
	var groups := _int(stream, "render_groups")
	if now > before and groups > 0 and _queues_empty(stream) \
			and _int(_dict(diag, "residency"), "render_chunks") > 0:
		_back = diag
		_check(true, "驻留回程：generated %d -> %d（卸载后重新流式生成）" % [before, now])
		_check(_int(_dict(diag, "residency"), "render_chunks") > 0,
			"驻留回程：render_chunks 重新 > 0")
		_check(groups > 0, "驻留回程：render_groups 重新 > 0")
		_client.call("set_memory_soft_limit", 0)
		_push_observer(PRESSURE_POS)
		_enter(Phase.PRESSURE)


## 内存压力：把软上限压到 0，新区域的升档应被压住（deferred_upgrades 增长）。
func _tick_pressure() -> void:
	var diag := _diag()
	var stream := _dict(diag, "stream")
	if stream.is_empty():
		return
	var before := _int(_dict(_back, "residency"), "deferred_upgrades")
	var now := _int(_dict(diag, "residency"), "deferred_upgrades")
	if now > before:
		_last_deferred = now
		_client.call("set_memory_soft_limit", -1)
		var limit: Dictionary = _client.call("memory_soft_limit")
		_check(limit.get("override") == false, "内存压力：已撤销软上限覆盖")
		_check(true, "内存压力：memory_soft_limit=0 时 deferred_upgrades %d -> %d（升档被压住）" % [before, now])
		_enter(Phase.PRESSURE_RECOVER)


## 内存压力解除：撤销上限后新区域应升到 Render。
func _tick_pressure_recover() -> void:
	var diag := _diag()
	var stream := _dict(diag, "stream")
	var residency := _dict(diag, "residency")
	if stream.is_empty() or residency.is_empty():
		return
	# 撤销覆盖与后台 tick 并发，最后一次受限的计数可能晚于撤销才可见。
	# 要看累计数是否停止增长，不能要求它永远等于发命令前的旧快照。
	var deferred := _int(residency, "deferred_upgrades")
	if deferred < _last_deferred:
		_fail("内存压力：deferred_upgrades 回退 %d -> %d" % [_last_deferred, deferred])
		_finish()
		return
	if deferred != _last_deferred:
		_last_deferred = deferred
		_stable_since_ms = 0
	var groups := _int(stream, "render_groups")
	if groups < 8 or _int(residency, "render_chunks") == 0 or not _queues_empty(stream):
		_stable_since_ms = 0
		return
	if _stable_since_ms == 0:
		_stable_since_ms = _now()
	if _now() - _stable_since_ms >= DISPLAY_SETTLE_MS:
		_check(true, "内存压力解除：队列排空，render_groups=%d，deferred_upgrades 稳定在 %d" % [groups, deferred])
		_enter(Phase.FINISHED)
		_finish()


func _queues_empty(stream: Dictionary) -> bool:
	return stream.get("queued") == 0 and stream.get("pending") == 0 and stream.get("staged") == 0


## 驻留预算诊断契约：区分逻辑载荷 / 峰值 / 仅诊断估算 / 准入与延后计数，
## 且默认 max_residency_bytes=usize::MAX 以显式哨兵 -1 透传（不得截断成随机负数）。
func _check_residency_budget_contract(stream: Dictionary) -> void:
	if _residency_budget_contract_checked:
		return
	_residency_budget_contract_checked = true
	var keys := [
		"residency_max_bytes", "residency_used_bytes", "residency_peak_used_bytes",
		"residency_estimate_bytes", "residency_admitted", "residency_deferred",
		"residency_limit_hits",
	]
	for key in keys:
		if typeof(stream.get(key)) != TYPE_INT:
			_fail("驻留预算诊断缺少整数值：%s" % key)
			return
	var max_bytes := _int(stream, "residency_max_bytes")
	var used := _int(stream, "residency_used_bytes")
	var peak := _int(stream, "residency_peak_used_bytes")
	var estimate := _int(stream, "residency_estimate_bytes")
	var admitted := _int(stream, "residency_admitted")
	var deferred := _int(stream, "residency_deferred")
	var hits := _int(stream, "residency_limit_hits")
	_check(max_bytes == -1,
		"驻留预算：默认 max_residency_bytes=usize::MAX 透传哨兵 -1（实际 %d）" % max_bytes)
	_check(used >= 0 and peak >= used and estimate >= 0
		and admitted >= 0 and deferred >= 0 and hits >= deferred,
		"驻留预算：used=%d peak=%d estimate=%d admitted=%d deferred=%d hits=%d" % [
			used, peak, estimate, admitted, deferred, hits])


# ───────────────────────────── 工具 ─────────────────────────────

func _enter(phase: int) -> void:
	_phase = phase
	_phase_started_ms = _now()
	print("[streaming_check] ===> %s" % _phase_name())


func _phase_name() -> String:
	return str(Phase.keys()[_phase]).to_lower()


func _phase_timeout_ms() -> int:
	if _phase == Phase.BOOT:
		return 30000
	return PHASE_TIMEOUT_MS


func _now() -> int:
	return Time.get_ticks_msec()


func _diag() -> Dictionary:
	if _client == null:
		return {}
	var snap: Variant = _client.call("streaming_diagnostics")
	return snap if snap is Dictionary else {}


func _dict(source: Dictionary, key: String) -> Dictionary:
	var value: Variant = source.get(key)
	return value if value is Dictionary else {}


func _int(source: Dictionary, key: String) -> int:
	var value: Variant = source.get(key)
	if value is int or value is float:
		return int(value)
	return 0


func _push_observer(position: Vector3) -> void:
	_client.call("set_voxel_observer", position)


## 显示层实体数（脚本免崩：client 还没挂上时给 0）。
func _entity_count() -> int:
	if _client == null:
		return 0
	return int(_client.call("entity_count"))


## 统计**可见**的 VoxelGroupNode：池化回收只调 reset()（visible=false）并留在
## entity_parent 下，所以不能把不可见的旧节点算进来。
func _count_voxel_groups(root: Node) -> int:
	var total := 0
	for child in root.get_children():
		if child is VoxelGroupNode:
			if (child as Node3D).visible:
				total += 1
		total += _count_voxel_groups(child)
	return total


func _describe() -> String:
	var diag := _diag()
	var stream := _dict(diag, "stream")
	if stream.is_empty():
		return "<无流式快照：扩展未启动或未装配流式层>"
	var residency := _dict(diag, "residency")
	var memory := _dict(diag, "memory")
	return "q=%d p=%d st=%d gen=%d unload=%d groups=%d | chunks n/d/r=%d/%d/%d defer=%d | mem=%d%%(%d/%d) | nodes=%d ent=%d | budget used/peak/est/max=%d/%d/%d/%d adm/def/hit=%d/%d/%d" % [
		_int(stream, "queued"),
		_int(stream, "pending"),
		_int(stream, "staged"),
		_int(stream, "generated"),
		_int(stream, "unloaded"),
		_int(stream, "render_groups"),
		_int(residency, "none_chunks"),
		_int(residency, "data_chunks"),
		_int(residency, "render_chunks"),
		_int(residency, "deferred_upgrades"),
		_int(memory, "fill_percent"),
		_int(memory, "used_nodes"),
		_int(memory, "capacity_nodes"),
		_count_voxel_groups(self),
		_entity_count(),
		_int(stream, "residency_used_bytes"),
		_int(stream, "residency_peak_used_bytes"),
		_int(stream, "residency_estimate_bytes"),
		_int(stream, "residency_max_bytes"),
		_int(stream, "residency_admitted"),
		_int(stream, "residency_deferred"),
		_int(stream, "residency_limit_hits"),
	]


func _check(ok: bool, message: String) -> void:
	if ok:
		_checks.append(message)
		print("[streaming_check] CHECK PASS  %s" % message)
	else:
		_fail(message)


func _fail(message: String) -> void:
	_failures.append(message)
	print("[streaming_check] CHECK FAIL  %s" % message)


func _on_client_error(code: String, message: String) -> void:
	_fail("Bevy 错误 [%s]：%s" % [code, message])


func _finish() -> void:
	var failed := _failures.size()
	var total_ms := _now() - _started_ms
	print("")
	print("================ streaming_check 汇总 ================")
	for line in _checks:
		print("  PASS  %s" % line)
	for line in _failures:
		print("  FAIL  %s" % line)
	print("  通过 %d，失败 %d，耗时 %.1f s" % [_checks.size(), failed, total_ms / 1000.0])
	print("  最终状态：%s" % _describe())
	print("[streaming_check] RESULT %s" % ("PASS" if failed == 0 else "FAIL"))
	print("=====================================================")
	_phase = Phase.FINISHED
	get_tree().quit(0 if failed == 0 else 1)
