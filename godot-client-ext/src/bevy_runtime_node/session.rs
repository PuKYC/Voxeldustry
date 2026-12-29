//! 本地后台线程的唯一所有者。节点借用桥接数据，接收事件后发信号。
use crossbeam_channel::{bounded, unbounded, Receiver, Sender};
use game_core::bevy_backend::{
    run_bevy_backend, BevyBackendConfig, BevyControlMsg, BevyLifecycleMsg, FromBevy,
};
use game_core::package::ActiveModUi;
use game_core::presentation::semantics::SemanticRegistry;
use game_core::rules::source::Options as RuleOptions;
use game_core::rules::RuleTraceHandle;
use game_core::spec::{ClientBridge, SessionTables};
use game_core::static_data::ObjectTablesHandle;
use std::thread::{self, JoinHandle};

#[derive(Default)]
enum ModUiSession {
    #[default]
    Inactive,
    Starting(Receiver<Vec<ActiveModUi>>),
    Started(Vec<ActiveModUi>),
}

impl ModUiSession {
    fn mark_started(&mut self) {
        if let Self::Starting(rx) = self {
            *self = Self::Started(rx.try_recv().unwrap_or_default());
        }
    }

    fn rows(&self) -> &[ActiveModUi] {
        match self {
            Self::Started(rows) => rows,
            Self::Inactive | Self::Starting(_) => &[],
        }
    }
}

#[derive(Default)]
pub(super) struct BackendSession {
    // 候选后端拥有独立的诊断缓冲区，只有 Started 才一起切换。
    pub(super) rule_trace: RuleTraceHandle,
    candidate: Option<Box<BackendSession>>,
    save_dir: Option<std::path::PathBuf>,
    tables: SessionTables,
    pending: Option<Receiver<SessionTables>>,
    /// 编译生存把真实对象表句柄单独回传；不能伪造默认句柄冒充已发布。
    pending_objects: Option<Receiver<ObjectTablesHandle>>,
    accepting_input: bool,
    pub(super) objects: ObjectTablesHandle,
    candidate_objects: Option<ObjectTablesHandle>,
    /// 每次启动 Bevy 后台时递增。
    /// 用于过滤旧线程残留消息。
    id: u64,

    /// Godot -> Bevy 控制通道。
    to_bevy: Option<Sender<BevyControlMsg>>,

    /// Bevy -> Godot 生命周期通道。
    from_bevy: Option<Receiver<FromBevy>>,

    /// Bevy 后台线程。
    worker: Option<JoinHandle<()>>,

    /// 输入 / 表现通道（与后台线程共享同一组 `Arc` 句柄）。
    bridge: Option<ClientBridge>,

    mod_ui: ModUiSession,
}

impl BackendSession {
    pub(super) fn tables(&self) -> &SessionTables {
        &self.tables
    }

    pub(super) fn input(&self) -> Option<(&ClientBridge, &SessionTables)> {
        self.accepting_input
            .then_some((self.bridge.as_ref()?, &self.tables))
    }

    pub(super) fn id(&self) -> u64 {
        self.id
    }
    pub(super) fn bridge(&self) -> Option<&ClientBridge> {
        self.bridge.as_ref()
    }

    // 发出停止请求不等于线程已回收。
    pub(super) fn is_running(&self) -> bool {
        self.worker.is_some()
    }

    pub(super) fn active_ui(&self) -> &[ActiveModUi] {
        if self.worker.as_ref().is_none_or(JoinHandle::is_finished) {
            return &[];
        }
        self.mod_ui.rows()
    }

