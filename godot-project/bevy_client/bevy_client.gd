extends Node
## Bevy 表现层客户端：组合根 + 唯一 _process 驱动。
## 只走 PACKED_STREAMS；所有载荷经 schema 驱动的 PayloadCodec 解码，客户端不特判任何组件。
##
## 唯一认识 BevyAppManager 取帧 / 取事件 / 采样 alpha 的地方是 BevyBridge；
## 本脚本只做装配：输入采集、静态表、codec / view_layer 构造、信号转发、可选的事件自动表现。

## 启动模式（见下方 mode 导出）：决定 autostart 调哪个扩展入口。
enum Mode {
	DEMO,          ## 实体演示 / 生产：start_bevy_with_config
	VOXEL_DEMO,    ## 路径 B 体素演示：start_bevy_voxel_demo
	VOXEL_PERF,    ## 路径 B 体素性能场景：start_bevy_voxel_perf
	GAMEPLAY_TEST, ## 游戏内容测试场景：start_bevy_gameplay_test
	STREAMING,     ## 世界 + 体素流式：start_bevy_streaming
	COMPILED_SURVIVAL, ## 编译生存：离线 60Hz，Godot 管理快照
}

@export var manager_path: NodePath = ^"/root/BevyAppManager"
## 实体 / 音效 / VFX 的挂载父节点；留空 = 本节点。
@export var entity_parent: NodePath = ^""
@export var scenes: Dictionary[int, PackedScene] = {}
## 表现消费路径。默认 PACKED_STREAMS（最快）；其余仅用于对照调试。
@export_enum("Dictionary", "Packed Dictionary", "Packed Streams") var channel: int = BevyEnums.Channel.PACKED_STREAMS

@export_group("Mode")
## 启动模式：demo=实体演示；voxel_demo=路径 B 体素演示；voxel_perf=体素性能场景。
## 新入口带 has_method 前向兼容：扩展里没有该方法时回退到实体演示。
## compiled_survival 离线 60Hz，缺扩展方法时报错且绝不回退。
@export_enum("demo", "voxel_demo", "voxel_perf", "gameplay_test", "streaming", "compiled_survival") var mode: int = Mode.DEMO
## voxel_perf：水平方向 mesh 块半径（块），传给 start_bevy_voxel_perf。
@export_range(0, 16, 1) var voxel_radius_blocks: int = 2
## voxel_perf：最高 LOD（0..=3），传给 start_bevy_voxel_perf。
@export_range(0, 3, 1) var voxel_max_lod: int = 0
## voxel_perf：LOD 距离阈值（米，x/y/z = 三档），运行期可调。
@export var voxel_lod_thresholds: Vector3 = Vector3(32.0, 64.0, 128.0)
## mod 包根目录（绝对路径）：每个子目录一个 `mod.json` + `data/*.jsonc`。
## 空串 = 不装 mod。启动前自动扫描；任一包解析失败则本次启动取消（不装半套）。
@export var mod_dir: String = ""
## API4 内容包目录（每个目录直接包含 mod.json）；仅用于 COMPILED_SURVIVAL 新建世界。
@export var content_package_dirs: PackedStringArray = PackedStringArray()
## 路径 B：AO 总强度（1.0 = 当前观感、默认开启；0.0 = 完全关闭）。启动时写入 VoxelMeshNode。
@export_range(0.0, 1.0, 0.01) var voxel_ao_strength: float = 1.0
## 路径 B：AO 曲线指数（1.0 = 当前观感；>1 加深，<1 减淡）。
@export_range(0.0, 8.0, 0.1) var voxel_ao_power: float = 1.0
## 路径 B：LOD 切换交叉淡入时长（秒）。0.0 = 关闭（默认，保持旧观感）。
@export_range(0.0, 1.0, 0.01) var voxel_lod_fade_duration: float = 0.0
## 路径 B：跨 LOD 接缝裙边总开关（默认开启）。关闭时按 mask=0 网格化。
@export var voxel_lod_skirts: bool = true

## 路径 B：体素材质库（外观真相源，Godot 资源）。留空 = 加载下面的默认路径。
@export var voxel_material_library: VoxelMaterialLibrary = null
## 开发模式开关：仅开启后允许新建/快速重建隔离的调试世界。
@export var development_mode: bool = false

