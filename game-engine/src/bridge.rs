//! 跨边界装配点：引擎与 FFI 适配层之间唯一共享的句柄集合。
//!
//! 只包含纯数据通道，不包含 World / App / 任何 Godot 类型。跨线程字段都是
//! Arc 内部的 Clone 句柄，因此可以廉价克隆给后台线程。
//!
//! 泛型于 GameSpec：载荷 / 事件 / 语义注册表由游戏侧绑定。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::input::control::InputSourceId;
use crate::input::raw::RawInputFrame;
use crate::input::staging::InputStaging;
use crate::presentation::command::{PresentationFrame, PresentationSlot};
use crate::presentation::event::{PresentationEventQueue, TimedPresentationEvent};
use crate::presentation::field_samples::{FieldCatalog, SampleBatch};
use crate::presentation::packed::{FrameStreams, PackedHeader};
use crate::projection::{CatalogVersion, ObserverId, SessionId};
use crate::spec::GameSpec;

/// 一帧经观察者授权的表现字段数据（纯逻辑值，不含 World / 游戏侧类型）。
///
/// `catalog` 与 `batch` 必须来自同一个观察者、同一会话、同一授权目录版本，
/// 并由 [`FieldFrameSlot::publish`] 整体原子发布，禁止只替换其中一半。
/// `session` / `public_catalog_version` 为 `None` 表示未授权/失败关闭，单槽会
/// 拒绝该帧并改为发布显式清空帧。
///
/// 显式清空帧由 [`FieldFrame::clear`] 构造：空目录、空批次、会话/公共目录版本
/// 均为 `None`、观察者为哨兵 `ObserverId::new(0)`，不含任何旧观察者的私有数据。
/// `take_field_frame` 返回 `Some(frame)` 且 `frame.is_clear()` 为真时，Godot 必须
/// 立即清掉旧展示；取走一次后单槽为空，后续 `None` 才表示「本帧没有新帧」。
#[derive(Clone, Debug, PartialEq)]
pub struct FieldFrame {
    /// 观察者授权短目录（仅含该观察者可见字段）；清空帧为空目录。
    pub catalog: FieldCatalog,
    /// 与目录版本一致的批量采样结果；清空帧为空批次。
    pub batch: SampleBatch,
    /// 所属观察者；清空帧为哨兵 `ObserverId::new(0)`。
    pub observer: ObserverId,
    /// 当前投影会话；断线/失败关闭/清空帧为 `None`。
    pub session: Option<SessionId>,
    /// 逐连接公共字段目录版本；未授权/失败关闭/清空帧为 `None`。
    pub public_catalog_version: Option<CatalogVersion>,
}

impl FieldFrame {
    /// 构造显式一次性清空帧：空目录、空样本，不携带任何私有/旧会话数据。
    #[must_use]
    pub fn clear() -> Self {
        let catalog = FieldCatalog::empty();
        let catalog_version = catalog.version();
        Self {
            catalog,
            batch: SampleBatch {
                catalog_version,
                render_tick: 0.0,
                samples: Vec::new(),
                expired: Vec::new(),
            },
            observer: ObserverId::new(0),
            session: None,
            public_catalog_version: None,
        }
    }

    /// 是否为显式清空帧（用于区分「清空旧展示」与「没有新帧」）。
    #[must_use]
    pub fn is_clear(&self) -> bool {
        self.observer.get() == 0
            && self.session.is_none()
            && self.public_catalog_version.is_none()
            && self.catalog.is_empty()
            && self.catalog.public_catalog_version().is_none()
            && self.batch.samples.is_empty()
            && self.batch.expired.is_empty()
            && self.batch.render_tick == 0.0
            && self.batch.catalog_version == self.catalog.version()
    }
}

/// 授权字段帧单槽（Bevy 写、Godot 取）。
///
/// 句柄内部以 `Arc<Mutex<...>>` 共享状态，`Clone` 共享同一份单槽；
/// 与 [`ClientBridge::reset`] 隔离：新会话会创建全新的单槽，旧句柄看不到新会话
/// 的帧。发布整帧是原子的，覆盖旧帧会整体替换目录与批次，不会留下旧目录/旧批次
/// 的混合状态；发布非法/未授权帧会失败关闭并把旧帧替换为显式清空帧，保证已取走
/// 旧帧的展示端也能收到一次性清理信号。
#[derive(Clone, Default)]
pub struct FieldFrameSlot {
    inner: Arc<Mutex<FieldSlotState>>,
}

#[derive(Default)]
struct FieldSlotState {
    pending: Option<Arc<FieldFrame>>,
    /// 自上次合法帧发布后是否已经排入/交付过显式清空帧，避免持续断线刷屏。
    clear_emitted: bool,
}

