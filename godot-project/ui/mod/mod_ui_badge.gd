class_name ModUiBadge
extends HudWidget
## SafeArea 里的单一宿主入口；状态条让位于生命条、暂停和窗口下的可用宽度。

signal open_requested

const ENTRY_WIDTH := 88.0
const HEIGHT := 72.0
const COMPACT_WIDTH := 214.0
const FULL_WIDTH := 344.0

var _open: Button
var _meters: VBoxContainer
var _labels: Array[Label] = []
var _bars: Array[ProgressBar] = []


func _init() -> void:
	name = "ModUiBadge"
	widget_id = &"mod_ui_badge"
	tray = Tray.TOP
	align = Align.END
	priority = 40
	mouse_filter = Control.MOUSE_FILTER_IGNORE
	custom_minimum_size = Vector2(ENTRY_WIDTH, HEIGHT)
	set_data_visible(false)


func _ready() -> void:
	var line := HBoxContainer.new()
	line.mouse_filter = Control.MOUSE_FILTER_IGNORE
	line.add_theme_constant_override("separation", 8)
	add_child(line)
	line.set_anchors_and_offsets_preset(PRESET_FULL_RECT)
	_meters = VBoxContainer.new()
	_meters.mouse_filter = Control.MOUSE_FILTER_IGNORE
	_meters.size_flags_horizontal = SIZE_EXPAND_FILL
	_meters.alignment = BoxContainer.ALIGNMENT_CENTER
	_meters.add_theme_constant_override("separation", 1)
	line.add_child(_meters)
	for i in 2:
		var label := Label.new()
		label.text_overrun_behavior = TextServer.OVERRUN_TRIM_ELLIPSIS
		label.add_theme_font_size_override("font_size", 17)
		_meters.add_child(label)
		_labels.append(label)
		var bar := ProgressBar.new()
		bar.custom_minimum_size.y = 6.0
		bar.show_percentage = false
		bar.mouse_filter = Control.MOUSE_FILTER_IGNORE
		_meters.add_child(bar)
		_bars.append(bar)
	_open = Button.new()
	_open.name = "OpenMods"
	_open.text = "Mods"
	_open.tooltip_text = "Mods (F4 / Y)"
	_open.custom_minimum_size = Vector2(ENTRY_WIDTH, HEIGHT)
	_open.focus_mode = FOCUS_NONE
	_open.pressed.connect(open_requested.emit)
	line.add_child(_open)


func refresh(rows: Array, entity: EntityData, show_entry: bool) -> void:
	var slot := get_parent() as HudSlot
	if _open == null or slot == null:
		return
	var usable := slot.content_rect().size
	# 只按核心控件的最大尺寸预算；即使暂时没有 HEALTH，状态条也不会跳动。
	var budget := usable.x - (348.0 if UiState.has_scheme(UiState.Scheme.TOUCH) else 0.0)
	var count := 0
	var width := ENTRY_WIDTH
	if not rows.is_empty() and usable.y >= HEIGHT:
		if budget >= FULL_WIDTH and UiState.compact_level == 0:
			count = mini(rows.size(), 2)
			width = FULL_WIDTH
		elif budget >= COMPACT_WIDTH and UiState.compact_level <= 1:
			count = 1
			width = COMPACT_WIDTH
	if custom_minimum_size.x != width:
		custom_minimum_size.x = width
		slot.mark_dirty()
	set_data_visible(show_entry and budget >= ENTRY_WIDTH and usable.y >= HEIGHT)
	_meters.visible = count > 0
	for index in _labels.size():
		_labels[index].visible = index < count
		_bars[index].visible = index < count
		if index >= count:
			continue
		var row: Dictionary = rows[index]
		var value: Variant = ModUiCatalog.read_field(entity, row.field)
		_labels[index].text = "%s  %s" % [row.label, str(value) if value is int else "—"]
		_bars[index].max_value = int(row.max)
		_bars[index].value = float(clampi(value, 0, row.max)) if value is int else 0.0