@export_group("Runtime")
@export var autostart: bool = true
@export var fixed_hz: float = 60.0
@export var runner_hz: float = 60.0
@export var enable_demo: bool = true
@export var source_id: int = 1

@export_group("Input")
## 自动注册 InputMap、采集 held/pressed/released 并每帧提交给 Bevy。
@export var enable_input: bool = true:
	set(value):
		enable_input = value
		if is_node_ready():
			_sync_gameplay_input_enabled()
## true 时只有鼠标被捕获（Input.MOUSE_MODE_CAPTURED）才把鼠标位移当视角输入。
## CameraRig 在 FOLLOW_BACKEND 模式下会自动打开，避免光标在窗口里划过时视角乱转。
@export var look_requires_mouse_capture: bool = false

@export_group("Presentation")
## id 或语义名 -> 资源；配了就自动播放 / 实例化（EventPresenter）。
@export var sound_library: Dictionary = {}
@export var anim_library: Dictionary = {}
@export var vfx_library: Dictionary = {}
## mod 语义覆盖：domain -> { id: name }。
@export var semantic_overrides: Dictionary = {}

## 路径 B：默认体素材质库（VoxelMaterialLibrary 资源）。
const DEFAULT_MATERIAL_LIBRARY_PATH := "res://bevy_client/voxel_material/voxel_material_library.tres"
const WORLD_SAVE := preload("res://bevy_client/world_save.gd")
const DEFAULT_WORLD_SEED := 0x00C0FFEE
## 调试世界存档隔离目录；不得与正式存档目录混用。
const DEBUG_SAVE_ROOT := "user://debug_worlds"

signal entity_added(entity: EntityData)
signal entity_state_changed(entity: EntityData)
signal entity_removed(entity: EntityData, reason: int)
signal bevy_started
signal bevy_error(code: String, message: String)
signal bevy_stopped(exit_code: int)
## 只发布当前已启动世界的 Mod UI 数据和对应的注册表。
signal mod_ui_changed(snapshot: Dictionary)
## 本地控制对象切换（来源：INPUTCAPS 载荷的 local / 实体变化）。
signal controlled_entity_changed(entity: EntityData)
## 输入能力位变化（present = 能力组件并集，available = 当前可用位）。
signal input_capabilities_changed(present: int, available: int)
## 视角轴（LookChannel）开关；视角不占动作位，单独转发。
signal input_look_changed(available: bool)

var tables: StaticTables
var events := EventRouter.new()
var presenter := EventPresenter.new()
var input := BevyInput.new()
## 输入能力上下文：INPUTCAPS -> controlled / capabilities / channel 信号。
var input_context := BevyInputContext.new()
var dispatcher: PresentationDispatcher
## [data] wire -> 组件值。
var codec: PayloadCodec
## [view] id -> 节点 + 物化 / 呈现。
var view_layer: ViewLayer

var _bridge: BevyBridge
# _mgr 不能标注成 Node —— 它承载的是扩展方法（take_packed_streams / submit_input_frame 等），
# 标注成 Node 会被 GDScript 静态分析判定为「方法不存在」。
var _mgr = null
var _registry := EntityRegistry.new()
var _interp: EntityInterpolator
var _container: Node = null
var _tick: int = 0
## 最近一次采样的渲染插值 alpha（供 CameraRig 等需要与实体同步采样的外部节点读取）。
var render_alpha: float = 1.0
## 最近一次后端错误（{code, message}）；后端停掉后仍保留。
var last_error: Dictionary = {}
var _backend_started := false
var _input_configured := false
var _mod_ui_snapshot: Dictionary = {}
## 最近一次新建世界的参数，用于同种子/同内容包快速重建调试世界。
var _last_new_world_options: Dictionary = {}
var _debug_world := false
var _debug_rebuild_pending := false


