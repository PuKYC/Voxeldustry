//! 本地后台线程的唯一所有者。节点借用桥接数据，接收事件后发信号。
use crossbeam_channel::{bounded, unbounded, Receiver, Sender};
use game_core::bevy_backend::{
    run_bevy_backend, BevyBackendConfig, BevyControlMsg, BevyLifecycleMsg, CompiledSurvivalLaunch,
    FromBevy,
};
use game_core::presentation::semantics::SemanticRegistry;
use game_core::spec::{ClientBridge, SessionTables};
use game_core::static_data::ObjectTablesHandle;
use std::thread::{self, JoinHandle};

#[derive(Default)]
pub(super) struct BackendSession {
    candidate: Option<Box<BackendSession>>,
    tables: SessionTables,
    pending: Option<Receiver<SessionTables>>,
    /// 编译生存把真实对象表句柄单独回传；不能伪造默认句柄冒充已发布。
    pending_objects: Option<Receiver<ObjectTablesHandle>>,
    save_reply: Option<Receiver<Result<Vec<u8>, String>>>,
    accepting_input: bool,
    pub(super) objects: ObjectTablesHandle,
    candidate_objects: Option<ObjectTablesHandle>,
    /// 当前活动会话票号（也用于过滤旧线程残留消息）。
    id: u64,
    /// 最近一次发出的会话票号。候选失败或被替换时也不回退，
    /// 防止新会话复用旧票号而接纳旧输入。
    last_issued_id: u64,

    /// Godot -> Bevy 控制通道。
    to_bevy: Option<Sender<BevyControlMsg>>,

    /// Bevy -> Godot 生命周期通道。
    from_bevy: Option<Receiver<FromBevy>>,

    /// Bevy 后台线程。
    worker: Option<JoinHandle<()>>,

    /// 输入 / 表现通道（与后台线程共享同一组 `Arc` 句柄）。
    bridge: Option<ClientBridge>,
}

impl BackendSession {
    pub(super) fn tables(&self) -> &SessionTables {
        &self.tables
    }