impl FieldFrameSlot {
    /// 新建空单槽。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, FieldSlotState> {
        match self.inner.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// 原子发布一整帧。返回 `true` 表示新帧已被接受并写入（覆盖旧帧也算）；
    /// 返回 `false` 表示帧未通过授权校验，且单槽已被替换为显式清空帧（失败关闭，
    /// 不会留下未授权旧状态，也不会让展示端把撤销误判为「没有新帧」）。
    ///
    /// 校验包括：会话与公共目录版本非空、目录的公共目录版本与其一致、批次
    /// 目录版本与目录一致、批次渲染时刻有限、所有采样/过期短 ID 均属于该授权
    /// 目录。显式清空帧自身可被接受。
    pub fn publish(&self, frame: Arc<FieldFrame>) -> bool {
        if frame.is_clear() {
            let mut guard = self.lock();
            guard.pending = Some(frame);
            guard.clear_emitted = true;
            return true;
        }
        if !frame_is_authorized(&frame) {
            let mut guard = self.lock();
            if !guard.clear_emitted {
                guard.pending = Some(Arc::new(FieldFrame::clear()));
                guard.clear_emitted = true;
            }
            return false;
        }
        let mut guard = self.lock();
        guard.pending = Some(frame);
        guard.clear_emitted = false;
        true
    }

    /// 取走最新帧；没有则返回 `None`（取走后槽为空）。
    ///
    /// 注意：返回的可能是显式清空帧（[`FieldFrame::is_clear`]），也可能是授权帧；
    /// 只有 `None` 表示本帧无新帧。
    pub fn take(&self) -> Option<Arc<FieldFrame>> {
        self.lock().pending.take()
    }

    /// 清空旧展示：把单槽替换为显式一次性清空帧（等价于 [`Self::revoke`]）。
    pub fn clear(&self) {
        self.revoke();
    }

    /// 撤销授权/断线/失败关闭：立即用显式一次性清空帧替换待取帧。
    ///
    /// 旧展示端下一次 `take_field_frame()` 会得到 `Some(clear_frame)` 并清空展示，
    /// 再下一次才回到 `None`（无新帧）；旧未取走帧不会继续泄漏。同一合法帧之后
    /// 重复撤销只排入一次清空，直到下一次合法发布重新进入可撤销状态。
    pub fn revoke(&self) {
        let mut guard = self.lock();
        if !guard.clear_emitted {
            guard.pending = Some(Arc::new(FieldFrame::clear()));
            guard.clear_emitted = true;
        }
    }

    /// 是否有一帧尚未被取走（包括显式清空帧）。
    pub fn has_pending(&self) -> bool {
        self.lock().pending.is_some()
    }
}

fn frame_is_authorized(frame: &FieldFrame) -> bool {
    let (Some(_session), Some(public_version)) = (frame.session, frame.public_catalog_version)
    else {
        return false;
    };
    if frame.catalog.public_catalog_version() != Some(public_version) {
        return false;
    }
    if !frame.batch.render_tick.is_finite()
        || frame.batch.catalog_version != frame.catalog.version()
    {
        return false;
    }
    frame
        .batch
        .samples
        .iter()
        .all(|sample| frame.catalog.entry(sample.field).is_some())
        && frame
            .batch
            .expired
            .iter()
            .all(|expired| frame.catalog.entry(expired.field).is_some())
}

/// 客户端与核心之间的桥。
pub struct ClientBridge<S: GameSpec> {
    /// 输入暂存区（Godot 写、Bevy 读）。
    pub input: InputStaging,
    /// 表现帧单槽（Bevy 写、Godot 取）。
    pub slot: PresentationSlot<S::Payload>,
    /// 表现事件队列（Bevy 推、Godot drain）。
    pub events: PresentationEventQueue<S::Event>,
    /// 运行时语义注册表（Godot / mod 注册，Bevy 作为 Resource 读取）。
    pub semantics: S::Semantics,
    /// 授权表现字段单槽（Bevy 写、Godot 取）；按会话隔离，Clone 共享。
    field_frames: FieldFrameSlot,
    session: u64,
    submitted_frames: Arc<AtomicU64>,
    unknown_actions: Arc<AtomicU64>,
    /// 诊断快照（Bevy 每帧写、Godot 随时读）。
    ///
    /// Godot 与 Bevy 不在同一线程，不能读 World，所以诊断只以纯数据快照过界。
    diagnostics: Arc<Mutex<S::Diagnostics>>,
}

impl<S: GameSpec> Clone for ClientBridge<S> {
    fn clone(&self) -> Self {
        Self {
            input: self.input.clone(),
            slot: self.slot.clone(),
            events: self.events.clone(),
            semantics: self.semantics.clone(),
            field_frames: self.field_frames.clone(),
            session: self.session,
            submitted_frames: Arc::clone(&self.submitted_frames),
            unknown_actions: Arc::clone(&self.unknown_actions),
            diagnostics: Arc::clone(&self.diagnostics),
        }
    }
}