func _ready() -> void:
	input.set_gameplay_input_enabled(false)
	# 供 UiRoot 在任意场景里找到表现层组合根（不依赖固定节点路径）。
	add_to_group("bevy_client")
	_mgr = get_node_or_null(manager_path)
	if _mgr == null:
		push_error("[BevyClient] 找不到 BevyAppManager：%s" % manager_path)
		set_process(false)
		set_process_input(false)
		return

	_container = get_node_or_null(entity_parent)
	if _container == null:
		_container = self

	_bridge = BevyBridge.new(_mgr)
	_bridge.channel = channel
	tables = StaticTables.new(_mgr)
	if not semantic_overrides.is_empty():
		tables.apply_overrides(semantic_overrides)
	# 路径 B：AO / LOD 淡入 / 裙边配置先于任何 VoxelMeshNode 物化写入静态量。
	VoxelMeshNode.set_ao(voxel_ao_strength, voxel_ao_power)
	VoxelMeshNode.set_lod_fade_duration(voxel_lod_fade_duration)
	VoxelMeshNode.set_lod_skirts_enabled(voxel_lod_skirts)
	_apply_voxel_table()

	var factory := EntityFactory.new(_container)
	for id in scenes:
		factory.register_prototype(id, scenes[id])

	codec = PayloadCodec.new()
	view_layer = ViewLayer.new(factory, codec)
	dispatcher = PresentationDispatcher.new(_registry, factory, codec, view_layer)
	dispatcher.entity_attached.connect(_on_entity_attached)
	dispatcher.entity_released.connect(_on_entity_released)
	dispatcher.entity_state_changed.connect(_on_entity_state_changed)
	_interp = EntityInterpolator.new(_registry, dispatcher)

	# 输入能力上下文：dispatcher 就绪后订阅 INPUTCAPS，并转发成客户端信号。
	input_context.bind(self)
	input_context.controlled_changed.connect(_on_input_controlled_changed)
	input_context.capabilities_changed.connect(_on_input_capabilities_changed)
	input_context.look_changed.connect(_on_input_look_changed)
	# 语义动作重映射：BevyInput 每帧提交前按交互目标把 attack 改报 break_block。
	input.set_input_context(input_context)

	presenter.sound_library = sound_library
	presenter.anim_library = anim_library
	presenter.vfx_library = vfx_library
	presenter.bind(events, _registry, _container, tables, view_layer)

	_sync_gameplay_input_enabled()

	if _mgr.has_signal("bev_started"):
		# 处理器会回调 manager；延后到 Rust process() 释放借用。
		_mgr.bev_started.connect(_on_bevy_started, CONNECT_DEFERRED)
	else:
		_backend_started = true
		_sync_gameplay_input_enabled()
	if _mgr.has_signal("bev_error"):
		_mgr.bev_error.connect(_on_bevy_error)
	if _mgr.has_signal("bev_stopped"):
		_mgr.bev_stopped.connect(_on_bevy_stopped)
	if autostart:
		_start_backend()


## 扫描 mod 包目录并留在管理节点上；返回 { ok, count, packages, errors }。
## 扩展没有 scan_mod_packages() 时报 ok=false（宁可不启动，也不静默丢 mod）。
func scan_mod_packages(directory: String) -> Dictionary:
	if _mgr == null or not _mgr.has_method("scan_mod_packages"):
		return {"ok": false, "count": 0, "packages": [], "errors": [{"path": directory, "code": "mod.package.unsupported", "message": "扩展缺少 scan_mod_packages()"}]}
	return _mgr.scan_mod_packages(directory)


## 采集装配前参数 schema（薄代理，只搬运）；扩展缺少方法时 ok=false。
func get_param_schema() -> Dictionary:
	if _mgr == null or not _mgr.has_method("get_param_schema"):
		return {"ok": false, "schema": [], "errors": [{"code": "param.unsupported", "message": "扩展缺少 get_param_schema()"}]}
	return _mgr.get_param_schema()


## 启动前确保 mod 包已扫描；返回 false 表示本次不应启动。
func _ensure_mod_packages() -> bool:
	if mod_dir.is_empty():
		return true
	var result := scan_mod_packages(mod_dir)
	if bool(result.get("ok", false)):
		return true
	var errors: Array = result.get("errors", [])
	var first: Dictionary = errors[0] if not errors.is_empty() else {}
	push_error("[BevyClient] mod 包扫描失败（%s）：%s %s" % [mod_dir, first.get("code", "?"), first.get("message", "")])
	return false

