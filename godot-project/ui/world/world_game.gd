extends Node3D
## 主场景：世界列表 -> 编译生存会话。Launcher 只提交命名/读档；
## BevyClient autostart=false，start_world 后等待后端 bev_started 才进入游戏。
## 返回世界列表与关闭窗口/退出前先 await save_world，失败留在游戏并允许重试。

const HUD := preload("res://ui/ui_root.tscn")
const ACTION_RETURN := &"return"
const ACTION_QUIT := &"quit"
const DEBUG_SAVE_ROOT := "user://debug_worlds"

var _client
var _launcher
var _pause_menu: Control
var _ui_root: Node
var _playing := false
var _starting := false
var _starting_debug := false
var _pending_debug_path := ""
var _rebuilding := false
var _debug_world := false
var _returning := false
var _closing := false
var _quitting := false
var _save_path := ""
var debug_save_root := DEBUG_SAVE_ROOT
var _pending_action := &""
var _failure_dialog: AcceptDialog
var _save_dialog: AcceptDialog
var _rebuild_dialog: AcceptDialog


func _ready() -> void:
	get_tree().auto_accept_quit = false
	_client = $BevyClient
	_launcher = $Menu/Backdrop.launcher
	_launcher.client = _client
	if _launcher.has_method(&"apply_development_mode_to_client"):
		_launcher.call(&"apply_development_mode_to_client")
	_launcher.launch_accepted.connect(_on_launch_accepted)
	if _launcher.has_signal("launch_debug_accepted"):
		_launcher.launch_debug_accepted.connect(_on_debug_launch_accepted)
	_client.bevy_started.connect(_on_bev_started)
	_client.bevy_error.connect(_on_error)
	_client.bevy_stopped.connect(_on_stopped)
	Input.mouse_mode = Input.MOUSE_MODE_VISIBLE


func _on_launch_accepted(save_path: String) -> void:
	if _playing or _starting:
		return
	_starting_debug = false
	_pending_debug_path = ""
	_save_path = save_path
	_starting = true
	_client.process_mode = Node.PROCESS_MODE_INHERIT


func _on_debug_launch_accepted(save_path: String) -> void:
	if _playing or _starting:
		return
	if not _is_debug_save_path(save_path):
		if _launcher != null and _launcher.has_method(&"start_failed"):
			_launcher.call(&"start_failed", "调试世界必须使用隔离的调试存档目录。")
		return
	_starting_debug = true
	_pending_debug_path = save_path
	_save_path = save_path
	_starting = true
	_client.process_mode = Node.PROCESS_MODE_INHERIT


func _on_bev_started(_session: int) -> void:
	if _starting:
		_starting = false
		if _starting_debug:
			_save_path = _pending_debug_path
			_starting_debug = false
			_pending_debug_path = ""
			_debug_world = true
		else:
			_debug_world = false
		_enter_game()
		return
	if _rebuilding:
		_rebuilding = false
		_debug_world = true
		_sync_pause_menu_debug_state()


func _enter_game() -> void:
	_playing = true
	$Menu.hide()
	VoxelEnv.ensure(self)
	var camera := CameraRig.new()
	camera.camera_mode = CameraRig.CameraMode.FOLLOW_BACKEND
	add_child(camera)
	camera.bind(_client)
	var hud := HUD.instantiate()
	hud.set("manager_path", ^"../BevyAppManager")
	add_child(hud)
	_ui_root = hud
	_pause_menu = hud.get("pause_menu")
	_pause_menu.connect("world_list_requested", _on_world_list_requested)
	_pause_menu.connect("quit_requested", _request_quit)
	if _pause_menu.has_signal("rebuild_debug_world_requested"):
		_pause_menu.connect("rebuild_debug_world_requested", _on_rebuild_debug_requested)
	_pause_menu.call("enable_world_list_return")
	_sync_pause_menu_debug_state()


func _sync_pause_menu_debug_state() -> void:
	if _pause_menu == null or not is_instance_valid(_pause_menu):
		return
	if _pause_menu.has_method(&"set_world_rebuild_available"):
		_pause_menu.call(&"set_world_rebuild_available",
			_development_mode_enabled() and _debug_world and _is_debug_save_path(_save_path))


