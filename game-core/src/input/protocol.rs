//! Godot → game-core 输入帧二进制协议（单帧 `PackedByteArray`，全部小端）。
//!
//! ## 格式 v1
//!
//! 偏移  长度  字段
//! 0     8     magic = `VXINPUT1`
//! 8     2     version = 1
//! 10    4     total_len（精确字节数，含头部与动作 ID 列表）
//! 14    8     session（会话票号，必须等于当前活动会话且非零）
//! 22    8     source（输入源 ID，非零）
//! 30    8     render_clock_ms（Godot 渲染时钟，毫秒）
//! 38    4     move_x（f32）
//! 42    4     move_y（f32）
//! 46    4     look_x（f32）
//! 50    4     look_y（f32）
//! 54    4     held_count
//! 58    4     pressed_count
//! 62    4     released_count
//! 66    ...   held / pressed / released 动作 ID（u32 小端，按列表依次排列）
//!
//! 动作 ID 取自会话动作表（含 mod 动作）的稳定 `ActionId`，解码映射回通道位掩码。
//! 会话票号、source 与渲染时钟必须落在 Godot 非负 `i64` 范围（前两者非零）；同一动作
//! 可以在不同列表间重叠（按住并按下、同帧按下又松开），但单个列表内重复即整批拒绝。
//! 解码不按 Actor 能力过滤：所有合法动作位原样进入 `RawInputFrame`，后续
//! `InputBindingPlan` / `ActorRuntime` 的权威能力过滤保持不变。
//!
//! 字节布局与上限的唯一来源在本模块。宿主绑定通过 [`crate::godot_input_constants!`] 注册
//! Godot 原生整数常量，不生成脚本，也不维护字典契约缓存。

use game_engine::input::{
    control::InputSourceId, quantize_axis, quantize_look, ActionDef, ActionId, RawInputFrame,
    ResolvedActions, DEFAULT_DEADZONE, MAX_INPUT_CHANNELS,
};

/// Godot 输入帧常量清单。宿主绑定消费名称和类型，值直接引用本模块常量。
#[macro_export]
macro_rules! godot_input_constants {
    ($consumer:ident) => {
        $consumer! {
            INPUT_FRAME_MAGIC: [u8; 8] = *b"VXINPUT1";
            INPUT_FRAME_VERSION: u16 = 1;
            INPUT_FRAME_HEADER_LEN: usize = 66;
            INPUT_FRAME_PAYLOAD_OFFSET: usize = INPUT_FRAME_HEADER_LEN;
            INPUT_FRAME_COUNT_LEN: usize = 4;
            INPUT_FRAME_ACTION_ID_LEN: usize = 4;
            INPUT_FRAME_MAX_ACTIONS_PER_LIST: usize = MAX_INPUT_CHANNELS as usize;
            INPUT_FRAME_MAX_ACTION_IDS: usize = 3 * INPUT_FRAME_MAX_ACTIONS_PER_LIST;
            INPUT_FRAME_MAX_BYTES: usize = INPUT_FRAME_HEADER_LEN + INPUT_FRAME_ACTION_ID_LEN * INPUT_FRAME_MAX_ACTION_IDS;
            INPUT_FRAME_OFFSET_VERSION: usize = 8;
            INPUT_FRAME_OFFSET_LENGTH: usize = 10;
            INPUT_FRAME_OFFSET_SESSION: usize = 14;
            INPUT_FRAME_OFFSET_SOURCE: usize = 22;
            INPUT_FRAME_OFFSET_RENDER_CLOCK_MS: usize = 30;
            INPUT_FRAME_OFFSET_MOVE_X: usize = 38;
            INPUT_FRAME_OFFSET_MOVE_Y: usize = 42;
            INPUT_FRAME_OFFSET_LOOK_X: usize = 46;
            INPUT_FRAME_OFFSET_LOOK_Y: usize = 50;
            INPUT_FRAME_OFFSET_HELD_COUNT: usize = 54;
            INPUT_FRAME_OFFSET_PRESSED_COUNT: usize = 58;
            INPUT_FRAME_OFFSET_RELEASED_COUNT: usize = 62;
        }
    };
}

macro_rules! define_input_constants {
    ($($name:ident: $ty:ty = $value:expr;)*) => {
        $(pub const $name: $ty = $value;)*
    };
}
godot_input_constants!(define_input_constants);

/// Godot 侧 `i64` 可表示的非负整数上界。
const MAX_GODOT_INT: u64 = i64::MAX as u64;

