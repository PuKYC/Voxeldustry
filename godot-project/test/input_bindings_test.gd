extends SceneTree
## 输入绑定层 / 动作簇 / 动作按钮 headless 测试（无渲染、无 BevyClient）。
##
## 覆盖：
## 1. InputBindings.resolve_touch：CONTEXT / SPLIT 槽位数量、role 顺序、文案、
##    主按钮 target=BLOCK 切到 break_block、stunned（present 但不可用）置灰不隐藏、
##    interact 随 interact_enabled 显隐、无通道表时的 action->channel 兜底；
## 2. InputBindings.hint_text：触屏为空、键鼠含真实键名（LMB / Space 等）；
## 3. InputBindings.remap_actions：CONTEXT + target=BLOCK 时 attack -> break_block，SPLIT 原样；
## 4. ActionCluster：主按钮钉在簇右下（左手左下）、interact 出现前后主按钮不位移、
##    按钮不出簇、无槽位时按钮数 0；
## 5. ActionButton：真实矩形 / 溢出、独立输入源、模式语义、预设切换及键盘焦点释放；
## 6. BevyInputContext：INTERACTION 载荷 -> interaction_target_changed（去抖 / 实体切换复位）、
##    channel_states 快照。
##
## 运行：
##   /tmp/Godot_v4.7.2-stable_linux.arm64 --headless --path godot-project \
##       --script res://test/input_bindings_test.gd

const TOL := 0.6

## 测试用通道表（mask 位与 Rust 侧不必一致，只要互不重叠即可）。
const CHANNELS: Array = [
	{ "key": "move", "mask": 1, "mode": "axis2d", "actions": ["move_forward", "move_back", "move_left", "move_right"] },
	{ "key": "jump", "mask": 2, "mode": "button", "actions": ["jump"] },
	{ "key": "glide", "mask": 4, "mode": "hold", "actions": ["glide"] },
	{ "key": "flight", "mask": 8, "mode": "toggle", "actions": ["flight_toggle"] },
	{ "key": "interact", "mask": 16, "mode": "button", "actions": ["interact"] },
	{ "key": "attack", "mask": 32, "mode": "button", "actions": ["attack"] },
	{ "key": "break_block", "mask": 64, "mode": "button", "actions": ["break_block"] },
	{ "key": "place_block", "mask": 128, "mode": "button", "actions": ["place_block"] },
	{ "key": "sprint", "mask": 256, "mode": "button", "actions": ["sprint"] },
]

const ALL_ACTIONS: Array = [
	"attack", "break_block", "place_block", "jump", "interact", "glide", "flight_toggle", "sprint",
]

var _failures: PackedStringArray = PackedStringArray()
var _checks := 0


func _initialize() -> void:
	_run.call_deferred()


func _run() -> void:
	await process_frame
	print("[input_bindings] boot scheme=%d" % UiState.scheme)
	_ensure_actions()
	_test_resolve_context()
	_test_resolve_split()
	_test_states_and_fallback()
	_test_hints()
	_test_remap()
	await _test_cluster()
	await _test_cluster_region()
	await _test_short_mobile_cluster()
	await _test_host_rebind()
	await _test_host_external_slots()
	await _test_button()
	await _test_virtual_button()
	await _test_focus_button()
	await _test_input_context()
	await _test_bevy_input()
	_release_actions()
	_finish()


# ───────────────────────── 1. resolve_touch ─────────────────────────

func _test_resolve_context() -> void:
	var context := { "target_kind": InputBindings.TARGET_NONE, "interact_enabled": false }
	var entries := InputBindings.resolve_touch(
		InputBindings.Layout.CONTEXT, CHANNELS, _states(), context)
	_check(entries.size() == 6, "CONTEXT：6 个配置槽（实际 %d）" % entries.size())
	var roles: Array = []
	for entry in entries:
		roles.append(String(entry["role"]))
	_check(roles == ["primary", "secondary", "jump", "interact", "glide", "flight"],
		"CONTEXT：role 顺序稳定（实际 %s）" % str(roles))

	var primary := InputBindings.entry_for_role(entries, "primary")
	_check(String(primary.get("action", "")) == "attack", "CONTEXT：primary 默认 attack")
	_check(String(primary.get("label", "")) == "Attack", "CONTEXT：primary 文案 Attack")
	_check(bool(primary.get("visible", false)) and bool(primary.get("available", false)),
		"CONTEXT：primary 可见且可用")
	_check(String(primary.get("size_role", "")) == "main", "CONTEXT：primary 尺寸角色 main")
	_check(primary.get("mode") == "button", "CONTEXT：普通按钮使用通道 button 模式")
	var secondary := InputBindings.entry_for_role(entries, "secondary")
	_check(String(secondary.get("action", "")) == "place_block", "CONTEXT：secondary = place_block")
	_check(String(secondary.get("label", "")) == "Place", "CONTEXT：secondary 文案 Place")
	var jump := InputBindings.entry_for_role(entries, "jump")
	_check(String(jump.get("size_role", "")) == "jump", "CONTEXT：jump 尺寸角色 jump")
	var interact := InputBindings.entry_for_role(entries, "interact")
	_check(not bool(interact.get("visible", true)), "CONTEXT：interact_enabled=false 时 interact 隐藏")
	_check(bool(InputBindings.entry_for_role(entries, "glide").get("visible", false)),
		"CONTEXT：glide 通道 present 时可见")
	_check(bool(InputBindings.entry_for_role(entries, "flight").get("visible", false)),
		"CONTEXT：flight 通道 present 时可见")
	_check(InputBindings.entry_for_role(entries, "glide").get("mode") == "hold",
		"CONTEXT：glide 继承 hold 模式")
	_check(InputBindings.entry_for_role(entries, "flight").get("mode") == "toggle",
		"CONTEXT：flight 继承 toggle 模式")

	# target = BLOCK：主按钮候选顺序反转。
	var mixed_modes := CHANNELS.duplicate(true)
	mixed_modes[6]["mode"] = "hold"
	var block_entries := InputBindings.resolve_touch(
		InputBindings.Layout.CONTEXT, mixed_modes, _states(),
		{ "target_kind": InputBindings.TARGET_BLOCK, "interact_enabled": false })
	var block_primary := InputBindings.entry_for_role(block_entries, "primary")
	_check(String(block_primary.get("action", "")) == "break_block",
		"CONTEXT+BLOCK：主按钮变 break_block（实际 %s）" % str(block_primary.get("action", "")))
	_check(String(block_primary.get("label", "")) == "Break", "CONTEXT+BLOCK：文案 Break")
	_check(block_primary.get("mode") == "hold", "CONTEXT+BLOCK：模式跟随实际候选通道")

	# interact_enabled 控制 interact 显隐。
	var interact_entries := InputBindings.resolve_touch(
		InputBindings.Layout.CONTEXT, CHANNELS, _states(),
		{ "target_kind": InputBindings.TARGET_NONE, "interact_enabled": true })
	var interact_on := InputBindings.entry_for_role(interact_entries, "interact")
	_check(bool(interact_on.get("visible", false)) and bool(interact_on.get("available", false)),
		"CONTEXT：interact_enabled=true 时 interact 可见可用")
	_check(String(interact_on.get("label", "")) == "Interact", "CONTEXT：interact 文案 Interact")

	# 通道表里没有 interact 时，即使 interact_enabled 也不显示。
	var states_without_interact := _states()
	states_without_interact.erase("interact")
	var no_interact := InputBindings.resolve_touch(
		InputBindings.Layout.CONTEXT, CHANNELS, states_without_interact,
		{ "target_kind": InputBindings.TARGET_NONE, "interact_enabled": true })
	_check(not bool(InputBindings.entry_for_role(no_interact, "interact").get("visible", true)),
		"CONTEXT：通道缺失时 interact 仍隐藏")