func _development_mode_enabled() -> bool:
	if _client == null:
		return false
	if _client.has_method(&"development_mode_enabled"):
		return bool(_client.call(&"development_mode_enabled"))
	return false


func _is_debug_save_path(path: String) -> bool:
	return not path.is_empty() and path.begins_with(debug_save_root + "/") \
		and not ".." in path and not path.get_file().is_empty()


func _save_current() -> Error:
	if _save_path.is_empty() or not _save_path.begins_with("user://") \
			or _save_path.get_file().is_empty() or ".." in _save_path:
		return ERR_INVALID_PARAMETER
	if _debug_world and not _is_debug_save_path(_save_path):
		return ERR_INVALID_PARAMETER
	if _client == null or not _client.has_method(&"save_world"):
		return ERR_UNAVAILABLE
	var directory := ProjectSettings.globalize_path(_save_path.get_base_dir())
	if DirAccess.make_dir_recursive_absolute(directory) != OK:
		return ERR_CANT_CREATE
	return await _client.save_world(_save_path)


## 一键快速重建：使用原种子与最新 JSONC 新建隔离调试世界；不保存旧进度。
## 编译/装配失败仅显示诊断，旧会话在候选失败后保持运行。
func _on_rebuild_debug_requested() -> void:
	if not _playing or _returning or _closing or _rebuilding:
		return
	if not _development_mode_enabled():
		_show_rebuild_failure("[debug.rebuild] 请先在世界列表开启开发模式。")
		return
	if not _debug_world or not _is_debug_save_path(_save_path):
		_show_rebuild_failure("[debug.rebuild] 只有隔离调试槽位中的世界可以快速重建。")
		return
	if _client == null or not _client.has_method(&"rebuild_debug_world"):
		_show_rebuild_failure("[debug.rebuild] 客户端缺少 rebuild_debug_world()。")
		return
	if _ui_root != null and is_instance_valid(_ui_root) \
			and _ui_root.has_method(&"close_pause_menu"):
		_ui_root.call(&"close_pause_menu")
	_rebuilding = true
	if not bool(_client.call(&"rebuild_debug_world")):
		_rebuilding = false
		var message := "无法开始快速重建。"
		var last_error: Variant = _client.get("last_error")
		if last_error is Dictionary and not (last_error as Dictionary).is_empty():
			message = "[%s] %s" % [
				(last_error as Dictionary).get("code", "debug.rebuild"),
				(last_error as Dictionary).get("message", message),
			]
		_show_rebuild_failure(message)


func _show_rebuild_failure(message: String) -> void:
	if _rebuild_dialog != null and is_instance_valid(_rebuild_dialog):
		_rebuild_dialog.dialog_text = message
	else:
		_rebuild_dialog = AcceptDialog.new()
		_rebuild_dialog.title = "调试重建失败"
		_rebuild_dialog.ok_button_text = "继续当前世界"
		_rebuild_dialog.confirmed.connect(_dismiss_rebuild_dialog)
		_rebuild_dialog.canceled.connect(_dismiss_rebuild_dialog)
		add_child(_rebuild_dialog)
		_rebuild_dialog.dialog_text = message
	if is_inside_tree():
		_rebuild_dialog.popup_centered()


func _dismiss_rebuild_dialog() -> void:
	if _rebuild_dialog != null:
		_rebuild_dialog.queue_free()
		_rebuild_dialog = null


func _on_world_list_requested() -> void:
	if _returning or _closing or not _playing:
		return
	_returning = true
	var error: Error = await _save_current()
	if error != OK:
		_returning = false
		_show_save_failure(ACTION_RETURN, error)
		return
	$BevyAppManager.request_stop()


func _request_quit() -> void:
	if _quitting or _closing or _returning:
		return
	if not _playing:
		get_tree().auto_accept_quit = true
		get_tree().quit()
		return
	_closing = true
	var error: Error = await _save_current()
	if error != OK:
		_closing = false
		_show_save_failure(ACTION_QUIT, error)
		return
	_finish_quit()


