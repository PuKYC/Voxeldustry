extends SceneTree

const RAW := BevyEnums.Payload.RAWVOXELS
const GROUP := BevyEnums.Payload.RAWVOXELGROUPS
const SIGNED_WORD := -9221395093405892095 # 80 07 06 05 04 03 02 01 (hex)
var codec := PayloadCodec.new()
var entity := EntityData.new()
var failed := false


func _initialize() -> void:
	_test_raw()
	_test_group()
	_test_offsets()
	_test_rejection()
	print("[payload_codec] ", "FAIL" if failed else "PASS")
	quit(1 if failed else 0)


func _check(ok: bool, label: String) -> void:
	if not ok:
		failed = true
		push_error(label)


func _cursor(words: Array) -> CommandCursor:
	var c := CommandCursor.new()
	c.i32_pool = PackedInt64Array([999] + words + [888])
	c.i32_off = 1
	c.i32_cnt = words.size()
	return c


func _test_raw() -> void:
	var expected := PackedByteArray([1, 2, 3, 4, 5, 6, 7, 128, 255])
	for n in [0, 1, 7, 8, 9]:
		var words := [SIGNED_WORD, 255].slice(0, (n + 7) >> 3)
		codec.apply(entity, RAW, _cursor([2, 42, n, words.size()] + words))
		_check(entity.get_component(RAW) == {
			"lod": 2, "skirt_mask": 42, "blocks": expected.slice(0, n),
		}, "raw length %d" % n)
	# Rust raw_pool 布局样本：5 字节后补零。
	codec.apply(entity, RAW, _cursor([2, 42, 5, 1, 0x0504030201]))
	_check(entity.get_component(RAW).blocks == expected.slice(0, 5), "Rust raw pool")


func _test_group() -> void:
	codec.apply(entity, GROUP, _cursor([2, 2,
		-2, 3, 4, 0, 63, 0,
		1, 2, 3, 5, 42, 1, 0x0504030201]))
	_check(entity.get_component(GROUP) == {"lod": 2, "chunks": [
		{"x": -2, "y": 3, "z": 4, "skirt_mask": 63, "blocks": PackedByteArray()},
		{"x": 1, "y": 2, "z": 3, "skirt_mask": 42, "blocks": PackedByteArray([1, 2, 3, 4, 5])},
	]}, "group order and skirts")


func _test_rejection() -> void:
	entity.take_dirty_kinds()
	for words in [[], [1], [1, 0, -1, 0], [1, 0, 9, 1, 0], [1, 0, 0, 1, 0], [1, 0, 8, 1], [1, 0, 2]]:
		codec.apply(entity, RAW, _cursor(words))
	for words in [[1, -1], [1, 1, 0, 0], [1, 2, 0, 0, 0, 0, 0, 0, 1, 2, 3, 8, 0, 1]]:
		codec.apply(entity, GROUP, _cursor(words))
	_check(entity.take_dirty_kinds().is_empty(), "invalid blocks must not publish partial data")


func _test_offsets() -> void:
	var c := _cursor([1, 1, 42, 1, -1, 0, 2, 1, 3, 1, 99, 123])
	c.f32_pool = PackedFloat32Array([-1, 1.5, 3.5])
	c.f32_off = 1
	c.f32_cnt = 2
	var result: Variant = codec._decode_wire(entity, c, {
		"fields": ["a", "raw", "group", "tail", "b"],
		"wire": [BevyEnums.Wire.F32, BevyEnums.Wire.BYTES, BevyEnums.Wire.CHUNK_BLOCKS,
			BevyEnums.Wire.I32, BevyEnums.Wire.F32],
	})
	_check(result != null and result.a == 1.5 and result.b == 3.5 and result.tail == 123,
		"independent pool offsets")