func _test_resolve_split() -> void:
	var entries := InputBindings.resolve_touch(
		InputBindings.Layout.SPLIT, CHANNELS, _states(),
		{ "target_kind": InputBindings.TARGET_NONE, "interact_enabled": false })
	_check(entries.size() == 7, "SPLIT：7 个配置槽（实际 %d）" % entries.size())
	var roles: Array = []
	for entry in entries:
		roles.append(String(entry["role"]))
	_check(roles == ["attack", "break_block", "place_block", "jump", "interact", "glide", "flight"],
		"SPLIT：role 顺序稳定（实际 %s）" % str(roles))
	_check(String(InputBindings.entry_for_role(entries, "attack").get("action", "")) == "attack",
		"SPLIT：attack 独立按钮")
	_check(String(InputBindings.entry_for_role(entries, "break_block").get("action", "")) == "break_block",
		"SPLIT：break_block 独立按钮")
	_check(String(InputBindings.entry_for_role(entries, "place_block").get("action", "")) == "place_block",
		"SPLIT：place_block 独立按钮")
	_check(String(InputBindings.entry_for_role(entries, "attack").get("size_role", "")) == "sub",
		"SPLIT：无 main，攻击按钮为 sub")
	_check(String(InputBindings.entry_for_role(entries, "jump").get("size_role", "")) == "jump",
		"SPLIT：jump 仍是 jump 尺寸角色")
	_check(not bool(InputBindings.entry_for_role(entries, "interact").get("visible", true)),
		"SPLIT：interact_enabled=false 时隐藏")

	# SPLIT 下 target=BLOCK 不改变动作（按钮已拆分，不做代打）。
	var block_entries := InputBindings.resolve_touch(
		InputBindings.Layout.SPLIT, CHANNELS, _states(),
		{ "target_kind": InputBindings.TARGET_BLOCK, "interact_enabled": false })
	_check(String(InputBindings.entry_for_role(block_entries, "attack").get("action", "")) == "attack",
		"SPLIT+BLOCK：attack 保持 attack")


# ───────────────────────── 2. 状态 / 兜底 ─────────────────────────

func _test_states_and_fallback() -> void:
	# stunned：present 仍为 true，但 available 全 false -> 可见 + 置灰，不隐藏。
	var stunned := {}
	for key: String in _states().keys():
		stunned[key] = [true, false]
	var stunned_entries := InputBindings.resolve_touch(
		InputBindings.Layout.CONTEXT, CHANNELS, stunned,
		{ "target_kind": InputBindings.TARGET_NONE, "interact_enabled": false })
	var stunned_primary := InputBindings.entry_for_role(stunned_entries, "primary")
	_check(bool(stunned_primary.get("visible", false)), "stunned：primary 仍 visible")
	_check(not bool(stunned_primary.get("available", true)), "stunned：primary available=false")
	_check(String(stunned_primary.get("action", "")) == "attack",
		"stunned：全不可用时取第一个 present 候选 attack")
	# 第一个候选不可用、第二个可用时取第二个。
	var mixed := _states()
	mixed["attack"] = [true, false]
	mixed["break_block"] = [true, true]
	var mixed_primary := InputBindings.entry_for_role(InputBindings.resolve_touch(
		InputBindings.Layout.CONTEXT, CHANNELS, mixed,
		{ "target_kind": InputBindings.TARGET_NONE, "interact_enabled": false }), "primary")
	_check(String(mixed_primary.get("action", "")) == "break_block",
		"候选回退：attack 不可用 -> 取可用的 break_block")
	_check(bool(mixed_primary.get("available", false)), "候选回退：break_block available=true")

	# 全无 present：全部隐藏，action 保持第一个候选。
	var absent := {}
	var absent_entries := InputBindings.resolve_touch(
		InputBindings.Layout.CONTEXT, CHANNELS, absent,
		{ "target_kind": InputBindings.TARGET_NONE, "interact_enabled": false })
	for entry in absent_entries:
		_check(not bool(entry.get("visible", true)), "无通道：%s 不可见" % str(entry["role"]))
		_check(not bool(entry.get("available", true)), "无通道：%s 不可用" % str(entry["role"]))
	_check(String(InputBindings.entry_for_role(absent_entries, "primary").get("action", "")) == "attack",
		"无通道：primary 保持第一个候选 attack")

	# channels 为空时按 action 名当 channel key 兜底（测试注入方便）。
	var fallback_states := { "attack": [true, true] }
	var fallback_entries := InputBindings.resolve_touch(
		InputBindings.Layout.CONTEXT, [], fallback_states,
		{ "target_kind": InputBindings.TARGET_NONE, "interact_enabled": false })
	var fallback_primary := InputBindings.entry_for_role(fallback_entries, "primary")
	_check(bool(fallback_primary.get("visible", false)) and bool(fallback_primary.get("available", false)),
		"兜底：无通道表时按动作名匹配 states")
	_check(fallback_primary.get("mode") == "button", "兜底：无通道表时使用 button 模式")


