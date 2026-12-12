class_name VoxelTargetOutline
extends MeshInstance3D
## 地形和体素物体共用的单格轮廓。拾取在后端；这里仅绘制世界坐标下的格子。

# 略微放大，避免轮廓和体素表面共面闪烁。
const PADDING := 0.006


func _ready() -> void:
	set_as_top_level(true)
	hide()
	cast_shadow = GeometryInstance3D.SHADOW_CASTING_SETTING_OFF
	var material := StandardMaterial3D.new()
	material.shading_mode = BaseMaterial3D.SHADING_MODE_UNSHADED
	material.albedo_color = Color("ffd66b")
	material_override = material
	mesh = _make_wire_box()


## null / inactive 表示没有目标。四个向量保留体素体本身的旋转和缩放。
func apply_target(target: Variant) -> void:
	if not target is Dictionary or not bool(target.get("active", false)):
		hide()
		return
	var basis := Basis(target["edge_x"], target["edge_y"], target["edge_z"])
	var pose := Transform3D(basis, target["origin"])
	if global_transform != pose:
		global_transform = pose
	show()


func _make_wire_box() -> ImmediateMesh:
	var wire := ImmediateMesh.new()
	wire.surface_begin(Mesh.PRIMITIVE_LINES)
	for corner in 8:
		for bit in [1, 2, 4]:
			if (corner & bit) == 0:
				wire.surface_add_vertex(_corner_position(corner))
				wire.surface_add_vertex(_corner_position(corner | bit))
	wire.surface_end()
	return wire


func _corner_position(bits: int) -> Vector3:
	var high := 1.0 + PADDING
	return Vector3(
		high if (bits & 1) != 0 else -PADDING,
		high if (bits & 2) != 0 else -PADDING,
		high if (bits & 4) != 0 else -PADDING,
	)