## autostart 分派：按 mode 选择扩展入口。
##
## 路径 B 的两个入口用 `has_method` 保护：扩展还没编译进这些方法时回退到实体
## 演示，而不是让场景直接起不来（前向兼容）。
func _start_backend() -> void:
	if mode == Mode.COMPILED_SURVIVAL:
		start_world()
		return
	_reset_field_state()
	if not _ensure_mod_packages():
		return
	match mode:
		Mode.VOXEL_DEMO:
			if _mgr.has_method("start_bevy_voxel_demo"):
				_mgr.start_bevy_voxel_demo(fixed_hz, runner_hz)
			else:
				push_warning("[BevyClient] 扩展缺少 start_bevy_voxel_demo()，回退到实体演示")
				_start_entity_backend()
		Mode.VOXEL_PERF:
			if _mgr.has_method("start_bevy_voxel_perf"):
				set_voxel_lod_config(voxel_max_lod, voxel_lod_thresholds)
				_mgr.start_bevy_voxel_perf(fixed_hz, runner_hz, voxel_radius_blocks, voxel_max_lod)
			else:
				push_warning("[BevyClient] 扩展缺少 start_bevy_voxel_perf()，回退到实体演示")
				_start_entity_backend()
		Mode.GAMEPLAY_TEST:
			if _mgr.has_method("start_bevy_gameplay_test"):
				_mgr.start_bevy_gameplay_test(fixed_hz, runner_hz)
			else:
				push_warning("[BevyClient] 扩展缺少 start_bevy_gameplay_test()，回退到实体演示")
				_start_entity_backend()
		Mode.STREAMING:
			if _mgr.has_method("start_bevy_streaming"):
				_mgr.start_bevy_streaming(fixed_hz, runner_hz)
			else:
				push_warning("[BevyClient] 扩展缺少 start_bevy_streaming()，回退到实体演示")
				_start_entity_backend()
		_:
			_start_entity_backend()


## 空数组新建，非空恢复。新建时 options 可提供 seed 与 packages（API4 内容包目录）；
## 恢复只消费存档内冻结定义与参数，忽略 content_package_dirs。
## 返回 true 表示已提交；后台校验失败发出 bevy_error。
func start_world(data: PackedByteArray = PackedByteArray(), options: Dictionary = {}) -> bool:
	if mode != Mode.COMPILED_SURVIVAL or not is_instance_valid(_mgr):
		return false
	if not mod_dir.is_empty():
		push_error("[BevyClient] COMPILED_SURVIVAL 不准备旧 mod 包，拒绝 mod_dir")
		return false
	if not is_equal_approx(fixed_hz, 60.0) or not is_equal_approx(runner_hz, 60.0):
		push_error("[BevyClient] COMPILED_SURVIVAL 仅支持固定 60 Hz（fixed_hz/runner_hz）")
		return false
	if data.is_empty():
		var is_debug := bool(options.get("debug", false))
		if is_debug and not development_mode:
			push_error("[BevyClient] 未开启开发模式，拒绝新建调试世界")
			return false
		var seed_value := int(options.get("seed", DEFAULT_WORLD_SEED))
		if seed_value < 0:
			push_error("[BevyClient] 世界种子必须是非负整数")
			return false
		var packages := _compiled_content_packages(options)
		if _mgr.has_method("start_bevy_compiled_survival_with_options"):
			if not _debug_rebuild_pending:
				_reset_field_state()
			_mgr.start_bevy_compiled_survival_with_options(packages, seed_value)
		elif not is_debug and packages.is_empty() and seed_value == DEFAULT_WORLD_SEED \
				and _mgr.has_method("start_bevy_compiled_survival"):
			_reset_field_state()
			_mgr.start_bevy_compiled_survival()
		else:
			push_error("[BevyClient] 扩展缺少 start_bevy_compiled_survival_with_options()")
			return false
		_last_new_world_options = {
			"seed": seed_value,
			"packages": packages.duplicate(),
			"debug": is_debug,
		}
		_debug_world = is_debug
	else:
		if not _mgr.has_method("restore_bevy_compiled_survival"):
			push_error("[BevyClient] 扩展缺少 restore_bevy_compiled_survival()")
			return false
		_reset_field_state()
		_mgr.restore_bevy_compiled_survival(data)
		_last_new_world_options = {}
		_debug_world = false
	return true


## 当前是否允许使用开发模式入口（由启动器 / 测试开关控制）。
func development_mode_enabled() -> bool:
	return development_mode