/// 解码 / 校验错误。任何畸形输入整批拒绝，不产生部分帧。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputFrameError {
    TooLarge {
        len: usize,
        max: usize,
    },
    Truncated,
    TrailingBytes,
    LengthMismatch {
        declared: u32,
        actual: usize,
    },
    BadMagic,
    UnsupportedVersion(u16),
    InvalidSession,
    SessionMismatch {
        expected: u64,
        actual: u64,
    },
    InvalidSource(u64),
    RenderClockOutOfRange(u64),
    NonFiniteFloat,
    TooManyActions {
        held: u32,
        pressed: u32,
        released: u32,
    },
    InvalidActionId(u32),
    ActionChannelOutOfRange(u32),
    DuplicateAction(u32),
}

impl std::fmt::Display for InputFrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge { len, max } => write!(f, "输入帧长度 {len} 超过上限 {max}"),
            Self::Truncated => write!(f, "输入帧被截断"),
            Self::TrailingBytes => write!(f, "输入帧包含多余尾随字节"),
            Self::LengthMismatch { declared, actual } => {
                write!(f, "输入帧长度字段 {declared} 与实际长度 {actual} 不一致")
            }
            Self::BadMagic => write!(f, "输入帧魔数不匹配"),
            Self::UnsupportedVersion(version) => write!(f, "不支持的输入帧版本 {version}"),
            Self::InvalidSession => write!(f, "输入帧会话票号无效"),
            Self::SessionMismatch { expected, actual } => {
                write!(f, "输入帧会话票号 {actual} 与当前会话 {expected} 不一致")
            }
            Self::InvalidSource(source) => write!(f, "输入帧 source {source} 无效"),
            Self::RenderClockOutOfRange(clock) => {
                write!(f, "输入帧渲染时钟 {clock} 越界")
            }
            Self::NonFiniteFloat => write!(f, "输入帧包含非有限 f32"),
            Self::TooManyActions {
                held,
                pressed,
                released,
            } => write!(
                f,
                "输入帧动作数量越界：held={held}, pressed={pressed}, released={released}"
            ),
            Self::InvalidActionId(id) => write!(f, "输入帧包含会话动作表外的动作 ID {id}"),
            Self::ActionChannelOutOfRange(id) => {
                write!(f, "输入帧动作 ID {id} 的通道位越界")
            }
            Self::DuplicateAction(id) => write!(f, "输入帧动作列表内重复动作 ID {id}"),
        }
    }
}

impl std::error::Error for InputFrameError {}

/// 一帧待编码的 Godot 输入（原始 f32 轴值 + 稳定动作 ID 列表）。
#[derive(Clone, Debug, PartialEq)]
pub struct InputFrameBatch {
    pub session: u64,
    pub source: InputSourceId,
    pub render_clock_ms: u64,
    pub move_axis: (f32, f32),
    pub look_delta: (f32, f32),
    pub held: Vec<ActionId>,
    pub pressed: Vec<ActionId>,
    pub released: Vec<ActionId>,
}

/// 严格解码后的输入帧，已按会话动作表映射成通道位掩码并完成确定性量化。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedInputFrame {
    pub session: u64,
    pub source: InputSourceId,
    pub frame: RawInputFrame,
}