# ───────────────────────── 3. hint_text ─────────────────────────

func _test_hints() -> void:
	_ensure_hint_events()
	var context := { "target_kind": InputBindings.TARGET_NONE, "interact_enabled": false }
	var layout := UiState.ActionLayout.CONTEXT
	var entries := InputBindings.resolve_touch(layout, CHANNELS, _states(), context)
	_check(InputBindings.hint_text(UiState.Scheme.TOUCH, layout, entries) == "",
		"hint：触屏方案返回空串")
	var text := InputBindings.hint_text(UiState.Scheme.KBM, layout, entries)
	_check(text.contains("Attack"), "hint：含 Attack（实际 \"%s\"）" % text)
	_check(text.contains("LMB"), "hint：鼠标左键显示 LMB（实际 \"%s\"）" % text)
	_check(text.contains("Place"), "hint：含 Place（实际 \"%s\"）" % text)
	_check(text.contains("Jump"), "hint：含 Jump（实际 \"%s\"）" % text)
	_check(text.contains("Space"), "hint：跳跃显示 Space（实际 \"%s\"）" % text)
	_check(text.contains("[") and text.contains("]"), "hint：按键名带方括号")
	var block_entries := InputBindings.resolve_touch(layout, CHANNELS, _states(),
		{ "target_kind": InputBindings.TARGET_BLOCK, "interact_enabled": false })
	var block_text := InputBindings.hint_text(UiState.Scheme.KBM, layout, block_entries)
	_check(block_text.contains("Break"), "hint+BLOCK：主提示变 Break（实际 \"%s\"）" % block_text)


# ───────────────────────── 4. remap_actions ─────────────────────────

func _test_remap() -> void:
	var context := InputBindings.TARGET_NONE
	var remapped := InputBindings.remap_actions(
		["attack", "jump"], InputBindings.Layout.CONTEXT, CHANNELS, _states(), context)
	_check(remapped == ["attack", "jump"], "remap：target=NONE 保持 attack")
	var block := InputBindings.remap_actions(
		["attack", "jump"], InputBindings.Layout.CONTEXT, CHANNELS, _states(),
		InputBindings.TARGET_BLOCK)
	_check(block == ["break_block", "jump"], "remap：target=BLOCK 时 attack -> break_block（实际 %s）" % str(block))
	var entity := InputBindings.remap_actions(
		["attack"], InputBindings.Layout.CONTEXT, CHANNELS, _states(),
		InputBindings.TARGET_ENTITY)
	_check(entity == ["attack"], "remap：target=ENTITY 保持 attack")
	var split := InputBindings.remap_actions(
		["attack"], InputBindings.Layout.SPLIT, CHANNELS, _states(),
		InputBindings.TARGET_BLOCK)
	_check(split == ["attack"], "remap：SPLIT 原样返回")
	# 去重：attack 与 break_block 同时按下时只提交一个 break_block。
	var dedupe := InputBindings.remap_actions(
		["attack", "break_block"], InputBindings.Layout.CONTEXT, CHANNELS, _states(),
		InputBindings.TARGET_BLOCK)
	_check(dedupe == ["break_block"], "remap：映射后去重（实际 %s）" % str(dedupe))
	# break_block 不可用时不代打。
	var stunned := _states()
	stunned["break_block"] = [true, false]
	var not_available := InputBindings.remap_actions(
		["attack"], InputBindings.Layout.CONTEXT, CHANNELS, stunned,
		InputBindings.TARGET_BLOCK)
	_check(not_available == ["attack"], "remap：break_block 不可用时保持 attack")


# ───────────────────────── 5. ActionCluster ─────────────────────────