func _finish_quit() -> void:
	if _quitting:
		return
	_closing = false
	_quitting = true
	$BevyAppManager.request_stop()


func _show_save_failure(action: StringName, error: Error) -> void:
	_pending_action = action
	_reset_pause_menu_actions()
	if _save_dialog != null:
		return
	_save_dialog = AcceptDialog.new()
	_save_dialog.title = "保存失败"
	_save_dialog.dialog_text = "保存失败（%s），已留在游戏。可以重试。" % error_string(error)
	_save_dialog.ok_button_text = "留在游戏"
	add_child(_save_dialog)
	_save_dialog.add_button("重试", true, "retry")
	_save_dialog.confirmed.connect(_on_save_failure_dismissed)
	_save_dialog.canceled.connect(_on_save_failure_dismissed)
	_save_dialog.custom_action.connect(_on_save_dialog_custom_action)
	Input.mouse_mode = Input.MOUSE_MODE_VISIBLE
	if is_inside_tree():
		_save_dialog.popup_centered()


func _on_save_dialog_custom_action(action: StringName) -> void:
	if action != &"retry":
		return
	var retry_action := _pending_action
	_dismiss_save_dialog()
	if retry_action == ACTION_RETURN:
		_on_world_list_requested()
	elif retry_action == ACTION_QUIT:
		_request_quit()


func _on_save_failure_dismissed() -> void:
	_dismiss_save_dialog()


func _dismiss_save_dialog() -> void:
	if _save_dialog != null:
		_save_dialog.queue_free()
		_save_dialog = null
	_reset_pause_menu_actions()


func _reset_pause_menu_actions() -> void:
	if _pause_menu != null and is_instance_valid(_pause_menu) \
			and _pause_menu.has_method(&"reset_world_list_button"):
		_pause_menu.call(&"reset_world_list_button")


func _on_error(code: String, message: String, _session: int) -> void:
	var text := "[%s] %s" % [code, message]
	if _starting:
		_starting = false
		_starting_debug = false
		_pending_debug_path = ""
		_client.process_mode = Node.PROCESS_MODE_DISABLED
		if _launcher != null:
			_launcher.start_failed(text)
	elif _rebuilding:
		# 候选世界装配/编译失败：保留当前世界，不保存、不重启、不切换调试槽位。
		_rebuilding = false
		_show_rebuild_failure(text)
	elif _playing:
		_show_failure(text)
	elif _launcher != null:
		_launcher.start_failed(text)


func _on_stopped(exit_code: int, _session: int) -> void:
	if _quitting:
		get_tree().auto_accept_quit = true
		get_tree().quit()
		return
	if _starting:
		_starting = false
		_starting_debug = false
		_pending_debug_path = ""
		_client.process_mode = Node.PROCESS_MODE_DISABLED
		if _launcher != null:
			_launcher.start_failed("世界启动已停止（退出码 %d）。" % exit_code)
		return
	if _returning and exit_code == 0 and _failure_dialog == null:
		_restart()
	elif _playing:
		_rebuilding = false
		_show_failure("世界已停止（退出码 %d）。" % exit_code)


func _show_failure(message: String) -> void:
	if _failure_dialog != null:
		return
	_failure_dialog = AcceptDialog.new()
	_failure_dialog.title = "无法继续运行世界"
	_failure_dialog.dialog_text = message
	_failure_dialog.ok_button_text = "返回世界列表"
	_failure_dialog.confirmed.connect(_restart)
	_failure_dialog.canceled.connect(_restart)
	add_child(_failure_dialog)
	Input.mouse_mode = Input.MOUSE_MODE_VISIBLE
	if is_inside_tree():
		_failure_dialog.popup_centered()


func _restart() -> void:
	UiState.set_menu_open(false)
	get_tree().reload_current_scene.call_deferred()


func _notification(what: int) -> void:
	if what == NOTIFICATION_WM_CLOSE_REQUEST:
		_request_quit()
