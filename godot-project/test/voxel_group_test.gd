extends SceneTree

const CLIENT := preload("res://bevy_client/bevy_client.gd")

var failures := 0


func _check(condition: bool, reason: String) -> void:
	if not condition:
		failures += 1
		push_error("FAIL: " + reason)


func _initialize() -> void:
	call_deferred("_run")


func _run() -> void:
	var saved_voxel_size: float = VoxelMeshNode.voxel_size
	var saved_mesh_fn: Callable = VoxelMeshNode.mesh_fn
	var saved_face_map: PackedByteArray = VoxelMeshNode.face_material_map
	var saved_skirts: bool = VoxelMeshNode.lod_skirts_enabled

	var face_map := PackedByteArray()
	face_map.resize(256 * 6)
	face_map[0] = 7
	face_map[1535] = 9
	VoxelMeshNode.set_face_material_map(face_map)
	VoxelMeshNode.lod_skirts_enabled = true
	var calls: Array = []
	var received_maps: Array = []
	VoxelMeshNode.mesh_fn = func(lod: int, _blocks: PackedByteArray, mask: int, received_map: PackedByteArray) -> PackedInt64Array:
		calls.append(Vector2i(lod, mask))
		received_maps.append(received_map)
		return PackedInt64Array()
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
	_check(received_maps.size() == calls.size(),
		"每次 mesher 调用都透传第 4 个材质表参数")
	var all_maps_match := received_maps.size() == calls.size()
	for received in received_maps:
		if not (received is PackedByteArray) or (received as PackedByteArray) != face_map:
			all_maps_match = false
	_check(all_maps_match, "四参数 mesher 收到完整 face_material_map")

	# 缺失契约：清空旧静态绑定并返回明确诊断，不调用旧三参数或回退。
	VoxelMeshNode.mesh_fn = Callable(self, "_empty_mesh")
	VoxelMeshNode.set_face_material_map(face_map)
	var old_fixture := OldContractFixture.new()
	var old_client = CLIENT.new()
	old_client._mgr = old_fixture
	var old_diagnostic: String = old_client._apply_voxel_table()
	_check(old_diagnostic.contains("block_names"), "缺失 block_names 返回明确契约诊断")
	_check(not VoxelMeshNode.mesh_fn.is_valid(), "缺失 block_names 清除旧 mesh_fn")
	_check(VoxelMeshNode.face_material_map.is_empty(), "缺失 block_names 清除旧 face_material_map")
	old_client.free()
	old_fixture.free()

	VoxelMeshNode.mesh_fn = Callable(self, "_empty_mesh")
	VoxelMeshNode.set_face_material_map(face_map)
	var no_halo_fixture := NoHaloContractFixture.new()
	var no_halo_client = CLIENT.new()
	no_halo_client._mgr = no_halo_fixture
	var no_halo_diagnostic: String = no_halo_client._apply_voxel_table()
	_check(no_halo_diagnostic.contains("mesh_voxel_halo"), "缺失四参数 mesher 返回明确契约诊断")
	_check(not VoxelMeshNode.mesh_fn.is_valid() and VoxelMeshNode.face_material_map.is_empty(),
		"缺失四参数 mesher 清除旧静态绑定")
	no_halo_client.free()
	no_halo_fixture.free()

	VoxelMeshNode.mesh_fn = Callable(self, "_empty_mesh")
	VoxelMeshNode.set_face_material_map(face_map)
	var bare_fixture := Node.new()
	var bare_client = CLIENT.new()
	bare_client._mgr = bare_fixture
	var bare_diagnostic: String = bare_client._apply_voxel_table()
	_check(bare_diagnostic.contains("get_voxel_table"), "缺少体素表入口返回明确诊断")
	_check(not VoxelMeshNode.mesh_fn.is_valid() and VoxelMeshNode.face_material_map.is_empty(),
		"缺少 get_voxel_table 也清除旧静态绑定")
	bare_client.free()
	bare_fixture.free()

	VoxelMeshNode.mesh_fn = Callable(self, "_empty_mesh")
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
	# 恢复旧静态状态，避免测试间残留。
	VoxelMeshNode.mesh_fn = saved_mesh_fn
	VoxelMeshNode.face_material_map = saved_face_map
	VoxelMeshNode.voxel_size = saved_voxel_size
	VoxelMeshNode.lod_skirts_enabled = saved_skirts
	print("VOXEL_GROUP failures=%d" % failures)
	quit(1 if failures else 0)


func _empty_mesh(_lod: int, _blocks: PackedByteArray, _mask: int, _face_map: PackedByteArray) -> PackedInt64Array:
	return PackedInt64Array()


class OldContractFixture extends Node:
	func get_voxel_table() -> Dictionary:
		return {"voxel_size": 0.45}


class NoHaloContractFixture extends Node:
	func get_voxel_table() -> Dictionary:
		return {
			"voxel_size": 0.45,
			"block_names": PackedStringArray([
				"air", "stone", "dirt", "grass", "sand", "snow", "wood", "leaf",
			]),
		}