func _test_cluster() -> void:
	var viewport := SubViewport.new()
	viewport.size = Vector2i(900, 620)
	root.add_child(viewport)
	await process_frame

	var cluster := ActionCluster.new()
	viewport.add_child(cluster)
	await process_frame
	cluster.set_left_handed(false)
	var context := { "target_kind": InputBindings.TARGET_NONE, "interact_enabled": false }
	cluster.apply_slots(InputBindings.resolve_touch(
		InputBindings.Layout.CONTEXT, CHANNELS, _states(), context))
	await process_frame
	await process_frame

	var rects := cluster.slot_rects()
	_check(rects.has("primary"), "cluster：primary 已排布")
	_check(rects.has("secondary") and rects.has("jump"), "cluster：secondary / jump 已排布")
	var main_button := cluster.button_for("primary")
	_check(main_button != null and main_button.visible, "cluster：主按钮已创建且可见")
	_check(cluster.buttons().size() == 5,
		"cluster：可见按钮 5 个（interact 隐藏，实际 %d）" % cluster.buttons().size())
	var cluster_size := cluster.size
	_check(cluster_size.x > 0.0 and cluster_size.y > 0.0, "cluster：尺寸非零")
	var main_rect: Rect2 = rects["primary"]
	_check(absf(main_rect.end.x - (cluster_size.x - ActionCluster.PADDING)) <= TOL,
		"cluster：主按钮贴簇右边（right=%.1f size=%.1f）" % [main_rect.end.x, cluster_size.x])
	_check(absf(main_rect.end.y - (cluster_size.y - ActionCluster.PADDING)) <= TOL,
		"cluster：主按钮贴簇下边")
	_check(main_button.position.is_equal_approx(main_rect.position),
		"cluster：主按钮实际位置与 slot_rects 一致")
	for role in rects:
		var rect: Rect2 = rects[role]
		_check(rect.position.x >= -TOL and rect.position.y >= -TOL
				and rect.end.x <= cluster_size.x + TOL and rect.end.y <= cluster_size.y + TOL,
			"cluster：%s 不越出簇" % str(role))

	# interact 出现：簇变大，但主按钮距簇右 / 下边距离不变（槽位 bottom_end 固定右/下边）。
	var right_margin := cluster_size.x - main_rect.end.x
	var bottom_margin := cluster_size.y - main_rect.end.y
	cluster.apply_slots(InputBindings.resolve_touch(
		InputBindings.Layout.CONTEXT, CHANNELS, _states(),
		{ "target_kind": InputBindings.TARGET_NONE, "interact_enabled": true }))
	await process_frame
	var grown := cluster.size
	var rects2 := cluster.slot_rects()
	_check(rects2.has("interact"), "cluster：interact_enabled 后 interact 按钮出现")
	var main_rect2: Rect2 = rects2["primary"]
	_check(grown.x > cluster_size.x + TOL or grown.y > cluster_size.y + TOL,
		"cluster：interact 出现后簇变大（%.1fx%.1f -> %.1fx%.1f）" % [cluster_size.x, cluster_size.y, grown.x, grown.y])
	_check(absf((grown.x - main_rect2.end.x) - right_margin) <= TOL,
		"cluster：interact 出现前后主按钮距右边不变")
	_check(absf((grown.y - main_rect2.end.y) - bottom_margin) <= TOL,
		"cluster：interact 出现前后主按钮距下边不变")

	# 左手：落 bottom_begin，主按钮钉左下角。
	cluster.set_left_handed(true)
	await process_frame
	var rects3 := cluster.slot_rects()
	var main_rect3: Rect2 = rects3["primary"]
	_check(cluster.align == HudWidget.Align.BEGIN, "cluster：左手模式改 align=BEGIN")
	_check(absf(main_rect3.position.x - ActionCluster.PADDING) <= TOL,
		"cluster：左手主按钮贴簇左边（left=%.1f）" % main_rect3.position.x)
	_check(absf(main_rect3.end.y - (cluster.size.y - ActionCluster.PADDING)) <= TOL,
		"cluster：左手主按钮仍贴簇下边")
	for role in rects3:
		var rect: Rect2 = rects3[role]
		_check(rect.position.x >= -TOL and rect.position.y >= -TOL
				and rect.end.x <= cluster.size.x + TOL and rect.end.y <= cluster.size.y + TOL,
			"cluster：左手模式 %s 不越出簇" % str(role))
	cluster.set_left_handed(false)

	# 无槽位（无 client / 无通道表）：按钮数 0，簇尺寸归零。
	cluster.apply_slots([])
	await process_frame
	_check(cluster.buttons().is_empty(), "cluster：无槽位时按钮数 0")
	_check(cluster.size.is_equal_approx(Vector2.ZERO), "cluster：无槽位时尺寸归零")
	cluster.queue_free()
	viewport.queue_free()
	await process_frame


func _test_cluster_region() -> void:
	var viewport := SubViewport.new()
	viewport.size = Vector2i(620, 420)
	root.add_child(viewport)
	var slot := HudSlot.new()
	slot.edge = HudSlot.Edge.BOTTOM
	slot.align = HudSlot.Align.END
	slot.reserve = Vector2(0.0, 10.0)
	slot.set_inset(Vector4(11.0, 17.0, 9.0, 13.0))
	slot.position = Vector2(23.0, 19.0)
	slot.size = Vector2(380.0, 280.0)
	viewport.add_child(slot)
	var cluster := ActionCluster.new()
	slot.add_child(cluster)
	var core := InputBindings.resolve_touch(InputBindings.Layout.CONTEXT, CHANNELS, _states(),
		{"interact_enabled": true})
	var optional := _mod_slot()
	cluster.apply_slots(core)
	await process_frame
	slot.layout_rects()
	var before_pin := cluster.button_for("primary").get_global_rect()
	cluster.apply_slots(core + [optional])
	await process_frame
	slot.layout_rects()
	_check(cluster.slot_rects().has(optional.role), "region: optional fits in a larger slot")
	_check(cluster.button_for("primary").get_global_rect() == before_pin,
		"region: a fitting shortcut cannot displace the primary anchor")
	_check_hit_rects(cluster, slot)

	var sink := _StubVirtualInput.new()
	cluster.set_virtual_input(sink)
	var shortcut := cluster.button_for(optional.role)
	_touch(shortcut, 2, true)
	# 148 x 96 usable after padding: exactly six 44 x 44 hit targets with 8 px gaps.
	# Change insets without changing the viewport or slot size.
	slot.set_inset(Vector4(11.0, 17.0, 197.0, 133.0))
	await process_frame
	await process_frame
	slot.layout_rects()
	_check(cluster.buttons().size() == core.size(), "region: all six core roles fit at minimum size")
	_check(not shortcut.visible and not cluster.slot_rects().has(optional.role),
		"region: optional shortcut hides when only core roles fit")
	_check(sink.events == [[shortcut.get_instance_id(), optional.action, 1.0],
		[shortcut.get_instance_id(), optional.action, 0.0]], "region: overflow releases the held shortcut")
	_check_hit_rects(cluster, slot)
	var with_overflow := cluster.slot_rects()
	cluster.apply_slots(core)
	_check(cluster.slot_rects() == with_overflow, "region: no-fit optional does not change core layout")
	cluster.set_left_handed(true)
	slot.align = HudSlot.Align.BEGIN
	slot.layout_rects()
	var left_anchor := cluster.button_for("primary").get_global_rect()
	_check(is_equal_approx(left_anchor.position.x, slot.position.x + slot.inset.x + ActionCluster.PADDING),
		"region: mirrored primary respects left inset")
	_check_hit_rects(cluster, slot)
	viewport.queue_free()
	await process_frame