## 设置开发模式开关；关闭后不会终止当前世界，但拒绝新的调试重启。
func set_development_mode(enabled: bool) -> void:
	development_mode = enabled


func is_debug_world() -> bool:
	return _debug_world


## 最近一次新建世界的隔离重建参数副本（恢复的正式世界返回空字典）。
func current_debug_options() -> Dictionary:
	var out := {}
	if _last_new_world_options.has("seed"):
		out["seed"] = int(_last_new_world_options["seed"])
	if _last_new_world_options.has("packages"):
		var packages: PackedStringArray = _last_new_world_options["packages"]
		out["packages"] = packages.duplicate()
	if _last_new_world_options.has("debug"):
		out["debug"] = bool(_last_new_world_options["debug"])
	return out


## 用原种子和最新 JSONC 内容包重新走 2.2 新建路径；不保存旧进度、不做热重载。
## 失败由 Rust 候选会话回传 bevy_error，当前会话保持不变。
func rebuild_debug_world() -> bool:
	if mode != Mode.COMPILED_SURVIVAL or not is_instance_valid(_mgr):
		return false
	if not development_mode:
		last_error = {"code": "debug.rebuild", "message": "请先开启开发模式。"}
		push_error("[BevyClient] 未开启开发模式，拒绝快速重建调试世界")
		return false
	if not _debug_world or _last_new_world_options.is_empty():
		last_error = {"code": "debug.rebuild", "message": "只有通过新建创建的调试世界可以快速重建。"}
		push_error("[BevyClient] 当前不是可重建的调试世界")
		return false
	var options := current_debug_options()
	options["debug"] = true
	_debug_rebuild_pending = true
	var submitted := start_world(PackedByteArray(), options)
	if not submitted:
		_debug_rebuild_pending = false
	return submitted


func _compiled_content_packages(options: Dictionary) -> PackedStringArray:
	var raw: Variant = options.get("packages", content_package_dirs)
	var out := PackedStringArray()
	if raw is PackedStringArray:
		var typed: PackedStringArray = raw
		for item in typed:
			var path := String(item).strip_edges()
			if not path.is_empty():
				out.append(path)
	elif raw is Array:
		var items: Array = raw
		for item in items:
			var path := String(item).strip_edges()
			if not path.is_empty():
				out.append(path)
	# Rust 通过本机文件系统读取包，不能直接使用 Godot 虚拟路径。
	for index in range(out.size()):
		if out[index].begins_with("user://") or out[index].begins_with("res://"):
			out[index] = ProjectSettings.globalize_path(out[index])
	return out


## 编译生存快照。暂停时也可调用；切换世界或退出前须 await 完成。
## 失败返回空数组，调用方不得用空数据覆盖存档。
func capture_save() -> PackedByteArray:
	if mode != Mode.COMPILED_SURVIVAL or not _backend_started or not is_inside_tree():
		push_error("只能导出已启动的编译生存会话")
		return PackedByteArray()
	if not is_instance_valid(_mgr) or not _mgr.has_method("request_save_bytes") or not _mgr.request_save_bytes():
		push_error("存档请求被拒绝，请检查扩展版本或等待当前请求完成")
		return PackedByteArray()
	while is_inside_tree() and is_instance_valid(_mgr) and _backend_started:
		var result: Dictionary = _mgr.take_save_bytes()
		if result.has("error"):
			push_error("导出存档失败：%s" % result.error)
			return PackedByteArray()
		if result.has("data"):
			return result.data
		await get_tree().process_frame
	return PackedByteArray()


## 仅写入 Godot 用户目录。完整包拆成全局快照清单与同目录内容寻址区块，
## 只新增变化区块；清单原子替换，写入失败时保留原档，提交后清理无用区块。
func save_world(path: String = "user://survival.save") -> Error:
	if not WORLD_SAVE.is_safe_save_path(path):
		return ERR_INVALID_PARAMETER
	if _debug_world and not _is_debug_save_path(path):
		push_error("[BevyClient] 调试世界只能保存到隔离的调试存档目录")
		return ERR_INVALID_PARAMETER
	var bytes := await capture_save()
	if bytes.is_empty():
		return ERR_CANT_CREATE
	var result: Dictionary = WORLD_SAVE.write_package(path, bytes)
	if not bool(result.get("ok", false)):
		push_warning("[BevyClient] 保存世界失败：%s" % result.get("error", "未知错误"))
		if int(result.get("error_code", ERR_FILE_CANT_WRITE)) == ERR_CANT_CREATE:
			return ERR_CANT_CREATE
		return ERR_FILE_CANT_WRITE
	return OK


