extends Node3D
## The launcher owns a draft; BevyClient never autostarts this scene.

const HUD := preload("res://ui/ui_root.tscn")
var _playing := false
var _returning := false
var _failure_dialog: AcceptDialog


func _ready() -> void:
	var launcher = $Menu/Backdrop.launcher
	launcher.manager = $BevyAppManager
	launcher.fixed_hz = $BevyClient.fixed_hz
	launcher.runner_hz = $BevyClient.runner_hz
	launcher.launch_accepted.connect(_on_launch_accepted)
	$BevyClient.bevy_error.connect(_on_error)
	$BevyClient.bevy_stopped.connect(_on_stopped)
	Input.mouse_mode = Input.MOUSE_MODE_VISIBLE


func _on_launch_accepted() -> void:
	_playing = true
	$Menu.hide()
	$BevyClient.process_mode = Node.PROCESS_MODE_INHERIT
	VoxelEnv.ensure(self)
	var camera := CameraRig.new()
	camera.camera_mode = CameraRig.CameraMode.FOLLOW_BACKEND
	add_child(camera)
	camera.bind($BevyClient)
	var hud := HUD.instantiate()
	hud.set("manager_path", ^"../BevyAppManager")
	add_child(hud)
	var pause_menu: Control = hud.get("pause_menu")
	pause_menu.connect("world_list_requested", _on_world_list_requested)
	pause_menu.call("enable_world_list_return")


func _on_world_list_requested() -> void:
	if _returning or not _playing:
		return
	_returning = true
	# Shutdown runs the backend's exit save. Wait for Stopped before replacing the scene.
	$BevyAppManager.request_stop()


func _on_error(code: String, message: String) -> void:
	if _playing:
		_show_failure("[%s] %s" % [code, message])


func _on_stopped(exit_code: int) -> void:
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
	_failure_dialog.popup_centered()


func _restart() -> void:
	UiState.set_menu_open(false)
	get_tree().reload_current_scene.call_deferred()