func _test_short_mobile_cluster() -> void:
	var saved_size := root.size
	var saved_factor := root.content_scale_factor
	var saved_layout := UiState.action_layout
	var saved_scheme := UiState.scheme
	var saved_scale := UiState.user_scale
	UiState.action_layout = UiState.ActionLayout.SPLIT
	root.size = Vector2i(2400, 900)
	var ui := (load("res://ui/ui_root.tscn") as PackedScene).instantiate() as UiRoot
	ui.debug_force_mobile = true
	ui.load_persisted_settings = false
	root.add_child(ui)
	ui._set_scheme(UiState.Scheme.TOUCH)
	ui.set_ui_scale(1.3)
	var host := ui.action_host
	host.apply_channels(CHANNELS)
	host.set_interaction_target(InputBindings.TARGET_BLOCK, true)
	var cluster := host.cluster()
	await process_frame
	await process_frame
	var slot := cluster.get_parent() as HudSlot
	slot.layout_rects()
	var core: Dictionary = {}
	for role in cluster.slot_rects():
		core[role] = cluster.button_for(role).get_global_rect()
	_check(core.size() == 7 and core.has("flight"), "short mobile: all seven split roles fit at maximum UI zoom")
	var pause := ui.registry.get_widget(&"pause_button")
	var optional := _mod_slot()
	host.set_external_slots([optional])
	slot.layout_rects()
	for role in core:
		_check(cluster.button_for(role).get_global_rect() == core[role],
			"short mobile: Mod pin never displaces " + role)
	_check_hit_rects(cluster, slot)
	_check(not cluster.get_global_rect().intersects(pause.get_global_rect()), "short mobile: cluster clears the Pause button")
	ui.queue_free()
	await process_frame
	root.size = saved_size
	root.content_scale_factor = saved_factor
	UiState.action_layout = saved_layout
	UiState.scheme = saved_scheme
	UiState.user_scale = saved_scale


func _check_hit_rects(cluster: ActionCluster, slot: HudSlot) -> void:
	var content := slot.content_rect()
	content.position += slot.get_global_position()
	var checked: Array[Rect2] = []
	for role in cluster.slot_rects():
		var button := cluster.button_for(role)
		var actual := button.get_global_rect()
		_check(content.encloses(actual), "region: %s actual hit rect is enclosed" % role)
		_check(button.get_rect() == cluster.slot_rects()[role], "region: %s reports actual hit rect" % role)
		_check(actual.size.x >= ActionButton.MIN_SIZE and actual.size.y >= ActionButton.MIN_SIZE,
			"region: %s respects the minimum hit size" % role)
		for other in checked:
			_check(not actual.intersects(other), "region: %s does not overlap another hit rect" % role)
		checked.append(actual)


func _mod_slot() -> Dictionary:
	return {"role": "mod:test:sample", "action": "mod_test", "label": "Long Mod Shortcut Label",
		"mode": "hold", "visible": true, "available": true, "size_role": "sub", "active": false}


# ───────────────────────── 6. ActionButtonHost ─────────────────────────

func _test_host_rebind() -> void:
	var previous_layout := UiState.action_layout
	var previous_scheme := UiState.scheme
	var viewport := _make_host_viewport()
	var ui := viewport.get_child(0) as _StubHostRoot
	var host := ui.host
	var sink := ui.client.input
	var primary := host.cluster().button_for("primary")
	var jump := host.cluster().button_for("jump")
	_check(host.cluster().button_for("glide").mode() == "hold", "host: hold mode reaches the button")
	_check(host.cluster().button_for("flight").mode() == "toggle", "host: toggle mode reaches the button")
	_touch(primary, 0, true)
	host.set_interaction_target(InputBindings.TARGET_BLOCK, false)
	_touch(primary, 0, false)
	_check(primary.action_name() == "break_block" and sink.events == [
		[primary.get_instance_id(), "attack", 1.0], [primary.get_instance_id(), "attack", 0.0]],
		"host: action change releases exactly the previous resolved action through client.input")

	_touch(primary, 1, true)
	_touch(jump, 2, true)
	UiState.action_layout = UiState.ActionLayout.SPLIT
	host.refresh_settings()
	_check(not primary.visible and primary.action_name().is_empty() and not primary.is_holding(),
		"host: obsolete role loses its hit rect, action and held state")
	_check(not host.cluster().slot_rects().has("primary") and jump.visible,
		"host: shared role remains but obsolete role is not laid out")
	_check(sink.events.slice(2) == [[primary.get_instance_id(), "break_block", 1.0],
		[jump.get_instance_id(), "jump", 1.0], [primary.get_instance_id(), "break_block", 0.0],
		[jump.get_instance_id(), "jump", 0.0]], "host: preset change releases all, including shared roles")
	_touch(jump, 2, false)
	_check(sink.events.size() == 6, "host: old finger-up after preset change cannot release another action")

	var split := host.cluster().button_for("break_block")
	_touch(split, 3, true)
	host.set_channel_state("break_block", true, false)
	_check(split.visible and not split.is_holding() and sink.events.back() ==
		[split.get_instance_id(), "break_block", 0.0], "host: unavailable role releases and stays visible")
	host.set_channel_state("break_block", true, true)
	_check(not split.is_holding(), "host: restoring availability does not resume old contact")
	viewport.queue_free()
	await process_frame
	UiState.action_layout = previous_layout
	UiState.scheme = previous_scheme


func _test_host_external_slots() -> void:
	var previous_layout := UiState.action_layout
	var previous_scheme := UiState.scheme
	var viewport := _make_host_viewport()
	var ui := viewport.get_child(0) as _StubHostRoot
	var host := ui.host
	var optional := _mod_slot()
	host.set_external_slots([{"role": "jump", "action": "invalid"}, optional, optional])
	var pinned := host.cluster().button_for(optional.role)
	_check(pinned != null and pinned.visible and host.cluster().button_for("jump").action_name() == "jump",
		"host: unique namespaced shortcut accepted without replacing core")
	_touch(pinned, 4, true)
	host.set_external_slots([])
	_check(host.cluster().button_for(optional.role) == null and not pinned.is_inside_tree(),
		"host: unpin removes the stale Mod button")
	_check(ui.client.input.events == [[pinned.get_instance_id(), optional.action, 1.0],
		[pinned.get_instance_id(), optional.action, 0.0]], "host: unpin releases a held shortcut")
	viewport.queue_free()
	await process_frame
	UiState.action_layout = previous_layout
	UiState.scheme = previous_scheme


func _make_host_viewport() -> SubViewport:
	UiState.action_layout = UiState.ActionLayout.CONTEXT
	UiState.scheme = UiState.Scheme.TOUCH
	var viewport := SubViewport.new()
	viewport.size = Vector2i(900, 620)
	root.add_child(viewport)
	var ui := _StubHostRoot.new()
	viewport.add_child(ui)
	ui.client = _StubClient.new()
	ui.client.input = _StubVirtualInput.new()
	ui.add_child(ui.client)
	ui.host = ActionButtonHost.new()
	ui.add_child(ui.host)
	ui.host.setup(ui, null)
	ui.host.apply_channels(CHANNELS)
	return viewport


