extends RefCounted
## 每组独有的子节点池。宿主负责场景生命周期，池不持有宿主引用。

## chunk key（Vector3i）-> 子 VoxelMeshNode。按 chunk key 复用，避免每次重建。
var _children: Dictionary = {}


func acquire(host: Node3D, key: Vector3i) -> VoxelMeshNode:
	var child: VoxelMeshNode = _children.get(key)
	if child == null:
		child = VoxelMeshNode.new()
		host.add_child(child)
		_children[key] = child
	child.visible = true
	return child


## 未出现的块清空后隐藏，同一坐标再次出现时复用。
func hide_unseen(seen: Dictionary) -> void:
	for key in _children:
		if seen.has(key):
			continue
		var child: VoxelMeshNode = _children[key]
		if is_instance_valid(child):
			child.reset_raw_voxel_view()
			child.visible = false


## 组件移除、节点回收或退出树时释放全部节点。允许重复调用。
func clear() -> void:
	for key in _children:
		var child: VoxelMeshNode = _children[key]
		if is_instance_valid(child):
			child.reset_raw_voxel_view()
			child.queue_free()
	_children.clear()