    /// 不让候选线程覆盖现有会话的表和输入桥，也不允许两个写者打开同一个目录。
    pub(super) fn launch(
        &mut self,
        config: BevyBackendConfig,
        semantics: SemanticRegistry,
        survival: Option<RuleOptions>,
    ) {
        self.candidate.take();
        if self.is_running() {
            let mut candidate = Box::<Self>::default();
            candidate.id = self.id;
            if self
                .save_dir
                .as_ref()
                .zip(config.save_dir.as_ref())
                .is_some_and(|(a, b)| {
                    a == b
                        || a.canonicalize()
                            .ok()
                            .zip(b.canonicalize().ok())
                            .is_some_and(|(a, b)| a == b)
                })
            {
                let (tx, rx) = unbounded();
                candidate.from_bevy = Some(rx);
                let _ = tx.send(FromBevy {
                    session: self.id,
                    payload: BevyLifecycleMsg::Error {
                        code: "save.slot_in_use".into(),
                        message: "请先停止当前世界再打开同一存档".into(),
                    },
                });
            } else {
                candidate.spawn(config, semantics, survival);
            }
            self.candidate = Some(candidate);
        } else {
            self.spawn(config, semantics, survival);
        }
    }

    /// 显式启动编译生存会话（仅内存离线 60 Hz，无旧档/旧规则选项/旧 mod UI）。
    ///
    /// 仍走候选会话隔离：正在运行时新会话作为候选，失败不会覆盖现有会话。
    pub(super) fn launch_compiled_survival(&mut self, semantics: SemanticRegistry) {
        self.candidate.take();
        if self.is_running() {
            let mut candidate = Box::<Self>::default();
            candidate.id = self.id;
            candidate.spawn_compiled_survival(semantics);
            self.candidate = Some(candidate);
        } else {
            self.spawn_compiled_survival(semantics);
        }
    }

    fn spawn_compiled_survival(&mut self, semantics: SemanticRegistry) {
        assert!(
            !self.is_running(),
            "previous backend still owns shared handles"
        );
        self.id = self.id.wrapping_add(1);
        self.save_dir = None;
        let session = self.id;

        let (ctrl_tx, ctrl_rx) = unbounded();
        let (life_tx, life_rx) = unbounded();
        let (tables_tx, tables_rx) = bounded(1);
        let (objects_tx, objects_rx) = bounded(1);
        self.rule_trace.clear_snapshot();
        self.pending = Some(tables_rx);
        self.candidate_objects = None;
        self.pending_objects = Some(objects_rx);
        self.accepting_input = false;
        self.to_bevy = Some(ctrl_tx);
        self.from_bevy = Some(life_rx);
        // 新版编译生存不接旧 mod / 包 UI，保持 Inactive。
        self.mod_ui = ModUiSession::Inactive;

        let bridge = ClientBridge::with_semantics(session, semantics);
        let thread_bridge = bridge.clone();
        self.bridge = Some(bridge);

        self.worker = Some(thread::spawn(move || {
            let _ = game_core::bevy_backend::run_bevy_backend_compiled_survival_with_tables(
                ctrl_rx,
                life_tx,
                session,
                thread_bridge,
                tables_tx,
                objects_tx,
            );
        }));
    }

    fn spawn(
        &mut self,
        mut config: BevyBackendConfig,
        semantics: SemanticRegistry,
        survival: Option<RuleOptions>,
    ) {
        assert!(
            !self.is_running(),
            "previous backend still owns shared handles"
        );
        self.id = self.id.wrapping_add(1);
        self.save_dir.clone_from(&config.save_dir);
        let session = self.id;

        let (ctrl_tx, ctrl_rx) = unbounded();
        let (life_tx, life_rx) = unbounded();
        let (tables_tx, tables_rx) = bounded(1);
        config.session_tables_tx = Some(tables_tx);
        self.rule_trace.clear_snapshot();
        config.rule_trace = Some(self.rule_trace.clone());
        self.pending = Some(tables_rx);
        self.pending_objects = None;
        self.candidate_objects = Some(ObjectTablesHandle::default());
        config.object_tables = self.candidate_objects.clone();
        self.accepting_input = false;

        self.to_bevy = Some(ctrl_tx);
        self.from_bevy = Some(life_rx);

        // This entry point launches a local simulation, not a remote replica. Read-only
        // inspection relaxes the saved mod identity checks, so do not mount UI there.
        self.mod_ui = if config.read_only {
            ModUiSession::Inactive
        } else {
            let (ui_tx, ui_rx) = bounded(1);
            config.active_mod_ui_tx = Some(ui_tx);
            ModUiSession::Starting(ui_rx)
        };

        // 跨边界句柄：Godot 主线程留一份，后台线程拿一份克隆（内部是 Arc 共享）。
        let bridge = ClientBridge::with_semantics(session, semantics);
        let thread_bridge = bridge.clone();
        self.bridge = Some(bridge);

        self.worker = Some(thread::spawn(move || {
            if let Some(options) = survival {
                game_core::bevy_backend::run_bevy_backend_with_rule_options(
                    ctrl_rx,
                    life_tx,
                    session,
                    config,
                    thread_bridge,
                    options,
                );
            } else {
                run_bevy_backend(ctrl_rx, life_tx, session, config, thread_bridge);
            }
        }));
    }