/// 按同一套规则校验并编码单帧输入。
pub fn encode_input_frame(
    batch: &InputFrameBatch,
    actions: &ResolvedActions,
) -> Result<Vec<u8>, InputFrameError> {
    validate_identity(batch.session, batch.source.0, batch.render_clock_ms)?;
    if !batch.move_axis.0.is_finite()
        || !batch.move_axis.1.is_finite()
        || !batch.look_delta.0.is_finite()
        || !batch.look_delta.1.is_finite()
    {
        return Err(InputFrameError::NonFiniteFloat);
    }

    let held_count = count_u32(batch.held.len());
    let pressed_count = count_u32(batch.pressed.len());
    let released_count = count_u32(batch.released.len());
    if batch.held.len() > INPUT_FRAME_MAX_ACTIONS_PER_LIST
        || batch.pressed.len() > INPUT_FRAME_MAX_ACTIONS_PER_LIST
        || batch.released.len() > INPUT_FRAME_MAX_ACTIONS_PER_LIST
    {
        return Err(InputFrameError::TooManyActions {
            held: held_count,
            pressed: pressed_count,
            released: released_count,
        });
    }

    let table = actions.table();
    validate_action_list(&batch.held, table)?;
    validate_action_list(&batch.pressed, table)?;
    validate_action_list(&batch.released, table)?;

    let total_ids = batch.held.len() + batch.pressed.len() + batch.released.len();
    let total_len = INPUT_FRAME_HEADER_LEN + total_ids * INPUT_FRAME_ACTION_ID_LEN;
    let declared_len = u32::try_from(total_len).map_err(|_| InputFrameError::TooLarge {
        len: total_len,
        max: INPUT_FRAME_MAX_BYTES,
    })?;

    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(&INPUT_FRAME_MAGIC);
    out.extend_from_slice(&INPUT_FRAME_VERSION.to_le_bytes());
    out.extend_from_slice(&declared_len.to_le_bytes());
    out.extend_from_slice(&batch.session.to_le_bytes());
    out.extend_from_slice(&batch.source.0.to_le_bytes());
    out.extend_from_slice(&batch.render_clock_ms.to_le_bytes());
    out.extend_from_slice(&batch.move_axis.0.to_le_bytes());
    out.extend_from_slice(&batch.move_axis.1.to_le_bytes());
    out.extend_from_slice(&batch.look_delta.0.to_le_bytes());
    out.extend_from_slice(&batch.look_delta.1.to_le_bytes());
    out.extend_from_slice(&held_count.to_le_bytes());
    out.extend_from_slice(&pressed_count.to_le_bytes());
    out.extend_from_slice(&released_count.to_le_bytes());
    extend_action_ids(&mut out, &batch.held);
    extend_action_ids(&mut out, &batch.pressed);
    extend_action_ids(&mut out, &batch.released);
    debug_assert_eq!(out.len(), total_len);
    Ok(out)
}

/// 严格解码单帧输入；任何字段、长度、会话、列表或动作 ID 非法都整批拒绝。
///
/// `seq` 由调用方在解码成功后再提交到采集序号；失败时调用方不应递增序号或写入暂存区。
pub fn decode_input_frame(
    bytes: &[u8],
    expected_session: u64,
    actions: &ResolvedActions,
    seq: u64,
) -> Result<DecodedInputFrame, InputFrameError> {
    if bytes.len() > INPUT_FRAME_MAX_BYTES {
        return Err(InputFrameError::TooLarge {
            len: bytes.len(),
            max: INPUT_FRAME_MAX_BYTES,
        });
    }
    if bytes.len() < INPUT_FRAME_HEADER_LEN {
        return Err(InputFrameError::Truncated);
    }

    let mut input = bytes;
    if take::<8>(&mut input)? != INPUT_FRAME_MAGIC {
        return Err(InputFrameError::BadMagic);
    }
    let version = u16::from_le_bytes(take(&mut input)?);
    if version != INPUT_FRAME_VERSION {
        return Err(InputFrameError::UnsupportedVersion(version));
    }
    let declared_len = u32::from_le_bytes(take(&mut input)?);
    if declared_len as usize != bytes.len() {
        return Err(InputFrameError::LengthMismatch {
            declared: declared_len,
            actual: bytes.len(),
        });
    }
    let session = u64::from_le_bytes(take(&mut input)?);
    let source = u64::from_le_bytes(take(&mut input)?);
    let render_clock_ms = u64::from_le_bytes(take(&mut input)?);
    let move_x = f32::from_le_bytes(take(&mut input)?);
    let move_y = f32::from_le_bytes(take(&mut input)?);
    let look_x = f32::from_le_bytes(take(&mut input)?);
    let look_y = f32::from_le_bytes(take(&mut input)?);
    let held_count = u32::from_le_bytes(take(&mut input)?);
    let pressed_count = u32::from_le_bytes(take(&mut input)?);
    let released_count = u32::from_le_bytes(take(&mut input)?);

    validate_decoded_session(expected_session, session)?;
    validate_source_and_clock(source, render_clock_ms)?;
    if !move_x.is_finite() || !move_y.is_finite() || !look_x.is_finite() || !look_y.is_finite() {
        return Err(InputFrameError::NonFiniteFloat);
    }
    let max_actions = INPUT_FRAME_MAX_ACTIONS_PER_LIST as u32;
    if held_count > max_actions || pressed_count > max_actions || released_count > max_actions {
        return Err(InputFrameError::TooManyActions {
            held: held_count,
            pressed: pressed_count,
            released: released_count,
        });
    }

    let total_ids = (held_count + pressed_count + released_count) as usize;
    let expected_payload = total_ids * INPUT_FRAME_ACTION_ID_LEN;
    if input.len() < expected_payload {
        return Err(InputFrameError::Truncated);
    }
    if input.len() > expected_payload {
        return Err(InputFrameError::TrailingBytes);
    }

    let table = actions.table();
    let held = decode_action_list(&mut input, held_count, table)?;
    let pressed = decode_action_list(&mut input, pressed_count, table)?;
    let released = decode_action_list(&mut input, released_count, table)?;
    debug_assert!(input.is_empty());

    let frame = RawInputFrame {
        seq,
        render_clock_ms,
        held,
        pressed_latch: pressed,
        released_latch: released,
        move_axis: (
            quantize_axis(move_x, DEFAULT_DEADZONE),
            quantize_axis(move_y, DEFAULT_DEADZONE),
        ),
        look_delta: (quantize_look(look_x), quantize_look(look_y)),
    };
    Ok(DecodedInputFrame {
        session,
        source: InputSourceId(source),
        frame,
    })
}

