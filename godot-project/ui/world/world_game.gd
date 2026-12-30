extends Node3D
## 主场景：世界列表 -> 编译生存会话。Launcher 只提交命名/读档；
## BevyClient autostart=false，start_world 后等待后端 bev_started 才进入游戏。
## 返回世界列表与关闭窗口/退出前先 await save_world，失败留在游戏并允许重试。

const HUD := preload("res://ui/ui_root.tscn")
const ACTION_RETURN := &"return"
const ACTION_QUIT := &"quit"

var _client
var _launcher
var _pause_menu: Control
var _playing := false
var _starting := false
var _returning := false
var _closing := false
var _quitting := false
var _save_path := ""
var _pending_action := &""
var _failure_dialog: AcceptDialog
var _save_dialog: AcceptDialog


func _ready() -> void:
	get_tree().auto_accept_quit = false
	_client = $BevyClient
	_launcher = $Menu/Backdrop.launcher
	_launcher.client = _client
	_launcher.launch_accepted.connect(_on_launch_accepted)
	_client.bevy_started.connect(_on_bev_started)
	_client.bevy_error.connect(_on_error)
	_client.bevy_stopped.connect(_on_stopped)
	Input.mouse_mode = Input.MOUSE_MODE_VISIBLE


func _on_launch_accepted(save_path: String) -> void:
	if _playing or _starting:
		return
	_save_path = save_path
	_starting = true
	_client.process_mode = Node.PROCESS_MODE_INHERIT


func _on_bev_started() -> void:
	if not _starting:
		return
	_starting = false
	_enter_game()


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
	_pause_menu = hud.get("pause_menu")
	_pause_menu.connect("world_list_requested", _on_world_list_requested)
	_pause_menu.connect("quit_requested", _request_quit)
	_pause_menu.call("enable_world_list_return")


func _save_current() -> Error:
	if _save_path.is_empty() or not _save_path.begins_with("user://") \
			or _save_path.get_file().is_empty() or ".." in _save_path:
		return ERR_INVALID_PARAMETER
	if _client == null or not _client.has_method(&"save_world"):
		return ERR_UNAVAILABLE
	var directory := ProjectSettings.globalize_path(_save_path.get_base_dir())
	if DirAccess.make_dir_recursive_absolute(directory) != OK:
		return ERR_CANT_CREATE
	return await _client.save_world(_save_path)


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


func _on_error(code: String, message: String) -> void:
	var text := "[%s] %s" % [code, message]
	if _starting:
		_starting = false
		_client.process_mode = Node.PROCESS_MODE_DISABLED
		if _launcher != null:
			_launcher.start_failed(text)
	elif _playing:
		_show_failure(text)
	elif _launcher != null:
		_launcher.start_failed(text)


func _on_stopped(exit_code: int) -> void:
	if _quitting:
		get_tree().auto_accept_quit = true
		get_tree().quit()
		return
	if _starting:
		_starting = false
		_client.process_mode = Node.PROCESS_MODE_DISABLED
		if _launcher != null:
			_launcher.start_failed("世界启动已停止（退出码 %d）。" % exit_code)
		return
	if _returning and exit_code == 0 and _failure_dialog == null:
		_restart()
	elif _playing:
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