    /// 仅取一条，先更新资源状态，再由节点发信号。
    pub(super) fn poll(&mut self) -> Option<BevyLifecycleMsg> {
        if let Some(candidate) = &mut self.candidate {
            if let Some(event) = candidate.poll_one() {
                match &event {
                    BevyLifecycleMsg::Started => {
                        let ready = self.candidate.take().unwrap();
                        *self = *ready;
                    }
                    BevyLifecycleMsg::Error { .. } | BevyLifecycleMsg::Stopped(_) => {
                        self.candidate.take();
                    }
                    _ => {}
                }
                return Some(event);
            }
        }
        self.poll_one()
    }

    fn poll_one(&mut self) -> Option<BevyLifecycleMsg> {
        let msg = self
            .from_bevy
            .as_ref()?
            .try_iter()
            .find(|msg| msg.session == self.id)?;
        match &msg.payload {
            BevyLifecycleMsg::Started => {
                let tables = self.pending.take().and_then(|rx| rx.try_recv().ok());
                let objects = self
                    .candidate_objects
                    .take()
                    .or_else(|| self.pending_objects.take()?.try_recv().ok());
                if tables.is_none() || objects.is_none() {
                    let missing = if tables.is_none() {
                        "会话动作表"
                    } else {
                        "对象表句柄"
                    };
                    self.deactivate();
                    if let Some(tx) = self.to_bevy.take() {
                        let _ = tx.send(BevyControlMsg::Shutdown);
                    }
                    return Some(BevyLifecycleMsg::Error {
                        code: "compiled_survival.session_tables".into(),
                        message: format!("编译生存启动未发布{missing}，已停止后台"),
                    });
                }
                self.tables = tables.expect("checked above");
                self.objects = objects.expect("checked above");
                self.accepting_input = self.to_bevy.is_some();
                self.mod_ui.mark_started();
            }
            BevyLifecycleMsg::Error { .. } => self.deactivate(),
            BevyLifecycleMsg::Stopped(_) => self.finish(),
            _ => {}
        }
        Some(msg.payload)
    }

    pub(super) fn send_control(&self, msg: BevyControlMsg) {
        if let Some(tx) = &self.to_bevy {
            let _ = tx.send(msg);
        }
    }

    fn deactivate(&mut self) {
        // 后台线程可能仍在完成 Last；切断句柄，避免迟到的快照重新出现。
        self.rule_trace = RuleTraceHandle::default();
        self.pending = None;
        self.pending_objects = None;
        self.candidate_objects = None;
        self.accepting_input = false;
        self.mod_ui = ModUiSession::Inactive;
    }

    pub(super) fn request_shutdown(&mut self) {
        self.candidate.take();
        self.deactivate();
        if let Some(tx) = self.to_bevy.take() {
            let _ = tx.send(BevyControlMsg::Shutdown);
        }
    }

    // 两种停止均允许继续排空生命周期消息。
    fn finish(&mut self) {
        self.deactivate();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        self.to_bevy = None;
    }

    pub(super) fn shutdown_blocking(&mut self) {
        self.request_shutdown();
        self.finish();
        self.bridge = None;
    }
}