func _is_debug_save_path(path: String) -> bool:
	return path.begins_with(DEBUG_SAVE_ROOT + "/") and not ".." in path \
		and not path.get_file().is_empty()


## 既有入口：实体演示 / 生产装配（start_bevy_with_config）。
func _start_entity_backend() -> void:
	if _mgr.has_method("start_bevy_with_config"):
		_mgr.start_bevy_with_config(fixed_hz, runner_hz, enable_demo)


## 路径 B：拉一次体素绑定契约（voxel_size + block_names），加载 Godot 材质库并
## 构建共享 GPU 数据。外观完全由 Godot 资源接管，Rust 只提供方块名做对账。
func _apply_voxel_table() -> void:
	if not _mgr.has_method("get_voxel_table"):
		push_warning("[BevyClient] 扩展缺少 get_voxel_table()，跳过体素表装配")
		return
	var table: Variant = _mgr.get_voxel_table()
	if not (table is Dictionary) or (table as Dictionary).is_empty():
		push_warning("[BevyClient] get_voxel_table() 返回空表，跳过体素表装配")
		return
	var t := table as Dictionary
	VoxelMeshNode.voxel_size = float(t.get("voxel_size", VoxelMeshNode.voxel_size))
	# RAWVOXELS 载荷的 mesher 来自 gdext 扩展：交给 VoxelMeshNode 现算矩形流。
	# 扩展没有该方法时保持 mesh_fn 无效，set_raw_voxel_view 会告警后跳过。
	if _mgr.has_method("mesh_voxel_halo"):
		VoxelMeshNode.mesh_fn = Callable(_mgr, "mesh_voxel_halo")

	# Godot 是外观与 block→面材质绑定的真相源；Rust 只导出方块名用于对账。
	# 新旧扩展握手：V2 的 get_voxel_table 才有 block_names；旧扩展仍在旧契约上，
	# 其 mesher 只有 3 参，按 4 参调用会逐块报错、体素直接不渲染。
	var block_names: PackedStringArray = t.get("block_names", PackedStringArray())
	VoxelMeshNode.mesh_supports_face_map = t.has("block_names")
	if not VoxelMeshNode.mesh_supports_face_map:
		push_warning("[BevyClient] 扩展是旧版（get_voxel_table 无 block_names）：材质绑定沿用旧扩展逻辑，face_material_map 不启用")
	elif block_names.is_empty():
		push_warning("[BevyClient] block_names 为空：face_material_map 走 identity 降级")
	var library := _resolve_material_library()
	if library == null:
		push_error("[BevyClient] 体素材质库加载失败：%s" % DEFAULT_MATERIAL_LIBRARY_PATH)
		return
	if VoxelMeshNode.mesh_supports_face_map:
		for problem in library.validate_block_binding(block_names):
			if problem.begins_with("ERROR"):
				push_error("[BevyClient] 材质绑定：%s" % problem)
			else:
				push_warning("[BevyClient] 材质绑定：%s" % problem)
		VoxelMeshNode.set_face_material_map(library.build_face_material_map(block_names))
	if not VoxelMeshNode.apply_material_library(library):
		push_error("[BevyClient] 体素材质库构建失败（检查 bake 产物）：%s" % library.describe())


## 解析材质库：优先场景里配置的资源，否则加载默认 .tres。
func _resolve_material_library() -> VoxelMaterialLibrary:
	if voxel_material_library != null:
		return voxel_material_library
	if ResourceLoader.exists(DEFAULT_MATERIAL_LIBRARY_PATH):
		return load(DEFAULT_MATERIAL_LIBRARY_PATH) as VoxelMaterialLibrary
	return null


## 运行期 LOD：覆写观察者位置（米）。后端未启动 / 扩展缺方法时静默跳过。
func set_voxel_observer(position: Vector3) -> void:
	if _mgr != null and _mgr.has_method("set_voxel_observer"):
		_mgr.set_voxel_observer(position)