# ───────────────────────── 7. ActionButton ─────────────────────────

func _test_button() -> void:
	var button := ActionButton.new()
	root.add_child(button)
	await process_frame
	button.set_action("jump")
	button.set_mode("button")
	button.apply_size(72.0)
	button.set_opacity(0.5)
	_check(absf(button.size.x - 72.0) <= TOL, "button：apply_size 生效（%.1f）" % button.size.x)
	_check(absf(button.modulate.a - 0.5) <= 0.01, "button：空闲 alpha = opacity（%.2f）" % button.modulate.a)

	var press := InputEventScreenTouch.new()
	press.index = 0
	press.pressed = true
	button._gui_input(press)
	_check(Input.is_action_pressed("jump"), "button：按下注入动作")
	_check(button.is_holding(), "button：按下时 is_holding=true")
	_check(button.modulate.a > 0.5, "button：按下时变亮")

	var lift := InputEventScreenTouch.new()
	lift.index = 0
	lift.pressed = false
	button._gui_input(lift)
	_check(not Input.is_action_pressed("jump"), "button：抬起释放动作")
	_check(not button.is_holding(), "button：抬起后 is_holding=false")

	# 不可用：立即释放，但控件矩形不变。
	var press2 := InputEventScreenTouch.new()
	press2.index = 1
	press2.pressed = true
	button._gui_input(press2)
	_check(Input.is_action_pressed("jump"), "button：再次按下")
	button.set_available(false)
	_check(not Input.is_action_pressed("jump"), "button：不可用时立即释放动作")
	_check(not button.is_holding(), "button：不可用时 is_holding=false")
	_check(absf(button.size.x - 72.0) <= TOL, "button：不可用时矩形不变")
	button.set_available(true)

	# toggle 模式：按下后 0.1s 自动释放，形成一次完整边沿。
	button.set_mode("toggle")
	var press3 := InputEventScreenTouch.new()
	press3.index = 2
	press3.pressed = true
	button._gui_input(press3)
	_check(button.is_holding(), "button：toggle 按下后保持")
	await create_timer(0.25).timeout
	_check(not button.is_holding(), "button：toggle 模式自动释放")
	_check(not Input.is_action_pressed("jump"), "button：toggle 自动释放动作")

	# present=false 隐藏。
	button.set_channel_state(false, true)
	_check(not button.visible, "button：present=false 时隐藏")
	button.set_channel_state(true, true)
	_check(button.visible, "button：present=true 时恢复可见")
	button.release()
	button.queue_free()
	await process_frame


func _test_virtual_button() -> void:
	var button := ActionButton.new()
	root.add_child(button)
	var sink := _StubVirtualInput.new()
	button.set_virtual_input(sink)
	button.set_action("flight_toggle")
	button.set_mode("toggle")
	var source := button.get_instance_id()
	var alpha := button.modulate.a
	_touch(button, 4, true)
	_touch(button, 4, true)
	_touch(button, 3, false)
	_touch(button, 5, true)
	_check(sink.events == [[source, "flight_toggle", "pulse"]],
		"virtual: toggle requests exactly once until the matching touch ends")
	_check(not button.is_active() and not button.is_holding() and button.modulate.a == alpha,
		"virtual: toggle does not locally latch, hold or highlight")
	_touch(button, 4, false)
	button.set_active(true)
	_touch(button, 5, true)
	_touch(button, 5, false)
	_check(sink.events.size() == 2 and sink.events.back() == [source, "flight_toggle", "pulse"],
		"virtual: fresh contact requests a new toggle")
	_check(button.is_active() and button.modulate.a > alpha, "virtual: only authoritative state sets active")
	button.set_active(false)
	_check(button.modulate.a == alpha, "virtual: authoritative false clears active")

	sink.events.clear()
	button.set_mode("hold")
	_touch(button, 6, true)
	_touch(button, 5, false)
	_check(button.is_holding() and sink.events == [[source, "flight_toggle", 1.0]],
		"virtual: hold ignores a different touch release")
	var cancel := InputEventScreenTouch.new()
	cancel.index = 6
	cancel.canceled = true
	button._gui_input(cancel)
	_check(not button.is_holding() and sink.events.back() == [source, "flight_toggle", 0.0],
		"virtual: canceled touch drops its source")

	sink.events.clear()
	button.set_mode("pulse")
	_touch(button, 7, true)
	_touch(button, 7, false)
	_check(sink.events == [[source, "flight_toggle", "pulse"]], "virtual: Mod button alias emits a pulse")
	button.queue_free()
	await process_frame


func _test_focus_button() -> void:
	var button := ActionButton.new()
	root.add_child(button)
	var sink := _StubVirtualInput.new()
	button.configure({"action": "mod_focus", "mode": "hold"})
	button.set_virtual_input(sink)
	_check(button.focus_mode == Control.FOCUS_NONE, "focus: HUD touch button not focusable by default")
	button.set_focusable(true)
	button.grab_focus()
	_check(button.has_focus(), "focus: Mod action can take native focus")
	var press := InputEventKey.new()
	press.keycode = KEY_ENTER
	press.pressed = true
	button._gui_input(press)
	var lift := InputEventKey.new()
	lift.keycode = KEY_SPACE
	button._gui_input(lift)
	_check(button.is_holding(), "focus: ui_accept down waits for the same key up")
	lift.keycode = KEY_ENTER
	button._gui_input(lift)
	var source := button.get_instance_id()
	_check(sink.events == [[source, "mod_focus", 1.0], [source, "mod_focus", 0.0]],
		"focus: native ui_accept key-up releases the same source")
	button._gui_input(press)
	button.release_focus()
	_check(not button.is_holding() and sink.events.size() == 4 and sink.events.back() ==
		[source, "mod_focus", 0.0], "focus: leaving focused control cancels a keyboard hold")
	button.queue_free()
	await process_frame


