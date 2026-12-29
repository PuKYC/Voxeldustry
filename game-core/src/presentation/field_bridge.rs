//! 通用批量字段桥：把观察者授权投影与表现字段采样接到表现端。
//!
//! 本模块只做数据编排，不含玩法分支：
//! - 只接受观察者的 [`PublicFieldCatalog`] 构造授权短目录，绝不从冻结全目录
//!   或完整视图补入私有别名；
//! - 持有 [`ProjectedState`] 与 [`FieldSampler`]，按观察者、会话、可见性代次
//!   过滤并重置历史；
//! - 目录内容/版本变化时重建授权短目录并切断旧历史；目录构造或投影采集异常
//!   时失败关闭，清空历史与授权目录；
//! - 渲染采样在无固定步时也会先同步撤权/断线/代次变化，直接给出已解析值，
//!   不提供任何写回模拟或二次插值入口。

use game_engine::identity::StableEntityId;
use game_engine::presentation::field_samples::{
    ExpiredField, FieldCatalog, FieldCatalogError, FieldCatalogVersion, FieldSampleConfig,
    FieldSampleError, FieldSampler, FieldShortId, SampledField, DEFAULT_HISTORY_CAPACITY,
};
use game_engine::projection::{
    ApplyError, CatalogVersion, ObserverFrame, ObserverId, ProjectedState, PublicFieldCatalog,
    SessionId,
};

/// 通用批量字段桥的错误；任何失败都会保持历史/目录失败关闭。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FieldBridgeError {
    /// 授权公共目录非法；旧历史与旧授权短目录已清空。
    Catalog(FieldCatalogError),
    /// 采样配置或投影采集/采样失败；采集失败时旧历史已清空。
    Sample(FieldSampleError),
    /// 投影帧应用失败；旧历史已清空。
    Apply(ApplyError),
    /// 外部投影状态的观察者与桥绑定的观察者不一致。
    ObserverMismatch {
        /// 桥绑定的观察者。
        expected: ObserverId,
        /// 传入状态的观察者。
        actual: ObserverId,
    },
}

impl From<FieldCatalogError> for FieldBridgeError {
    fn from(error: FieldCatalogError) -> Self {
        Self::Catalog(error)
    }
}

impl From<FieldSampleError> for FieldBridgeError {
    fn from(error: FieldSampleError) -> Self {
        Self::Sample(error)
    }
}

impl From<ApplyError> for FieldBridgeError {
    fn from(error: ApplyError) -> Self {
        Self::Apply(error)
    }
}

impl std::fmt::Display for FieldBridgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Catalog(error) => write!(f, "授权表现目录错误：{error}"),
            Self::Sample(error) => write!(f, "表现字段采样错误：{error}"),
            Self::Apply(error) => write!(f, "应用投影帧失败：{error}"),
            Self::ObserverMismatch { expected, actual } => write!(
                f,
                "投影状态观察者 {actual} 与字段桥观察者 {expected} 不一致"
            ),
        }
    }
}

impl std::error::Error for FieldBridgeError {}

/// 一次渲染时刻的批量字段结果；值已由 Rust 采样/插值完成。
#[derive(Clone, Debug, PartialEq)]
pub struct FieldBatch {
    /// 结果所属观察者。
    pub observer: ObserverId,
    /// 当前投影会话；断线后为 `None` 且结果为空。
    pub session: Option<SessionId>,
    /// 采样使用的授权短目录版本。
    pub catalog_version: FieldCatalogVersion,
    /// 对应的逐连接公共目录版本；失败关闭/未加载时为 `None`。
    pub public_catalog_version: Option<CatalogVersion>,
    /// 请求的渲染固定步坐标。
    pub render_tick: f64,
    /// 有效字段值（按实体 ID、短字段 ID 排序）。
    pub samples: Vec<SampledField>,
    /// 当前保留但已过期的字段（不会伪造值）。
    pub expired: Vec<ExpiredField>,
}

/// 观察者/会话/授权目录绑定的通用批量字段桥。
#[derive(Clone, Debug, PartialEq)]
pub struct FieldBatchBridge {
    observer: ObserverId,
    state: ProjectedState,
    sampler: FieldSampler,
    public_catalog_version: Option<CatalogVersion>,
    catalog_session: Option<SessionId>,
}