fn validate_identity(
    session: u64,
    source: u64,
    render_clock_ms: u64,
) -> Result<(), InputFrameError> {
    if session == 0 || session > MAX_GODOT_INT {
        return Err(InputFrameError::InvalidSession);
    }
    validate_source_and_clock(source, render_clock_ms)
}

fn validate_source_and_clock(source: u64, render_clock_ms: u64) -> Result<(), InputFrameError> {
    if source == 0 || source > MAX_GODOT_INT {
        return Err(InputFrameError::InvalidSource(source));
    }
    if render_clock_ms > MAX_GODOT_INT {
        return Err(InputFrameError::RenderClockOutOfRange(render_clock_ms));
    }
    Ok(())
}

fn validate_decoded_session(expected: u64, actual: u64) -> Result<(), InputFrameError> {
    if expected == 0 || expected > MAX_GODOT_INT || actual == 0 || actual > MAX_GODOT_INT {
        return Err(InputFrameError::InvalidSession);
    }
    if actual != expected {
        return Err(InputFrameError::SessionMismatch { expected, actual });
    }
    Ok(())
}

fn validate_action_list(actions: &[ActionId], table: &[ActionDef]) -> Result<(), InputFrameError> {
    let mut seen = 0u64;
    for action in actions {
        insert_action(&mut seen, table, action.0)?;
    }
    Ok(())
}

fn decode_action_list(
    input: &mut &[u8],
    count: u32,
    table: &[ActionDef],
) -> Result<u64, InputFrameError> {
    let mut seen = 0u64;
    for _ in 0..count {
        let action = u32::from_le_bytes(take(input)?);
        insert_action(&mut seen, table, action)?;
    }
    Ok(seen)
}

fn insert_action(seen: &mut u64, table: &[ActionDef], action: u32) -> Result<(), InputFrameError> {
    let bit = action_bit(table, action)?;
    if *seen & bit != 0 {
        return Err(InputFrameError::DuplicateAction(action));
    }
    *seen |= bit;
    Ok(())
}

fn action_bit(table: &[ActionDef], action: u32) -> Result<u64, InputFrameError> {
    let def = table
        .iter()
        .find(|def| def.action.0 == action)
        .ok_or(InputFrameError::InvalidActionId(action))?;
    if def.channel_bit >= MAX_INPUT_CHANNELS {
        return Err(InputFrameError::ActionChannelOutOfRange(action));
    }
    Ok(1u64 << def.channel_bit)
}

fn extend_action_ids(out: &mut Vec<u8>, actions: &[ActionId]) {
    for action in actions {
        out.extend_from_slice(&action.0.to_le_bytes());
    }
}

fn take<const N: usize>(input: &mut &[u8]) -> Result<[u8; N], InputFrameError> {
    let (value, rest) = input
        .split_first_chunk::<N>()
        .ok_or(InputFrameError::Truncated)?;
    *input = rest;
    Ok(*value)
}