func _touch(button: ActionButton, index: int, down: bool) -> void:
	var event := InputEventScreenTouch.new()
	event.index = index
	event.pressed = down
	button._gui_input(event)


# ───────────────────────── 8. BevyInputContext ─────────────────────────

func _test_input_context() -> void:
	var stub := _StubClient.new()
	stub.channels_override = CHANNELS
	root.add_child(stub)
	var context := BevyInputContext.new()
	var observed: Array = []
	context.interaction_target_changed.connect(
		func(target: int, enabled: bool) -> void: observed.append([target, enabled]))
	context.bind(stub)
	await process_frame
	_check(context.channels().size() == CHANNELS.size(), "context：通道表来自 client")

	var e1 := EntityData.new()
	e1.set_component(BevyEnums.Payload.INPUTCAPS, {
		"present": 0xFFFF, "available": 0xFFFF, "source": 1, "local": true, "look": true,
	})
	stub.emit_payload(BevyEnums.Payload.INPUTCAPS, e1)
	_check(context.controlled_entity() == e1, "context：INPUTCAPS 绑定受控实体")
	_check(context.interaction_target() == 0 and not context.interaction_enabled(),
		"context：初始交互目标为 NONE")

	var states := context.channel_states()
	_check(states.has("attack") and states["attack"] == [true, true],
		"context：channel_states 快照（attack 可用）")

	e1.set_component(BevyEnums.Payload.INTERACTION, { "action": 1, "enabled": true, "target": 2 })
	stub.emit_payload(BevyEnums.Payload.INTERACTION, e1)
	_check(context.interaction_target() == 2, "context：INTERACTION target=BLOCK 生效")
	_check(context.interaction_enabled(), "context：INTERACTION enabled 生效")
	var emitted := observed.size()
	stub.emit_payload(BevyEnums.Payload.INTERACTION, e1)
	_check(observed.size() == emitted, "context：同值 INTERACTION 去抖不重复发信号")

	# 受控实体切换且新实体没有交互组件：复位并发一次信号。
	var e2 := EntityData.new()
	e2.set_component(BevyEnums.Payload.INPUTCAPS, {
		"present": 0xFFFF, "available": 0xFFFF, "source": 2, "local": true, "look": true,
	})
	stub.emit_payload(BevyEnums.Payload.INPUTCAPS, e2)
	_check(context.controlled_entity() == e2, "context：切换受控实体")
	_check(context.interaction_target() == 0 and not context.interaction_enabled(),
		"context：实体切换后交互目标复位")
	_check(observed.size() > emitted, "context：复位时发一次信号")

	context.reset()
	_check(not context.interaction_enabled(), "context：reset 后交互不可用")
	root.remove_child(stub)
	stub.queue_free()
	await process_frame


# ───────────────────────── 9. BevyInput 提交前重映射 ─────────────────────────

func _test_bevy_input() -> void:
	# 动作表 / 提交替身：只验证「提交前按交互目标重映射」这一层。
	var manager := _StubInputManager.new()
	var bevy_input := BevyInput.new()
	bevy_input.setup(manager, 1)
	bevy_input.set_session_ticket(9)
	var stub := _StubClient.new()
	stub.channels_override = CHANNELS
	root.add_child(stub)
	var context := BevyInputContext.new()
	context.bind(stub)
	var entity := EntityData.new()
	entity.set_component(BevyEnums.Payload.INPUTCAPS, {
		"present": 0xFFFF, "available": 0xFFFF, "source": 1, "local": true, "look": true,
	})
	stub.emit_payload(BevyEnums.Payload.INPUTCAPS, entity)
	bevy_input.set_input_context(context)

	# target=NONE：attack 原样提交（按下与采集在同一帧，just_pressed 才有效）。
	Input.action_press("attack")
	bevy_input.collect_and_submit()
	var frame: Dictionary = manager.frames.back() if not manager.frames.is_empty() else {}
	_check(_array_has(frame.get("pressed", []), "attack"), "bevy_input：target=NONE 时提交 attack")
	_check(int(frame.get("session", 0)) == 9, "bevy_input：提交携带绑定的会话票号")

	# target=BLOCK：提交前把 attack 改报 break_block（held / pressed / released 一致）。
	entity.set_component(BevyEnums.Payload.INTERACTION, { "action": 1, "enabled": true, "target": 2 })
	stub.emit_payload(BevyEnums.Payload.INTERACTION, entity)
	bevy_input.collect_and_submit()
	frame = manager.frames.back() if not manager.frames.is_empty() else {}
	_check(_array_has(frame.get("held", []), "break_block"),
		"bevy_input：target=BLOCK 时 held 提交 break_block")
	_check(not _array_has(frame.get("held", []), "attack"),
		"bevy_input：target=BLOCK 时不再提交 attack")
	Input.action_release("attack")
	bevy_input.collect_and_submit()
	frame = manager.frames.back() if not manager.frames.is_empty() else {}
	_check(_array_has(frame.get("released", []), "break_block"),
		"bevy_input：target=BLOCK 时 released 提交 break_block")

	# 无 context：原样提交，不做重映射。
	bevy_input.set_input_context(null)
	Input.action_press("attack")
	bevy_input.collect_and_submit()
	frame = manager.frames.back() if not manager.frames.is_empty() else {}
	_check(_array_has(frame.get("pressed", []), "attack"), "bevy_input：无 context 时原样提交")
	Input.action_release("attack")
	root.remove_child(stub)
	stub.queue_free()
	await process_frame


func _array_has(values, action: String) -> bool:
	for value in values:
		if String(value) == action:
			return true
	return false


# ───────────────────────── 工具 ─────────────────────────

func _states() -> Dictionary:
	var out := {}
	for channel in CHANNELS:
		out[String(channel["key"])] = [true, true]
	return out


func _ensure_actions() -> void:
	for action in ALL_ACTIONS:
		if not InputMap.has_action(action):
			InputMap.add_action(action)


func _ensure_hint_events() -> void:
	_add_key_event("jump", KEY_SPACE)
	_add_mouse_event("attack", MOUSE_BUTTON_LEFT)
	_add_mouse_event("place_block", MOUSE_BUTTON_RIGHT)
	_add_mouse_event("break_block", MOUSE_BUTTON_MIDDLE)