## 运行期 LOD：覆写 max_lod 与三档阈值（米）。需在 start_bevy_voxel_perf 之前调用。
func set_voxel_lod_config(max_lod: int, thresholds: Vector3) -> void:
	if _mgr != null and _mgr.has_method("set_voxel_lod_config"):
		_mgr.set_voxel_lod_config(max_lod, thresholds.x, thresholds.y, thresholds.z)


## 距离（米）-> LOD：用后端当前配置；扩展缺方法时回退 0。
func voxel_lod_for_distance(distance: float) -> int:
	if _mgr != null and _mgr.has_method("voxel_lod_for_distance"):
		return int(_mgr.voxel_lod_for_distance(distance))
	return 0


## 流式场景：运行期覆盖驻留的内存软上限（百分比 0..=100）；传负数撤销覆盖。
## 撤销后立刻回到引擎配置值（覆盖是读时生效，不改写配置）。
func set_memory_soft_limit(percent: int) -> void:
	if _mgr != null and _mgr.has_method("set_memory_soft_limit"):
		_mgr.set_memory_soft_limit(percent)


## 流式场景：当前内存软上限覆盖 { override: bool, percent: int }（percent=-1 = 关闭上限）。
func memory_soft_limit() -> Dictionary:
	if _mgr != null and _mgr.has_method("get_memory_soft_limit"):
		var info: Variant = _mgr.get_memory_soft_limit()
		if info is Dictionary:
			return info as Dictionary
	return {}


## 流式 / 驻留诊断快照：{ stream: {...}, residency: {...}, memory: {...} }。
## 未装配那一层时对应子字典为空；扩展缺方法时整体返回空字典。
func streaming_diagnostics() -> Dictionary:
	if _mgr != null and _mgr.has_method("streaming_diagnostics"):
		var snapshot: Variant = _mgr.streaming_diagnostics()
		if snapshot is Dictionary:
			return snapshot as Dictionary
	return {}


## 业务扩展：按 key 订阅 EXT 字段（转发给 PayloadCodec）。
func register_extension(key: int, handler: Callable) -> void:
	codec.register_ext_handler(key, handler)


## 订阅某个载荷 kind 的 ADD / UPDATE（回调：func(e: EntityData)）。
func listen_component(kind: int, callable: Callable) -> void:
	if dispatcher != null:
		dispatcher.listen(kind, callable)


## 取消 listen_component 的订阅：mod UI 被拒 / 卸载时不能把回调留在 dispatcher 里，
## 否则后续载荷会打到已经 queue_free 的实例上。
func unlisten_component(kind: int, callable: Callable) -> void:
	if dispatcher != null:
		dispatcher.unlisten(kind, callable)


## 输入通道表：Array[{ key, mask, mode, actions }]（定义在 game-core）。
## 扩展未编译进 get_input_channels() 时返回空表并告警。
func input_channels() -> Array:
	if _mgr != null and _mgr.has_method("get_input_channels"):
		return _mgr.get_input_channels()
	push_warning("[BevyClient] 扩展缺少 get_input_channels()，输入通道表为空")
	return []


func _input(event: InputEvent) -> void:
	if not enable_input:
		return
	if event is InputEventMouseMotion:
		if look_requires_mouse_capture and Input.mouse_mode != Input.MOUSE_MODE_CAPTURED:
			return
		input.on_mouse_motion((event as InputEventMouseMotion).relative)
	else:
		input.on_physical_input(event)


func _notification(what: int) -> void:
	if what == NOTIFICATION_APPLICATION_FOCUS_OUT:
		input.set_gameplay_input_focused(false)
	elif what == NOTIFICATION_APPLICATION_FOCUS_IN:
		input.set_gameplay_input_focused(true)
	elif is_node_ready() and (what == NOTIFICATION_DISABLED or what == NOTIFICATION_ENABLED):
		_sync_gameplay_input_enabled()


func _sync_gameplay_input_enabled() -> void:
	if enable_input and not _input_configured and _mgr != null:
		input.setup(_mgr, source_id)
		_input_configured = true
	input.set_gameplay_input_enabled(enable_input and _backend_started and can_process())