impl FieldBatchBridge {
    /// 用默认采样配置为观察者创建桥，并加载其授权公共目录。
    pub fn new(
        observer: ObserverId,
        public: &PublicFieldCatalog,
    ) -> Result<Self, FieldBridgeError> {
        Self::with_config(observer, public, FieldSampleConfig::default())
    }

    /// 用显式采样配置为观察者创建桥，并加载其授权公共目录。
    pub fn with_config(
        observer: ObserverId,
        public: &PublicFieldCatalog,
        config: FieldSampleConfig,
    ) -> Result<Self, FieldBridgeError> {
        let catalog = FieldCatalog::from_public_catalog(public)?;
        let sampler = FieldSampler::with_config(catalog, config)?;
        Ok(Self {
            observer,
            state: ProjectedState::new(observer),
            sampler,
            public_catalog_version: Some(public.version),
            catalog_session: None,
        })
    }

    /// 桥绑定的观察者。
    #[must_use]
    pub const fn observer(&self) -> ObserverId {
        self.observer
    }

    /// 当前观察者投影状态（只读）。
    #[must_use]
    pub const fn state(&self) -> &ProjectedState {
        &self.state
    }

    /// 当前授权短目录；失败关闭时为空目录。
    #[must_use]
    pub const fn catalog(&self) -> &FieldCatalog {
        self.sampler.catalog()
    }

    /// 当前逐连接公共目录版本；失败关闭/断线后为 `None`。
    #[must_use]
    pub const fn public_catalog_version(&self) -> Option<CatalogVersion> {
        self.public_catalog_version
    }

    /// 当前采样器（只读，用于诊断/测试）。
    #[must_use]
    pub const fn sampler(&self) -> &FieldSampler {
        &self.sampler
    }

    /// 授权短目录版本。
    #[must_use]
    pub const fn catalog_version(&self) -> FieldCatalogVersion {
        self.sampler.catalog_version()
    }

    /// 当前跟踪实体数。
    #[must_use]
    pub fn tracked_entity_count(&self) -> usize {
        self.sampler.tracked_entity_count()
    }

    /// 某实体字段保留的历史样本数。
    #[must_use]
    pub fn history_len(&self, entity: StableEntityId, field: FieldShortId) -> usize {
        self.sampler.history_len(entity, field)
    }

    /// 建立/切换会话。
    ///
    /// 首次从尚未握手状态建立会话时保留构造时加载的授权目录（便于启动流程）；
    /// 已存在会话或目录已绑定旧会话时立即清空历史与旧授权目录，等待新手握目录。
    pub fn establish_session(&mut self, session: SessionId) {
        let previous_session = self.state.session();
        let had_bound_catalog = self.catalog_session.is_some();
        self.state.establish_session(session);
        self.sampler.reset();
        if previous_session.is_some() || had_bound_catalog {
            self.clear_catalog_and_history();
        } else {
            self.catalog_session = Some(session);
        }
        self.rebind_sampler_to_state();
    }

    /// 断线：立即清空投影、历史与授权目录。
    pub fn disconnect(&mut self) {
        self.state.disconnect();
        self.clear_catalog_and_history();
        self.rebind_sampler_to_state();
    }

    /// 应用一帧观察者投影；失败时清空历史（状态本身保持事务性不变）。
    pub fn apply_frame(&mut self, frame: &ObserverFrame) -> Result<(), FieldBridgeError> {
        if let Err(error) = self.state.apply_frame(frame) {
            self.sampler.reset();
            self.rebind_sampler_to_state();
            return Err(error.into());
        }
        Ok(())
    }

    /// 用外部投影状态整体替换当前状态；观察者不一致时失败关闭。
    pub fn replace_state(&mut self, state: ProjectedState) -> Result<(), FieldBridgeError> {
        if state.observer() != self.observer {
            self.sampler.reset();
            return Err(FieldBridgeError::ObserverMismatch {
                expected: self.observer,
                actual: state.observer(),
            });
        }
        let previous_session = self.state.session();
        let next_session = state.session();
        self.state = state;
        self.sampler.reset();
        if previous_session.is_some() && previous_session != next_session {
            self.clear_catalog_and_history();
        }
        self.rebind_sampler_to_state();
        Ok(())
    }