func _add_key_event(action: String, code: Key) -> void:
	if not InputMap.has_action(action):
		InputMap.add_action(action)
	if not InputMap.action_get_events(action).is_empty():
		return
	var event := InputEventKey.new()
	event.physical_keycode = code
	InputMap.action_add_event(action, event)


func _add_mouse_event(action: String, index: int) -> void:
	if not InputMap.has_action(action):
		InputMap.add_action(action)
	if not InputMap.action_get_events(action).is_empty():
		return
	var event := InputEventMouseButton.new()
	event.button_index = index
	InputMap.action_add_event(action, event)


func _release_actions() -> void:
	for action in ALL_ACTIONS:
		if InputMap.has_action(action):
			Input.action_release(action)


func _check(condition: bool, message: String) -> void:
	_checks += 1
	if condition:
		print("[input_bindings] PASS  " + message)
	else:
		_failures.append(message)
		print("[input_bindings] FAIL  " + message)


func _finish() -> void:
	print("[input_bindings] checks=%d failures=%d" % [_checks, _failures.size()])
	if _failures.is_empty():
		print("INPUT_BINDINGS PASS")
		quit(0)
	else:
		for failure in _failures:
			print("  - " + failure)
		print("INPUT_BINDINGS FAIL")
		quit(1)


class _StubHostRoot:
	extends Node

	var client: _StubClient
	var host: ActionButtonHost

	func get_client() -> Node:
		return client


class _StubVirtualInput:
	extends RefCounted

	var events: Array = []

	func set_virtual_action(source: int, action: String, strength: float) -> void:
		events.append([source, action, strength])

	func pulse_virtual_action(source: int, action: String) -> void:
		events.append([source, action, "pulse"])


## 只记录 listen_component 回调的最小 client 替身。
class _StubClient:
	extends Node

	signal entity_removed(entity, reason)

	var channels_override: Array = []
	var input: _StubVirtualInput
	var input_context: BevyInputContext
	var _callbacks: Dictionary = {}

	func input_channels() -> Array:
		return channels_override

	func listen_component(kind: int, callback: Callable) -> void:
		_callbacks[kind] = callback

	func unlisten_component(kind: int, _callback: Callable) -> void:
		_callbacks.erase(kind)

	func emit_payload(kind: int, entity) -> void:
		if _callbacks.has(kind):
			var callback: Callable = _callbacks[kind]
			callback.call(entity)


## 输入提交替身：解码单帧 PackedByteArray 并记录语义字段。
class _StubInputManager:
	extends RefCounted

	const ACTIONS: Array = [
		{ "name": "move_forward", "id": 1, "bit": 0 },
		{ "name": "move_back", "id": 2, "bit": 1 },
		{ "name": "move_left", "id": 3, "bit": 2 },
		{ "name": "move_right", "id": 4, "bit": 3 },
		{ "name": "jump", "id": 5, "bit": 4 },
		{ "name": "attack", "id": 9, "bit": 8 },
		{ "name": "break_block", "id": 10, "bit": 9 },
		{ "name": "place_block", "id": 15, "bit": 14 },
	]

	var frames: Array = []

	func get_action_table() -> Array:
		return ACTIONS

	func submit_input_frame(packet: PackedByteArray) -> void:
		if not _valid_packet(packet):
			frames.append({})
			return
		var id_len := _const(&"INPUT_FRAME_ACTION_ID_LEN")
		var offset := _const(&"INPUT_FRAME_PAYLOAD_OFFSET")
		var names := _action_names_by_id()
		var held := _decode_actions(packet, offset, packet.decode_u32(
			_const(&"INPUT_FRAME_OFFSET_HELD_COUNT")), id_len, names)
		offset += held.size() * id_len
		var pressed := _decode_actions(packet, offset, packet.decode_u32(
			_const(&"INPUT_FRAME_OFFSET_PRESSED_COUNT")), id_len, names)
		offset += pressed.size() * id_len
		var released := _decode_actions(packet, offset, packet.decode_u32(
			_const(&"INPUT_FRAME_OFFSET_RELEASED_COUNT")), id_len, names)
		frames.append({
			"held": held,
			"pressed": pressed,
			"released": released,
			"move": Vector2(
				packet.decode_float(_const(&"INPUT_FRAME_OFFSET_MOVE_X")),
				packet.decode_float(_const(&"INPUT_FRAME_OFFSET_MOVE_Y"))),
			"look_delta": Vector2(
				packet.decode_float(_const(&"INPUT_FRAME_OFFSET_LOOK_X")),
				packet.decode_float(_const(&"INPUT_FRAME_OFFSET_LOOK_Y"))),
			"timestamp": packet.decode_s64(_const(&"INPUT_FRAME_OFFSET_RENDER_CLOCK_MS")),
			"source_id": packet.decode_s64(_const(&"INPUT_FRAME_OFFSET_SOURCE")),
			"session": packet.decode_s64(_const(&"INPUT_FRAME_OFFSET_SESSION")),
		})

	func _valid_packet(packet: PackedByteArray) -> bool:
		var header_len := _const(&"INPUT_FRAME_HEADER_LEN")
		return packet.size() >= header_len \
			and packet.size() <= _const(&"INPUT_FRAME_MAX_BYTES") \
			and packet.decode_s64(0) == _const(&"INPUT_FRAME_MAGIC") \
			and packet.decode_u16(_const(&"INPUT_FRAME_OFFSET_VERSION")) \
				== _const(&"INPUT_FRAME_VERSION") \
			and packet.decode_u32(_const(&"INPUT_FRAME_OFFSET_LENGTH")) == packet.size()

	func _const(name: StringName) -> int:
		return ClassDB.class_get_integer_constant(&"BevyAppManager", name)

	func _action_names_by_id() -> Dictionary:
		var out := {}
		for row in ACTIONS:
			out[int(row["id"])] = String(row["name"])
		return out

	func _decode_actions(packet: PackedByteArray, offset: int, count: int,
			id_len: int, names: Dictionary) -> PackedStringArray:
		var out := PackedStringArray()
		for index in count:
			var action_id := int(packet.decode_u32(offset + index * id_len))
			out.append(String(names.get(action_id, "")))
		return out