func _process(_dt: float) -> void:
	input.collect_and_submit()

	# 字段通道独立于 GPF：每帧都要消费，空字典保留当前授权值；清空帧清空。
	_bridge.take_field_frame()

	var frame := _bridge.take_frame()
	if not frame.is_empty() and int(frame["command_count"]) > 0:
		_tick = int(frame["tick"])
		dispatcher.apply(frame)

	events.route(_bridge.drain_events())
	# 空闲/全静止时不进 interp，也不做 render_alpha 的 FFI。
	if _registry.active().size() > 0:
		render_alpha = _bridge.render_alpha()
		_interp.tick(render_alpha, _tick)


func get_entity(id: int) -> EntityData:
	return _registry.find(id)


## 只读批量查读当前授权表现值：{ 稳定主体 ID: { 表现别名: 值 } }。
## 与 GPF 通道独立，每帧由 _bridge 消费字段帧；未授权/过期/清空/停止后不返回。
func field_values(entities: Variant, aliases: Variant) -> Dictionary:
	if _bridge == null:
		return {}
	return _bridge.field_values(entities, aliases)


func entity_count() -> int:
	return _registry.all().size()


func set_semantic_override(domain: String, id: int, name: String) -> bool:
	return tables.register_semantic(domain, id, name)


# ───────────────────────── 生命周期转发 ─────────────────────────

func _on_entity_attached(e: EntityData) -> void:
	entity_added.emit(e)


func _on_entity_state_changed(e: EntityData) -> void:
	entity_state_changed.emit(e)


func _on_entity_released(e: EntityData, reason: int) -> void:
	entity_removed.emit(e, reason)


## 后创建的 HUD 读取同一份当前世界快照，不直接向管理节点扫描已安装包。
func mod_ui_snapshot() -> Dictionary:
	return _mod_ui_snapshot


func _refresh_mod_ui_snapshot() -> void:
	if not _mgr.has_method("get_active_mod_ui"):
		return
	var packages: Array = _mgr.get_active_mod_ui()
	if packages.is_empty():
		_set_mod_ui_snapshot({})
		return
	_set_mod_ui_snapshot({"packages": packages, "actions": _mgr.get_action_table(),
		"payloads": _mgr.get_mod_payload_table()})


func _set_mod_ui_snapshot(snapshot: Dictionary) -> void:
	if _mod_ui_snapshot == snapshot:
		return
	_mod_ui_snapshot = snapshot
	mod_ui_changed.emit(snapshot)


## 后端启动 = App 装配完成：此时 Rust 侧已发布全局动作表（含 mod 动作），
## 补注册一次，mod 动作才会进 Godot 的 InputMap。
func _on_bevy_started() -> void:
	# Started 延后执行：如果同一次 Rust 更新已经停止，不要重新收集输入。
	if _mgr.has_method("is_bevy_running") and not _mgr.is_bevy_running():
		return
	# 新会话可能复用同一节点：先清掉上一会话的授权表现值。
	_debug_rebuild_pending = false
	_reset_field_state()
	_backend_started = true
	if enable_input:
		input.refresh_actions()
	_sync_gameplay_input_enabled()
	_refresh_mod_ui_snapshot()
	bevy_started.emit()


func _on_bevy_error(code: String, message: String) -> void:
	# 候选装配失败时当前会话仍有效，保留其授权字段。
	if not (_debug_rebuild_pending and _backend_started):
		_reset_field_state()
	_debug_rebuild_pending = false
	last_error = {"code": code, "message": message}
	bevy_error.emit(code, message)


func _on_input_controlled_changed(e: EntityData) -> void:
	controlled_entity_changed.emit(e)


func _on_input_capabilities_changed(present: int, available: int) -> void:
	input_capabilities_changed.emit(present, available)


func _on_input_look_changed(available: bool) -> void:
	input_look_changed.emit(available)


func _on_bevy_stopped(exit_code: int) -> void:
	_debug_rebuild_pending = false
	_backend_started = false
	input.set_gameplay_input_enabled(false)
	# 后端停止后不会再有 INPUTCAPS / 字段帧：先清空，再通知外部。
	_reset_field_state()
	input_context.reset()
	_set_mod_ui_snapshot({})
	bevy_stopped.emit(exit_code)


func _reset_field_state() -> void:
	if _bridge != null:
		_bridge.clear_field_state()