impl<S: GameSpec> ClientBridge<S>
where
    S::Semantics: Default,
{
    /// 新建一个会话的桥。
    pub fn new(session: u64) -> Self {
        Self::with_semantics(session, S::Semantics::default())
    }
}

impl<S: GameSpec> ClientBridge<S> {
    /// 复用一份已存在的语义注册表。
    pub fn with_semantics(session: u64, semantics: S::Semantics) -> Self {
        Self {
            input: InputStaging::new(),
            slot: PresentationSlot::new(),
            events: PresentationEventQueue::new(),
            semantics,
            field_frames: FieldFrameSlot::new(),
            session,
            submitted_frames: Arc::new(AtomicU64::new(0)),
            unknown_actions: Arc::new(AtomicU64::new(0)),
            diagnostics: Arc::new(Mutex::new(S::Diagnostics::default())),
        }
    }

    pub fn session(&self) -> u64 {
        self.session
    }

    /// Godot 侧：提交一帧原始输入（含渲染时钟）。
    pub fn submit_input_frame(
        &self,
        source: InputSourceId,
        frame: RawInputFrame,
        unknown_actions: usize,
    ) {
        if unknown_actions > 0 {
            self.unknown_actions
                .fetch_add(unknown_actions as u64, Ordering::Relaxed);
        }
        self.submitted_frames.fetch_add(1, Ordering::Relaxed);
        self.input.submit(source, frame);
    }

    /// Godot 侧：暂停 / 恢复输入采集。
    pub fn set_input_suspended(&self, suspended: bool) {
        self.input.set_suspended(suspended);
    }

    /// Godot 侧：取走最新表现帧（没有则 None）。
    pub fn take_presentation_frame(&self) -> Option<Arc<PresentationFrame<S::Payload>>> {
        let frame = self.slot.take()?;
        if frame.session != self.session {
            return None;
        }
        Some(frame)
    }

    /// Godot 侧：取走最新表现帧的 GPF1 打包字节（兼容通道，惰性编码）。
    pub fn take_packed_presentation_frame(&self) -> Option<Arc<[u8]>> {
        let entry = self.slot.take_entry()?;
        if entry.frame.session != self.session {
            return None;
        }
        let bytes = crate::presentation::packed::encode_frame::<S::Payload>(&entry.frame);
        Some(Arc::from(bytes.into_boxed_slice()))
    }

    /// Godot 侧：取走最新表现帧的 SoA 流 + 帧头（快通道，零解码）。
    pub fn take_streams(&self) -> Option<(PackedHeader, FrameStreams)> {
        let (header, streams) = self.slot.take_streams()?;
        if header.session != self.session {
            return None;
        }
        Some((header, streams))
    }

    /// Godot 侧：取走最新授权表现字段帧（没有新帧则 `None`）。
    ///
    /// **清空语义（区分「无新帧」与「清空旧展示」）**：
    /// - 返回 `None` = 本帧没有新帧（单槽为空；可能已被上一帧消费），Godot 不应
    ///   推断旧展示已撤销，保持现状即可；
    /// - 返回 `Some(frame)` 且 [`FieldFrame::is_clear`] 为真 = 显式一次性清空帧
    ///   （空目录、空批次、无会话/公共目录版本与私有数据），Godot 必须立即清掉
    ///   旧展示；该帧只能取走一次，下一次取走回到 `None`；
    /// - 投影断线、失败关闭、撤权、目录切换错误或 `LocalProjection` /
    ///   `RemoteProjection` 资源缺失时，发布系统会立即把单槽替换为显式清空帧；
    ///   若旧帧尚未取走也被整体覆盖，绝不泄漏旧授权状态；
    /// - 本方法消费式取走；[`ClientBridge::reset`] 创建全新单槽，旧会话句柄与
    ///   新会话隔离；本会话尚未发布过授权帧时返回 `None`，不合成空帧。
    pub fn take_field_frame(&self) -> Option<Arc<FieldFrame>> {
        self.field_frames.take()
    }

    /// 发布侧：拿共享的授权字段单槽句柄（目录/批次原子发布，可清空/撤权）。
    pub fn field_frame_slot(&self) -> FieldFrameSlot {
        self.field_frames.clone()
    }

    /// Godot 侧：取走全部待处理表现事件（保序，带 tick）。
    pub fn drain_presentation_events(&self) -> Vec<TimedPresentationEvent<S::Event>> {
        self.events.drain()
    }

    /// Bevy 侧：推入一条表现事件。队列满返回 false。
    pub fn push_presentation_event(&self, tick: u32, event: S::Event) -> bool {
        self.events.push(tick, event)
    }

