extends SceneTree

var failures := 0


func _check(condition: bool, reason: String) -> void:
	if not condition:
		failures += 1
		push_error("FAIL: " + reason)


func _initialize() -> void:
	call_deferred("_run")


func _run() -> void:
	var calls: Array = []
	VoxelMeshNode.mesh_fn = func(lod: int, _blocks: PackedByteArray, mask: int) -> PackedInt64Array:
		calls.append(Vector2i(lod, mask))
		return PackedInt64Array()
	VoxelMeshNode.lod_skirts_enabled = true
	VoxelMeshNode.mesh_supports_face_map = false
	var a := {"x": -1, "skirt_mask": 1}
	var b := {"x": 1, "skirt_mask": 2}
	var c := {"x": 2, "skirt_mask": 4}
	var group := VoxelGroupNode.new()
	root.add_child(group)
	group.set_raw_voxel_group_view(2, [a, b])
	var span := 32.0 * VoxelMeshNode.voxel_size
	var first := group.get_child(0) as VoxelMeshNode
	var second := group.get_child(1) as VoxelMeshNode
	_check(is_equal_approx(first.global_position.x, -span), "负坐标不额外乘 LOD")
	_check(is_equal_approx(second.global_position.x, span), "正坐标不额外乘 LOD")

	group.set_raw_voxel_group_view(2, [b, c])
	_check(group.get_child_count() == 3, "隐藏的 A 仍留在池内")
	_check(not first.visible and second.visible and group.get_child(1) == second, "隐藏 A，复用 B")
	group.set_raw_voxel_group_view(2, [a])
	_check(first.visible and not second.visible and group.get_child_count() == 3, "同键复用 A")
	_check(calls == [Vector2i(2, 1), Vector2i(2, 2), Vector2i(2, 2), Vector2i(2, 4), Vector2i(2, 1)],
		"子节点按输入顺序接收 LOD 和裙边掩码")

	group.reset_raw_voxel_group_view()
	group.reset_raw_voxel_group_view()
	await process_frame
	_check(group.get_child_count() == 0 and not is_instance_valid(first), "重复清理后释放全部节点")
	group.set_raw_voxel_group_view(2, [a])
	_check(group.get_child_count() == 1, "清空后可重新使用")
	root.remove_child(group)
	await process_frame
	_check(group.get_child_count() == 0, "组退出场景树也释放子节点")
	group.free()
	VoxelMeshNode.mesh_fn = Callable()
	VoxelMeshNode.mesh_supports_face_map = true
	print("VOXEL_GROUP failures=%d" % failures)
	quit(1 if failures else 0)