    /// 仅当票号对应当前活动会话且已可接收输入时返回通道；
    /// 无效票号、旧会话票号和候选启动阶段一律拒绝。
    pub(super) fn input(&self, session: u64) -> Option<(&ClientBridge, &SessionTables)> {
        (session != 0 && session == self.id && self.accepting_input)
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

    pub(super) fn issue_session_id(&mut self) -> u64 {
        let last = self.last_issued_id.max(self.id);
        assert!(last < i64::MAX as u64, "Godot 会话票号已耗尽");
        let next = last + 1;
        self.last_issued_id = next;
        next
    }

    /// 候选会话只有启动成功后才能替换当前会话。
    fn launch_candidate(
        &mut self,
        semantics: SemanticRegistry,
        spawn: impl FnOnce(
            &mut Self,
            Receiver<BevyControlMsg>,
            Sender<FromBevy>,
            ClientBridge,
            Sender<SessionTables>,
        ) -> JoinHandle<()>,
    ) {
        self.candidate.take();
        let session = self.issue_session_id();
        let next = if self.is_running() {
            let mut candidate = Box::<Self>::default();
            candidate.id = session;
            candidate.last_issued_id = session;
            self.candidate.insert(candidate).as_mut()
        } else {
            self.id = session;
            self.last_issued_id = session;
            self
        };
        let (ctrl_tx, ctrl_rx) = unbounded();
        let (life_tx, life_rx) = unbounded();
        let (tables_tx, tables_rx) = bounded(1);
        next.pending = Some(tables_rx);
        next.accepting_input = false;
        next.to_bevy = Some(ctrl_tx);
        next.from_bevy = Some(life_rx);
        let bridge = ClientBridge::with_semantics(next.id, semantics);
        next.bridge = Some(bridge.clone());
        next.worker = Some(spawn(next, ctrl_rx, life_tx, bridge, tables_tx));
    }

    pub(super) fn launch(&mut self, mut config: BevyBackendConfig, semantics: SemanticRegistry) {
        self.launch_candidate(semantics, |next, control, life, bridge, tables| {
            let id = next.id;
            config.session_tables_tx = Some(tables);
            next.pending_objects = None;
            next.candidate_objects = Some(ObjectTablesHandle::default());
            config.object_tables = next.candidate_objects.clone();
            thread::spawn(move || {
                run_bevy_backend(control, life, id, config, bridge);
            })
        });
    }

    pub(super) fn launch_compiled_survival(
        &mut self,
        semantics: SemanticRegistry,
        launch: CompiledSurvivalLaunch,
    ) {
        self.launch_candidate(semantics, |next, control, life, bridge, tables| {
            let id = next.id;
            let (objects_tx, objects_rx) = bounded(1);
            next.candidate_objects = None;
            next.pending_objects = Some(objects_rx);
            thread::spawn(move || {
                let _ = game_core::bevy_backend::run_bevy_backend_compiled_survival_with_tables_for_launch(
                    control, life, id, bridge, tables, objects_tx, launch,
                );
            })
        });
    }

    /// 仅取一条，先更新资源状态，再由节点发信号。
    /// 返回 `(会话票号, 消息)`；候选失败时仍携带候选票号，当前活动会话不变。
    pub(super) fn poll(&mut self) -> Option<(u64, BevyLifecycleMsg)> {
        if let Some(candidate) = &mut self.candidate {
            if let Some((session, event)) = candidate.poll_one() {
                match &event {
                    BevyLifecycleMsg::Started => {
                        let mut ready = self.candidate.take().unwrap();
                        ready.last_issued_id = self.last_issued_id.max(ready.last_issued_id);
                        *self = *ready;
                    }
                    BevyLifecycleMsg::Error { .. } | BevyLifecycleMsg::Stopped(_) => {
                        self.candidate.take();
                    }
                    _ => {}
                }
                return Some((session, event));
            }
        }
        self.poll_one()
    }

    fn poll_one(&mut self) -> Option<(u64, BevyLifecycleMsg)> {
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
                    return Some((
                        self.id,
                        BevyLifecycleMsg::Error {
                            code: "compiled_survival.session_tables".into(),
                            message: format!("编译生存启动未发布{missing}，已停止后台"),
                        },
                    ));
                }
                self.tables = tables.expect("checked above");
                self.objects = objects.expect("checked above");
                self.accepting_input = self.to_bevy.is_some();
            }
            BevyLifecycleMsg::Error { .. } => self.deactivate(),
            BevyLifecycleMsg::Stopped(_) => self.finish(),
            _ => {}
        }
        Some((self.id, msg.payload))
    }

    pub(super) fn request_save(&mut self) -> bool {
        if !self.accepting_input || self.save_reply.is_some() || self.candidate.is_some() {
            return false;
        }
        let (tx, rx) = bounded(1);
        if self
            .to_bevy
            .as_ref()
            .is_none_or(|control| control.send(BevyControlMsg::CaptureSave(tx)).is_err())
        {
            return false;
        }
        self.save_reply = Some(rx);
        true
    }

    pub(super) fn take_save(&mut self) -> Option<Result<Vec<u8>, String>> {
        let Some(rx) = &self.save_reply else {
            return Some(Err("没有待完成的存档请求或会话已切换".into()));
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(crossbeam_channel::TryRecvError::Empty) => return None,
            Err(crossbeam_channel::TryRecvError::Disconnected) => Err("存档后端已停止".into()),
        };
        self.save_reply = None;
        Some(result)
    }

    pub(super) fn send_control(&self, msg: BevyControlMsg) {
        if let Some(tx) = &self.to_bevy {
            let _ = tx.send(msg);
        }
    }

    fn deactivate(&mut self) {
        self.pending = None;
        self.pending_objects = None;
        self.save_reply = None;
        self.candidate_objects = None;
        self.accepting_input = false;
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
        current.last_issued_id = 8;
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
            Some((8, BevyLifecycleMsg::Error { .. }))
        ));
        assert!(current.candidate.is_none());
        assert!(current.input(7).is_some());
        assert!(current.input(8).is_none());
        assert_eq!(current.id(), 7);
        current.request_shutdown();
        assert!(current.input(7).is_none());
        assert_eq!(current.id(), 7);
    }

    #[test]
    fn failed_or_replaced_candidates_never_reuse_tickets() {
        let mut current = BackendSession::default();
        current.id = 7;
        current.last_issued_id = 7;
        current.accepting_input = true;
        current.bridge = Some(ClientBridge::with_semantics(7, SemanticRegistry::new()));
        current.worker = Some(thread::spawn(|| {}));

        let mut failed_id = 0;
        current.launch_candidate(
            SemanticRegistry::new(),
            |next, _control, life, _bridge, _tables| {
                failed_id = next.id;
                life.send(FromBevy {
                    session: next.id,
                    payload: BevyLifecycleMsg::Error {
                        code: "compiled_survival.packages".into(),
                        message: "bad package".into(),
                    },
                })
                .unwrap();
                thread::spawn(|| {})
            },
        );
        assert!(matches!(
            current.poll(),
            Some((8, BevyLifecycleMsg::Error { .. }))
        ));
        assert_eq!(failed_id, 8);
        assert_eq!(current.id(), 7);
        assert!(current.input(7).is_some());

        let mut started_id = 0;
        current.launch_candidate(
            SemanticRegistry::new(),
            |next, _control, life, _bridge, tables| {
                started_id = next.id;
                next.candidate_objects = Some(ObjectTablesHandle::default());
                tables.send(SessionTables::default()).unwrap();
                life.send(FromBevy {
                    session: next.id,
                    payload: BevyLifecycleMsg::Started,
                })
                .unwrap();
                thread::spawn(|| {})
            },
        );
        assert!(matches!(
            current.poll(),
            Some((9, BevyLifecycleMsg::Started))
        ));
        assert_eq!(started_id, 9);
        assert_ne!(started_id, failed_id);
        assert_eq!(current.id(), 9);
        assert!(current.input(9).is_some());
        assert!(current.input(8).is_none());
        assert!(current.input(7).is_none());

        let mut next_id = 0;
        current.launch_candidate(
            SemanticRegistry::new(),
            |next, _control, _life, _bridge, _tables| {
                next_id = next.id;
                thread::spawn(|| {})
            },
        );
        assert_eq!(next_id, 10);
        current.request_shutdown();
    }

    #[test]
    fn input_requires_the_current_nonzero_ticket() {
        let mut session = BackendSession::default();
        session.id = 7;
        session.accepting_input = true;
        session.bridge = Some(ClientBridge::with_semantics(7, SemanticRegistry::new()));
        assert!(session.input(7).is_some());
        assert!(session.input(0).is_none());
        assert!(session.input(6).is_none());
        assert!(session.input(8).is_none());
        session.accepting_input = false;
        assert!(session.input(7).is_none());
        session.accepting_input = true;
        session.id = 0;
        assert!(session.input(0).is_none());
    }

    #[test]
    fn save_request_is_single_use_and_bound_to_the_active_session() {
        let (control, requests) = unbounded();
        let mut session = BackendSession::default();
        session.to_bevy = Some(control);
        assert!(!session.request_save());
        session.accepting_input = true;
        assert!(session.request_save());
        assert!(!session.request_save());
        let BevyControlMsg::CaptureSave(reply) = requests.try_recv().unwrap() else {
            panic!("expected a snapshot request");
        };
        assert!(session.take_save().is_none());
        reply.send(Ok(vec![1, 2])).unwrap();
        assert_eq!(session.take_save(), Some(Ok(vec![1, 2])));
        assert!(matches!(session.take_save(), Some(Err(_))));

        assert!(session.request_save());
        let BevyControlMsg::CaptureSave(late) = requests.try_recv().unwrap() else {
            panic!("expected a second snapshot request");
        };
        session.deactivate();
        assert!(late.try_send(Ok(vec![3])).is_err());
        assert!(matches!(session.take_save(), Some(Err(_))));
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
            id: 7,
            last_issued_id: 7,
            candidate: None,
            save_reply: None,
            worker: Some(worker),
            to_bevy: Some(tx),
            from_bevy: Some(incoming),
            bridge: None,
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
        assert!(matches!(
            session.poll(),
            Some((7, BevyLifecycleMsg::Stopped(0)))
        ));
        assert!(session.poll().is_none());
    }

    #[test]
    fn only_current_stop_joins_and_preserves_final_snapshot() {
        let (events, incoming) = unbounded();
        let mut session = BackendSession {
            id: 1,
            last_issued_id: 1,
            candidate: None,
            save_reply: None,
            worker: Some(thread::spawn(|| {})),
            from_bevy: Some(incoming),
            bridge: Some(ClientBridge::with_semantics(1, SemanticRegistry::new())),
            to_bevy: None,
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
        assert!(matches!(
            session.poll(),
            Some((1, BevyLifecycleMsg::Stopped(1)))
        ));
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
            id: 3,
            last_issued_id: 3,
            candidate: None,
            save_reply: None,
            worker: Some(thread::spawn(|| {})),
            to_bevy: Some(unbounded().0),
            from_bevy: Some(incoming),
            bridge: Some(ClientBridge::with_semantics(3, SemanticRegistry::new())),
            tables: Default::default(),
            pending: Some(tables_rx),
            pending_objects: Some(objects_rx),
            accepting_input: false,
            objects: Default::default(),
            candidate_objects: None,
        };
        assert!(matches!(
            session.poll(),
            Some((3, BevyLifecycleMsg::Started))
        ));
        assert!(session.input(3).is_some());
        assert!(
            !session.objects.reload_enabled(),
            "必须复用后台回传的真实对象表句柄，不能伪造默认句柄"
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
            id: 9,
            last_issued_id: 9,
            candidate: None,
            save_reply: None,
            worker: Some(worker),
            to_bevy: Some(ctrl_tx),
            from_bevy: Some(incoming),
            bridge: Some(ClientBridge::with_semantics(9, SemanticRegistry::new())),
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
                Some((9, BevyLifecycleMsg::Error { code, message }))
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
        assert!(matches!(
            session.poll(),
            Some((9, BevyLifecycleMsg::Stopped(0)))
        ));
        assert!(!session.is_running());
        drop((tables_tx, objects_tx));
    }
}