    pub fn dropped_events(&self) -> u64 {
        self.events.dropped()
    }

    pub fn submitted_frames(&self) -> u64 {
        self.submitted_frames.load(Ordering::Relaxed)
    }

    pub fn unknown_actions(&self) -> u64 {
        self.unknown_actions.load(Ordering::Relaxed)
    }

    /// 另一线程：读取最近一帧诊断快照。
    ///
    /// 快照在 Bevy 的每帧末尾刷新，因此读到的永远是「上一帧结束时的状态」。
    pub fn diagnostics(&self) -> S::Diagnostics {
        match self.diagnostics.lock() {
            Ok(slot) => slot.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// Bevy 侧：拿可写快照句柄，交给诊断采集系统。
    pub(crate) fn diagnostics_handle(&self) -> Arc<Mutex<S::Diagnostics>> {
        Arc::clone(&self.diagnostics)
    }

    /// 会话切换时清理残留（重启 Bevy 前调用）。语义注册表保留。
    pub fn reset(&self, session: u64) -> Self {
        Self {
            input: InputStaging::new(),
            slot: PresentationSlot::new(),
            events: PresentationEventQueue::new(),
            semantics: self.semantics.clone(),
            field_frames: FieldFrameSlot::new(),
            session,
            submitted_frames: Arc::new(AtomicU64::new(0)),
            unknown_actions: Arc::new(AtomicU64::new(0)),
            diagnostics: Arc::new(Mutex::new(S::Diagnostics::default())),
        }
    }
}

impl<S: GameSpec> Default for ClientBridge<S>
where
    S::Semantics: Default,
{
    fn default() -> Self {
        Self::new(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::StableEntityId;
    use crate::input::actions::EmptyActions;
    use crate::presentation::command::PresentationCommand;
    use crate::spec::DefaultSpec;

    #[test]
    fn stale_session_frames_are_dropped() {
        let bridge = ClientBridge::<DefaultSpec>::new(1);
        bridge.slot.publish(Arc::new(PresentationFrame {
            session: 0,
            seq: 1,
            tick: 1,
            render_clock_ms: 0,
            timestep_ms: 0.0,
            commands: vec![PresentationCommand::Despawn {
                id: StableEntityId(1),
            }]
            .into(),
        }));
        assert!(bridge.take_presentation_frame().is_none());
    }

    #[test]
    fn current_session_frame_is_returned() {
        let bridge = ClientBridge::<DefaultSpec>::new(3);
        bridge.slot.publish(Arc::new(PresentationFrame {
            session: 3,
            seq: 2,
            tick: 9,
            render_clock_ms: 77,
            timestep_ms: 16.6,
            commands: Vec::new().into(),
        }));
        let frame = bridge
            .take_presentation_frame()
            .expect("本 session 的帧应可取走");
        assert_eq!(frame.seq, 2);
        assert_eq!(frame.tick, 9);
    }

    #[test]
    fn field_frame_revoke_is_explicit_one_shot_clear_not_no_frame() {
        let bridge = ClientBridge::<DefaultSpec>::new(1);
        assert!(bridge.take_field_frame().is_none(), "初始无新帧为 None");

        let slot = bridge.field_frame_slot();
        slot.revoke();
        let clear = bridge
            .take_field_frame()
            .expect("撤销必须给出显式清空帧，不能伪装成无新帧");
        assert!(clear.is_clear());
        assert!(clear.catalog.is_empty());
        assert!(clear.batch.samples.is_empty());
        assert_eq!(clear.observer.get(), 0);
        assert_eq!(clear.session, None);
        assert_eq!(clear.public_catalog_version, None);
        assert!(bridge.take_field_frame().is_none(), "清空帧只能消费一次");

        // 同一合法帧之后重复撤销不刷屏；重置会话创建全新隔离单槽。
        slot.revoke();
        assert!(bridge.take_field_frame().is_none());
        assert!(slot.publish(Arc::new(FieldFrame::clear())));
        let reset = bridge.reset(2);
        assert!(reset.take_field_frame().is_none());
        assert!(bridge.take_field_frame().is_some());
    }

    #[test]
    fn submitting_unknown_actions_is_counted_not_fatal() {
        let bridge = ClientBridge::<DefaultSpec>::new(1);
        let (frame, unknown) = RawInputFrame::from_names::<EmptyActions>(
            ["jump", "some_future_action"],
            [],
            [],
            (0.0, 0.0),
            (0.0, 0.0),
            1,
            0,
        );
        bridge.submit_input_frame(InputSourceId(1), frame, unknown.len());
        assert_eq!(bridge.unknown_actions(), 2);
        assert_eq!(bridge.submitted_frames(), 1);
    }
}