impl Drop for BackendSession {
    fn drop(&mut self) {
        self.shutdown_blocking();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_failure_keeps_the_current_input_and_session() {
        let mut current = BackendSession::default();
        current.id = 7;
        current
            .rule_trace
            .set_config(game_core::rules::RuleTraceConfig {
                enabled: true,
                ..Default::default()
            });
        current.accepting_input = true;
        current.bridge = Some(ClientBridge::with_semantics(7, SemanticRegistry::new()));
        let (events, incoming) = unbounded();
        let mut candidate = Box::<BackendSession>::default();
        candidate.id = 8;
        candidate.from_bevy = Some(incoming);
        current.candidate = Some(candidate);
        events
            .send(FromBevy {
                session: 8,
                payload: BevyLifecycleMsg::Error {
                    code: "save.invalid".into(),
                    message: "invalid slot".into(),
                },
            })
            .unwrap();
        assert!(matches!(
            current.poll(),
            Some(BevyLifecycleMsg::Error { .. })
        ));
        assert!(current.candidate.is_none());
        assert!(current.input().is_some());
        assert_eq!(current.id(), 7);
        assert!(current.rule_trace.snapshot().enabled);
        let previous = current.rule_trace.clone();
        current.request_shutdown();
        assert!(previous.snapshot().enabled);
        assert!(!current.rule_trace.snapshot().enabled);
    }

    #[test]
    fn mod_ui_session_only_reveals_rows_after_started() {
        let (tx, rx) = bounded(1);
        let mut state = ModUiSession::Starting(rx);
        tx.send(vec![ActiveModUi {
            id: "fishing".into(),
            descriptor: "{}".into(),
            actions: vec!["cast_line".into()],
        }])
        .unwrap();
        assert!(state.rows().is_empty(), "assembly alone does not expose UI");
        state.mark_started();
        assert_eq!(state.rows()[0].id, "fishing");
        state = ModUiSession::Inactive;
        state.mark_started();
        assert!(
            state.rows().is_empty(),
            "stopped/failed/remote state has no UI"
        );
    }

    #[test]
    fn request_once_then_join_preserves_queued_stop() {
        let (tx, rx) = unbounded();
        let (events, incoming) = unbounded();
        let worker = thread::spawn(move || {
            let timeout = std::time::Duration::from_secs(5);
            let Ok(BevyControlMsg::Shutdown) = rx.recv_timeout(timeout) else {
                return;
            };
            if matches!(
                rx.recv_timeout(timeout),
                Err(crossbeam_channel::RecvTimeoutError::Disconnected)
            ) {
                events
                    .send(FromBevy {
                        session: 7,
                        payload: BevyLifecycleMsg::Stopped(0),
                    })
                    .unwrap();
            }
        });
        let mut session = BackendSession {
            rule_trace: RuleTraceHandle::default(),
            id: 7,
            candidate: None,
            save_dir: None,
            worker: Some(worker),
            to_bevy: Some(tx),
            from_bevy: Some(incoming),
            bridge: None,
            mod_ui: ModUiSession::Inactive,
            tables: Default::default(),
            pending: None,
            pending_objects: None,
            accepting_input: false,
            objects: Default::default(),
            candidate_objects: None,
        };
        session.request_shutdown();
        session.request_shutdown();
        assert!(session.is_running());
        session.shutdown_blocking();
        assert!(!session.is_running());
        assert!(matches!(session.poll(), Some(BevyLifecycleMsg::Stopped(0))));
        assert!(session.poll().is_none());
    }

    #[test]
    fn only_current_stop_joins_and_preserves_final_snapshot() {
        let (events, incoming) = unbounded();
        let mut session = BackendSession {
            rule_trace: RuleTraceHandle::default(),
            id: 1,
            candidate: None,
            save_dir: None,
            worker: Some(thread::spawn(|| {})),
            from_bevy: Some(incoming),
            bridge: Some(ClientBridge::with_semantics(1, SemanticRegistry::new())),
            to_bevy: None,
            mod_ui: ModUiSession::Inactive,
            tables: Default::default(),
            pending: None,
            pending_objects: None,
            accepting_input: false,
            objects: Default::default(),
            candidate_objects: None,
        };
        events
            .send(FromBevy {
                session: 0,
                payload: BevyLifecycleMsg::Stopped(1),
            })
            .unwrap();
        assert!(session.poll().is_none());
        assert!(session.is_running());
        events
            .send(FromBevy {
                session: 1,
                payload: BevyLifecycleMsg::Stopped(1),
            })
            .unwrap();
        assert!(matches!(session.poll(), Some(BevyLifecycleMsg::Stopped(1))));
        assert!(!session.is_running());
        assert!(session.bridge().is_some());
        session.shutdown_blocking();
        assert!(session.bridge().is_none());
    }

    #[test]
    fn started_consumes_published_tables_and_real_object_handle() {
        let (events, incoming) = unbounded();
        let (tables_tx, tables_rx) = bounded(1);
        let (objects_tx, objects_rx) = bounded(1);
        tables_tx.send(SessionTables::default()).unwrap();
        let published_objects = ObjectTablesHandle::default();
        published_objects.set_reload_enabled(false);
        objects_tx.send(published_objects).unwrap();
        events
            .send(FromBevy {
                session: 3,
                payload: BevyLifecycleMsg::Started,
            })
            .unwrap();
        let mut session = BackendSession {
            rule_trace: RuleTraceHandle::default(),
            id: 3,
            candidate: None,
            save_dir: None,
            worker: Some(thread::spawn(|| {})),
            to_bevy: Some(unbounded().0),
            from_bevy: Some(incoming),
            bridge: Some(ClientBridge::with_semantics(3, SemanticRegistry::new())),
            mod_ui: ModUiSession::Inactive,
            tables: Default::default(),
            pending: Some(tables_rx),
            pending_objects: Some(objects_rx),
            accepting_input: false,
            objects: Default::default(),
            candidate_objects: None,
        };
        assert!(matches!(session.poll(), Some(BevyLifecycleMsg::Started)));
        assert!(session.input().is_some());
        assert!(
            !session.objects.reload_enabled(),
            "必须复用后台回传的真实对象表句柄，不能伪造默认句柄"
        );
        assert!(
            matches!(session.mod_ui, ModUiSession::Inactive),
            "编译生存不暴露旧 mod UI"
        );
        session.shutdown_blocking();
    }

    #[test]
    fn started_without_published_tables_reports_error_and_stops_backend() {
        let (events, incoming) = unbounded();
        let worker_events = events.clone();
        let (ctrl_tx, ctrl_rx) = unbounded();
        let (shutdown_seen_tx, shutdown_seen_rx) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            if matches!(
                ctrl_rx.recv_timeout(std::time::Duration::from_secs(5)),
                Ok(BevyControlMsg::Shutdown)
            ) {
                let _ = shutdown_seen_tx.send(());
                let _ = worker_events.send(FromBevy {
                    session: 9,
                    payload: BevyLifecycleMsg::Stopped(0),
                });
            }
        });
        let (tables_tx, tables_rx) = bounded(1);
        let (objects_tx, objects_rx) = bounded(1);
        events
            .send(FromBevy {
                session: 9,
                payload: BevyLifecycleMsg::Started,
            })
            .unwrap();
        let mut session = BackendSession {
            rule_trace: RuleTraceHandle::default(),
            id: 9,
            candidate: None,
            save_dir: None,
            worker: Some(worker),
            to_bevy: Some(ctrl_tx),
            from_bevy: Some(incoming),
            bridge: Some(ClientBridge::with_semantics(9, SemanticRegistry::new())),
            mod_ui: ModUiSession::Inactive,
            tables: Default::default(),
            pending: Some(tables_rx),
            pending_objects: Some(objects_rx),
            accepting_input: false,
            objects: Default::default(),
            candidate_objects: None,
        };
        let event = session.poll();
        assert!(
            matches!(
                &event,
                Some(BevyLifecycleMsg::Error { code, message })
                    if code == "compiled_survival.session_tables" && message.contains("动作表")
            ),
            "缺表必须显式报错：{event:?}"
        );
        assert!(
            shutdown_seen_rx
                .recv_timeout(std::time::Duration::from_secs(1))
                .is_ok(),
            "缺表后必须请求后台停止"
        );
        assert!(matches!(session.poll(), Some(BevyLifecycleMsg::Stopped(0))));
        assert!(!session.is_running());
        drop((tables_tx, objects_tx));
    }
}
