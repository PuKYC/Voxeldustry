extends RefCounted
## 只接收后端校验后的建档字段，不持有原存档或运行状态。

var packages := PackedStringArray()
var params: Dictionary = {}
var rules: Dictionary = {}


func read_slot(manager: Object, path: String) -> String:
	if not is_instance_valid(manager) or not manager.has_method(&"get_world_creation_config"):
		return "当前扩展不支持复制世界配置。"
	var data: Variant = manager.call(&"get_world_creation_config", path)
	if not data is Dictionary:
		return "无法读取原档配置。"
	if data.has("error"):
		return str(data.error)
	if not data.get("packages") is PackedStringArray or not data.get("params") is Dictionary \
			or not data.get("rules") is Dictionary:
		return "原档配置字段不完整。"
	packages = data.packages
	params = data.params
	rules = data.rules
	return ""