    /// 用同一观察者/会话的新状态快照刷新桥，保留仍有效的采样历史。
    ///
    /// 观察者不一致时失败关闭；会话变化沿用 [`Self::replace_state`] 的整段重置
    /// 语义；同一会话只更新状态并按新撤权/代次清理，不重复追加 tick 样本。
    pub fn update_state(&mut self, state: ProjectedState) -> Result<bool, FieldBridgeError> {
        if state.observer() != self.observer {
            self.sampler.reset();
            self.rebind_sampler_to_state();
            return Err(FieldBridgeError::ObserverMismatch {
                expected: self.observer,
                actual: state.observer(),
            });
        }
        if state.session() != self.state.session() {
            self.replace_state(state)?;
            return Ok(true);
        }
        if state == self.state {
            return Ok(false);
        }
        self.state = state;
        if let Err(error) = self.sampler.reconcile(&self.state) {
            self.sampler.reset();
            self.rebind_sampler_to_state();
            return Err(error.into());
        }
        Ok(true)
    }

    /// 应用新的授权公共目录。
    ///
    /// 返回 `Ok(true)` 表示目录内容或版本变化并已重建短 ID/清空旧历史。目录非法
    /// 时失败关闭：清空历史并把当前授权目录置空，绝不保留可能已撤权的别名。
    pub fn apply_public_catalog(
        &mut self,
        public: &PublicFieldCatalog,
    ) -> Result<bool, FieldBridgeError> {
        let next = match FieldCatalog::from_public_catalog(public) {
            Ok(next) => next,
            Err(error) => {
                self.clear_catalog_and_history();
                return Err(error.into());
            }
        };
        let changed =
            self.public_catalog_version != Some(public.version) || next != *self.sampler.catalog();
        if changed {
            self.sampler.replace_catalog(next);
            self.public_catalog_version = Some(public.version);
        }
        self.catalog_session = self.state.session();
        Ok(changed)
    }

    /// 一个固定步结束后批量采集当前授权投影。
    pub fn sample_tick(&mut self, tick: u64) -> Result<(), FieldBridgeError> {
        self.sampler.sample_tick(&self.state, tick)?;
        Ok(())
    }

    /// 只按当前投影同步撤权/代次/断线清理，不追加新的固定步样本。
    pub fn reconcile(&mut self) -> Result<(), FieldBridgeError> {
        self.sampler.reconcile(&self.state)?;
        Ok(())
    }

    /// 在渲染时刻批量采样；即使本帧没有固定步也先同步撤权/断线/代次变化。
    ///
    /// 返回值中的字段值已按目录采样方式解析完成，调用方/Godot 不得再次插值，
    /// 也没有任何写回权威状态的入口。
    pub fn sample_at(&mut self, render_tick: f64) -> Result<FieldBatch, FieldBridgeError> {
        let batch = self.sampler.sample_at_state(&self.state, render_tick)?;
        Ok(FieldBatch {
            observer: self.state.observer(),
            session: self.state.session(),
            catalog_version: batch.catalog_version,
            public_catalog_version: self.public_catalog_version,
            render_tick: batch.render_tick,
            samples: batch.samples,
            expired: batch.expired,
        })
    }

    fn clear_catalog_and_history(&mut self) {
        self.sampler.replace_catalog(FieldCatalog::empty());
        self.public_catalog_version = None;
        self.catalog_session = None;
        self.sampler.reset();
    }

    fn rebind_sampler_to_state(&mut self) {
        // 状态已清空/无实体；同步观察者与会话绑定且不会产生新样本。
        let _ = self.sampler.reconcile(&self.state);
    }
}

/// 默认导出常量透传，方便桥调用方固定默认历史容量。
pub const DEFAULT_BRIDGE_HISTORY_CAPACITY: usize = DEFAULT_HISTORY_CAPACITY;