fn count_u32(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::actions::ACTION_TABLE;

    fn core_actions() -> ResolvedActions {
        ResolvedActions::resolve(ACTION_TABLE, &[]).expect("核心动作表必须可解析")
    }

    fn mod_actions() -> ResolvedActions {
        ResolvedActions::resolve(ACTION_TABLE, &[("demo", &["mod.build"])])
            .expect("含 mod 的动作表必须可解析")
    }

    fn sample_batch() -> InputFrameBatch {
        InputFrameBatch {
            session: 7,
            source: InputSourceId(3),
            render_clock_ms: 1234,
            move_axis: (0.75, -0.5),
            look_delta: (12.0, -8.0),
            held: vec![ActionId(1), ActionId(5)],
            pressed: vec![ActionId(9)],
            released: vec![ActionId(14)],
        }
    }

    fn bit(actions: &ResolvedActions, name: &str) -> u64 {
        let def = actions.lookup(name).expect("测试动作必须存在");
        assert!(def.channel_bit < MAX_INPUT_CHANNELS);
        1u64 << def.channel_bit
    }

    fn write_u16(bytes: &mut [u8], offset: usize, value: u16) {
        bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn write_u32(bytes: &mut [u8], offset: usize, value: u32) {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn write_u64(bytes: &mut [u8], offset: usize, value: u64) {
        bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }

    fn update_declared_len(bytes: &mut [u8]) {
        let len = bytes.len() as u32;
        write_u32(bytes, INPUT_FRAME_OFFSET_LENGTH, len);
    }

    #[test]
    fn round_trip_preserves_fields_actions_and_quantization() {
        let actions = core_actions();
        let batch = sample_batch();
        let bytes = encode_input_frame(&batch, &actions).unwrap();
        let payload_len = (batch.held.len() + batch.pressed.len() + batch.released.len())
            * INPUT_FRAME_ACTION_ID_LEN;
        assert_eq!(bytes.len(), INPUT_FRAME_HEADER_LEN + payload_len);
        assert_eq!(&bytes[..8], &INPUT_FRAME_MAGIC[..]);
        assert_eq!(
            u32::from_le_bytes(
                bytes[INPUT_FRAME_OFFSET_LENGTH..INPUT_FRAME_OFFSET_LENGTH + 4]
                    .try_into()
                    .unwrap()
            ) as usize,
            bytes.len()
        );

        let decoded = decode_input_frame(&bytes, batch.session, &actions, 42).unwrap();
        assert_eq!(decoded.session, batch.session);
        assert_eq!(decoded.source, batch.source);
        assert_eq!(decoded.frame.seq, 42);
        assert_eq!(decoded.frame.render_clock_ms, batch.render_clock_ms);
        assert_eq!(
            decoded.frame.held,
            bit(&actions, "move_forward") | bit(&actions, "jump")
        );
        assert_eq!(decoded.frame.pressed_latch, bit(&actions, "attack"));
        assert_eq!(decoded.frame.released_latch, bit(&actions, "drop_item"));
        assert_eq!(
            decoded.frame.move_axis,
            (
                quantize_axis(batch.move_axis.0, DEFAULT_DEADZONE),
                quantize_axis(batch.move_axis.1, DEFAULT_DEADZONE),
            )
        );
        assert_eq!(
            decoded.frame.look_delta,
            (
                quantize_look(batch.look_delta.0),
                quantize_look(batch.look_delta.1),
            )
        );
    }

    #[test]
    fn decode_matches_legacy_name_path_and_preserves_same_frame_edges() {
        let actions = core_actions();
        let batch = InputFrameBatch {
            session: 5,
            source: InputSourceId(2),
            render_clock_ms: 900,
            move_axis: (0.8, -0.4),
            look_delta: (123.0, -45.0),
            held: vec![ActionId(1), ActionId(9)],
            pressed: vec![ActionId(9), ActionId(5)],
            released: vec![ActionId(5)],
        };
        let bytes = encode_input_frame(&batch, &actions).unwrap();
        let decoded = decode_input_frame(&bytes, batch.session, &actions, 7).unwrap();
        let (legacy, unknown) = RawInputFrame::from_names_with_table(
            actions.table(),
            ["move_forward", "attack"],
            ["attack", "jump"],
            ["jump"],
            batch.move_axis,
            batch.look_delta,
            7,
            batch.render_clock_ms,
        );
        assert!(unknown.is_empty());
        assert_eq!(decoded.frame.held, legacy.held);
        assert_eq!(decoded.frame.pressed_latch, legacy.pressed_latch);
        assert_eq!(decoded.frame.released_latch, legacy.released_latch);
        assert_eq!(decoded.frame.move_axis, legacy.move_axis);
        assert_eq!(decoded.frame.look_delta, legacy.look_delta);
        let jump = bit(&actions, "jump");
        assert_eq!(decoded.frame.pressed_latch & jump, jump);
        assert_eq!(decoded.frame.released_latch & jump, jump);
        assert_eq!(
            decoded.frame.held & bit(&actions, "attack"),
            bit(&actions, "attack")
        );
    }

    #[test]
    fn mod_action_uses_stable_session_id() {
        let actions = mod_actions();
        let def = actions.lookup("mod.build").expect("mod 动作必须存在");
        assert_eq!(def.action, ActionId(1000));
        let batch = InputFrameBatch {
            session: 9,
            source: InputSourceId(1),
            render_clock_ms: 0,
            move_axis: (0.0, 0.0),
            look_delta: (0.0, 0.0),
            held: vec![def.action],
            pressed: vec![def.action],
            released: vec![def.action],
        };
        let bytes = encode_input_frame(&batch, &actions).unwrap();
        let decoded = decode_input_frame(&bytes, batch.session, &actions, 1).unwrap();
        let mask = 1u64 << def.channel_bit;
        assert_eq!(decoded.frame.held, mask);
        assert_eq!(decoded.frame.pressed_latch, mask);
        assert_eq!(decoded.frame.released_latch, mask);
    }

    #[test]
    fn layout_constants_match_exact_header() {
        assert_eq!(INPUT_FRAME_MAGIC, *b"VXINPUT1");
        assert_eq!(INPUT_FRAME_VERSION, 1);
        assert_eq!(INPUT_FRAME_OFFSET_VERSION, INPUT_FRAME_MAGIC.len());
        assert_eq!(INPUT_FRAME_OFFSET_LENGTH, INPUT_FRAME_OFFSET_VERSION + 2);
        assert_eq!(INPUT_FRAME_OFFSET_SESSION, INPUT_FRAME_OFFSET_LENGTH + 4);
        assert_eq!(INPUT_FRAME_OFFSET_SOURCE, INPUT_FRAME_OFFSET_SESSION + 8);
        assert_eq!(
            INPUT_FRAME_OFFSET_RENDER_CLOCK_MS,
            INPUT_FRAME_OFFSET_SOURCE + 8
        );
        assert_eq!(
            INPUT_FRAME_OFFSET_MOVE_X,
            INPUT_FRAME_OFFSET_RENDER_CLOCK_MS + 8
        );
        assert_eq!(INPUT_FRAME_OFFSET_MOVE_Y, INPUT_FRAME_OFFSET_MOVE_X + 4);
        assert_eq!(INPUT_FRAME_OFFSET_LOOK_X, INPUT_FRAME_OFFSET_MOVE_Y + 4);
        assert_eq!(INPUT_FRAME_OFFSET_LOOK_Y, INPUT_FRAME_OFFSET_LOOK_X + 4);
        assert_eq!(INPUT_FRAME_OFFSET_HELD_COUNT, INPUT_FRAME_OFFSET_LOOK_Y + 4);
        assert_eq!(
            INPUT_FRAME_OFFSET_PRESSED_COUNT,
            INPUT_FRAME_OFFSET_HELD_COUNT + INPUT_FRAME_COUNT_LEN
        );
        assert_eq!(
            INPUT_FRAME_OFFSET_RELEASED_COUNT,
            INPUT_FRAME_OFFSET_PRESSED_COUNT + INPUT_FRAME_COUNT_LEN
        );
        assert_eq!(
            INPUT_FRAME_HEADER_LEN,
            INPUT_FRAME_OFFSET_RELEASED_COUNT + INPUT_FRAME_COUNT_LEN
        );
        assert_eq!(INPUT_FRAME_PAYLOAD_OFFSET, INPUT_FRAME_HEADER_LEN);
        assert_eq!(INPUT_FRAME_MAX_ACTIONS_PER_LIST as u32, MAX_INPUT_CHANNELS);
        assert_eq!(
            INPUT_FRAME_MAX_ACTION_IDS,
            INPUT_FRAME_MAX_ACTIONS_PER_LIST * 3
        );
        assert_eq!(
            INPUT_FRAME_MAX_BYTES,
            INPUT_FRAME_HEADER_LEN + INPUT_FRAME_MAX_ACTION_IDS * INPUT_FRAME_ACTION_ID_LEN
        );
    }

    #[test]
    fn rejects_bad_magic_and_version() {
        let actions = core_actions();
        let bytes = encode_input_frame(&sample_batch(), &actions).unwrap();
        let mut bad_magic = bytes.clone();
        bad_magic[0] ^= 0xff;
        assert_eq!(
            decode_input_frame(&bad_magic, 7, &actions, 1),
            Err(InputFrameError::BadMagic)
        );
        let mut bad_version = bytes;
        write_u16(
            &mut bad_version,
            INPUT_FRAME_OFFSET_VERSION,
            INPUT_FRAME_VERSION + 1,
        );
        assert_eq!(
            decode_input_frame(&bad_version, 7, &actions, 1),
            Err(InputFrameError::UnsupportedVersion(INPUT_FRAME_VERSION + 1))
        );
    }

    #[test]
    fn rejects_length_errors_and_trailing_bytes() {
        let actions = core_actions();
        let bytes = encode_input_frame(&sample_batch(), &actions).unwrap();
        assert_eq!(
            decode_input_frame(&bytes[..INPUT_FRAME_HEADER_LEN - 1], 7, &actions, 1),
            Err(InputFrameError::Truncated)
        );

        let mut short = bytes.clone();
        short.pop();
        assert!(matches!(
            decode_input_frame(&short, 7, &actions, 1),
            Err(InputFrameError::LengthMismatch { .. })
        ));

        let mut long = bytes.clone();
        long.push(0);
        assert!(matches!(
            decode_input_frame(&long, 7, &actions, 1),
            Err(InputFrameError::LengthMismatch { .. })
        ));

        let mut short_payload = bytes[..bytes.len() - 1].to_vec();
        update_declared_len(&mut short_payload);
        assert_eq!(
            decode_input_frame(&short_payload, 7, &actions, 1),
            Err(InputFrameError::Truncated)
        );

        let mut trailing_payload = bytes;
        trailing_payload.push(0);
        update_declared_len(&mut trailing_payload);
        assert_eq!(
            decode_input_frame(&trailing_payload, 7, &actions, 1),
            Err(InputFrameError::TrailingBytes)
        );
    }

    #[test]
    fn rejects_oversized_frame_and_too_many_actions() {
        let actions = core_actions();
        let oversized = vec![0u8; INPUT_FRAME_MAX_BYTES + 1];
        assert_eq!(
            decode_input_frame(&oversized, 7, &actions, 1),
            Err(InputFrameError::TooLarge {
                len: INPUT_FRAME_MAX_BYTES + 1,
                max: INPUT_FRAME_MAX_BYTES,
            })
        );

        let bytes = encode_input_frame(&sample_batch(), &actions).unwrap();
        for offset in [
            INPUT_FRAME_OFFSET_HELD_COUNT,
            INPUT_FRAME_OFFSET_PRESSED_COUNT,
            INPUT_FRAME_OFFSET_RELEASED_COUNT,
        ] {
            let mut bad = bytes.clone();
            write_u32(
                &mut bad,
                offset,
                INPUT_FRAME_MAX_ACTIONS_PER_LIST as u32 + 1,
            );
            assert!(matches!(
                decode_input_frame(&bad, 7, &actions, 1),
                Err(InputFrameError::TooManyActions { .. })
            ));
        }

        let mut huge_count = bytes;
        write_u32(&mut huge_count, INPUT_FRAME_OFFSET_HELD_COUNT, u32::MAX);
        assert!(matches!(
            decode_input_frame(&huge_count, 7, &actions, 1),
            Err(InputFrameError::TooManyActions { .. })
        ));

        let mut too_many = sample_batch();
        too_many.held = vec![ActionId(1); INPUT_FRAME_MAX_ACTIONS_PER_LIST + 1];
        assert!(matches!(
            encode_input_frame(&too_many, &actions),
            Err(InputFrameError::TooManyActions { .. })
        ));
    }

    #[test]
    fn rejects_non_finite_floats_on_both_sides() {
        let actions = core_actions();
        let bytes = encode_input_frame(&sample_batch(), &actions).unwrap();
        for offset in [
            INPUT_FRAME_OFFSET_MOVE_X,
            INPUT_FRAME_OFFSET_MOVE_Y,
            INPUT_FRAME_OFFSET_LOOK_X,
            INPUT_FRAME_OFFSET_LOOK_Y,
        ] {
            for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
                let mut bad = bytes.clone();
                write_u32(&mut bad, offset, value.to_bits());
                assert_eq!(
                    decode_input_frame(&bad, 7, &actions, 1),
                    Err(InputFrameError::NonFiniteFloat)
                );
            }
        }
        let mut bad_batch = sample_batch();
        bad_batch.look_delta.1 = f32::NAN;
        assert_eq!(
            encode_input_frame(&bad_batch, &actions),
            Err(InputFrameError::NonFiniteFloat)
        );
    }

    #[test]
    fn rejects_invalid_ids_and_duplicates_within_a_list() {
        let actions = core_actions();
        let bytes = encode_input_frame(&sample_batch(), &actions).unwrap();
        let first_held = u32::from_le_bytes(
            bytes[INPUT_FRAME_PAYLOAD_OFFSET..INPUT_FRAME_PAYLOAD_OFFSET + 4]
                .try_into()
                .unwrap(),
        );
        let mut duplicate = bytes.clone();
        write_u32(
            &mut duplicate,
            INPUT_FRAME_PAYLOAD_OFFSET + INPUT_FRAME_ACTION_ID_LEN,
            first_held,
        );
        assert_eq!(
            decode_input_frame(&duplicate, 7, &actions, 1),
            Err(InputFrameError::DuplicateAction(first_held))
        );

        for invalid in [0, 9999] {
            let mut bad = bytes.clone();
            write_u32(&mut bad, INPUT_FRAME_PAYLOAD_OFFSET, invalid);
            assert_eq!(
                decode_input_frame(&bad, 7, &actions, 1),
                Err(InputFrameError::InvalidActionId(invalid))
            );
            let mut bad_batch = sample_batch();
            bad_batch.held[0] = ActionId(invalid);
            assert_eq!(
                encode_input_frame(&bad_batch, &actions),
                Err(InputFrameError::InvalidActionId(invalid))
            );
        }

        let mut duplicate_pressed = sample_batch();
        duplicate_pressed.pressed.push(ActionId(9));
        assert_eq!(
            encode_input_frame(&duplicate_pressed, &actions),
            Err(InputFrameError::DuplicateAction(9))
        );
        let mut duplicate_released = sample_batch();
        duplicate_released.released.push(ActionId(14));
        assert_eq!(
            encode_input_frame(&duplicate_released, &actions),
            Err(InputFrameError::DuplicateAction(14))
        );
    }

    #[test]
    fn rejects_wrong_session_source_and_clock_ranges() {
        let actions = core_actions();
        let bytes = encode_input_frame(&sample_batch(), &actions).unwrap();
        assert_eq!(
            decode_input_frame(&bytes, 8, &actions, 1),
            Err(InputFrameError::SessionMismatch {
                expected: 8,
                actual: 7,
            })
        );
        assert_eq!(
            decode_input_frame(&bytes, 0, &actions, 1),
            Err(InputFrameError::InvalidSession)
        );

        let mut zero_session = bytes.clone();
        write_u64(&mut zero_session, INPUT_FRAME_OFFSET_SESSION, 0);
        assert_eq!(
            decode_input_frame(&zero_session, 0, &actions, 1),
            Err(InputFrameError::InvalidSession)
        );

        let mut huge_session = bytes.clone();
        write_u64(&mut huge_session, INPUT_FRAME_OFFSET_SESSION, u64::MAX);
        assert_eq!(
            decode_input_frame(&huge_session, u64::MAX, &actions, 1),
            Err(InputFrameError::InvalidSession)
        );

        for source in [0, u64::MAX] {
            let mut bad = bytes.clone();
            write_u64(&mut bad, INPUT_FRAME_OFFSET_SOURCE, source);
            assert_eq!(
                decode_input_frame(&bad, 7, &actions, 1),
                Err(InputFrameError::InvalidSource(source))
            );
        }

        let mut bad_clock = bytes;
        write_u64(&mut bad_clock, INPUT_FRAME_OFFSET_RENDER_CLOCK_MS, u64::MAX);
        assert_eq!(
            decode_input_frame(&bad_clock, 7, &actions, 1),
            Err(InputFrameError::RenderClockOutOfRange(u64::MAX))
        );
    }

    #[test]
    fn rejects_action_channel_out_of_range() {
        static BAD_TABLE: [ActionDef; 1] = [ActionDef {
            name: "bad",
            action: ActionId(5),
            channel_bit: MAX_INPUT_CHANNELS,
        }];
        let bad_actions = ResolvedActions::resolve(&BAD_TABLE, &[]).unwrap();
        let core = core_actions();
        let batch = InputFrameBatch {
            session: 7,
            source: InputSourceId(1),
            render_clock_ms: 0,
            move_axis: (0.0, 0.0),
            look_delta: (0.0, 0.0),
            held: vec![ActionId(5)],
            pressed: Vec::new(),
            released: Vec::new(),
        };
        let bytes = encode_input_frame(&batch, &core).unwrap();
        assert_eq!(
            decode_input_frame(&bytes, 7, &bad_actions, 1),
            Err(InputFrameError::ActionChannelOutOfRange(5))
        );
        assert_eq!(
            encode_input_frame(&batch, &bad_actions),
            Err(InputFrameError::ActionChannelOutOfRange(5))
        );
    }
}
