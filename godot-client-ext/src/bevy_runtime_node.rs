//! 管理后台 Bevy App 的 Godot 节点。
//!
//! **边界铁律**：本文件只做两件事 ——
//!
//! 1. 把 Godot 的 `Variant` 搬成 `game_core` 的纯数据类型（转发给
//!    [`crate::presentation_bridge`]）；
//! 2. 把 `game_core` 的纯数据搬成 `Variant`。
//!
//! 这里**没有**任何业务判断：动作名查表、能力过滤、可见性、插值全部在 `game-core`。
//!
//! 线程约束（godot-rust 硬规则）：`Gd<T>` 是 `!Send + !Sync`，所有节点方法
//! 只能在 Godot 主线程调用；后台 Bevy 线程只碰 [`game_core::spec::ClientBridge`] 里的纯数据通道。

use godot::builtin::{
    Array, PackedByteArray, PackedFloat32Array, PackedInt64Array, PackedStringArray, VarDictionary,
};
#[cfg(debug_assertions)]
use godot::classes::FileAccess;
use godot::prelude::*;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use game_core::bevy_backend::*;
use game_core::presentation::semantics::SemanticRegistry;
use game_core::rules::{RuleTraceConfig, RuleTraceHandle, TraceFilter, TracePhase, TraceSubject};
#[cfg(debug_assertions)]
use game_core::static_data::ReloadObjectTables;
use game_core::voxel::terrain::{
    nearest_block_distance_m, TerrainConfig, TerrainMode, VoxelLodRuntime,
};
use game_core::voxel::VoxelLodConfig;

use crate::presentation_bridge;

mod session;
use session::BackendSession;

/// 管理后台 Bevy App 的 Godot 节点。
#[derive(GodotClass)]
#[class(base=Node)]
pub struct BevyAppManager {
    base: Base<Node>,

    session: BackendSession,

    /// 运行时语义注册表：`init` 就创建，跨会话保留，mod 可随时注册。
    semantics: SemanticRegistry,

    /// Godot 侧采集序号（诊断 + 丢帧统计）。
    input_seq: u64,

    /// 最近一帧的插值时刻 T_t / 步长（`render_alpha` 用）。
    last_tick_clock_ms: u64,
    last_timestep_ms: f32,

    /// 体素 LOD 运行期句柄：Godot 主线程写，后台 Bevy 线程经 VoxelLodHandle 读。
    voxel_lod: Arc<Mutex<VoxelLodRuntime>>,

    /// 内存软上限运行期句柄（百分比）：Godot 主线程写，驻留系统读。
    ///
    /// 外层 None = 不覆盖（沿用配置）；Some(None) = 关闭上限；
    /// Some(Some(p)) = 覆盖为 p%。测试用它制造 / 解除内存压力。
    memory_soft_limit: MemoryLimitHandle,
}

#[godot_api]
impl INode for BevyAppManager {
    fn init(base: Base<Node>) -> Self {
        Self {
            base,
            session: BackendSession::default(),
            semantics: SemanticRegistry::new(),
            input_seq: 0,
            last_tick_clock_ms: 0,
            last_timestep_ms: 0.0,
            voxel_lod: Arc::new(Mutex::new(VoxelLodRuntime::default())),
            memory_soft_limit: Arc::new(Mutex::new(None)),
        }
    }

    fn ready(&mut self) {
        // 如果需要场景加载后自动启动，可在此处调用 self.start_bevy();
    }

    fn process(&mut self, _delta: f64) {
        // 信号回调若启动了新会话，新通道留到下一帧再读。
        let current = self.session.id();
        while self.session.id() == current {
            let Some(payload) = self.session.poll() else {
                break;
            };
            match payload {
                BevyLifecycleMsg::Started => {
                    self.input_seq = 0;
                    self.emit_started();
                }
                BevyLifecycleMsg::Paused => self.emit_paused(),
                BevyLifecycleMsg::Resumed => self.emit_resumed(),
                BevyLifecycleMsg::Error { code, message } => {
                    self.emit_error(code, message);
                }
                BevyLifecycleMsg::Custom(message) => self.emit_custom(message),
                BevyLifecycleMsg::Stopped(exit_code) => {
                    self.emit_stopped(exit_code);
                }
            }
        }
    }

    fn exit_tree(&mut self) {
        self.session.shutdown_blocking();
    }
}

#[godot_api]
impl BevyAppManager {
    #[signal]
    fn bev_started();

    #[signal]
    fn bev_paused();

    #[signal]
    fn bev_resumed();

    #[signal]
    fn bev_stopped(exit_code: i64);

    /// 装配失败 / 后台 panic：`code` 是稳定错误码，`message` 是中文说明。
    #[signal]
    fn bev_error(code: GString, message: GString);

    #[signal]
    fn bev_custom(message: GString);

    // ───────────────────────── 生命周期 ─────────────────────────

    #[func]
    fn start_bevy(&mut self) {
        self.start_bevy_with_config(60.0, 60.0, true);
    }

    #[func]
    fn start_bevy_with_rate(&mut self, fixed_hz: f64, runner_hz: f64) {
        self.start_bevy_with_config(fixed_hz, runner_hz, true);
    }

    /// `enable_demo = false` 时不挂 `game-core::dev::demo`（生产环境应为 `false`）。
    #[func]
    fn start_bevy_with_config(&mut self, fixed_hz: f64, runner_hz: f64, enable_demo: bool) {
        self.start_backend(BevyBackendConfig {
            fixed_hz,
            runner_hz,
            enable_demo,
            ..BevyBackendConfig::default()
        });
    }

    /// 新建编译生存世界：离线权威、固定 60 Hz、单地形流式加载。
    ///
    /// 默认种子为 `0x00C0FFEE`，`packages` 为空表示不加载外部内容包；
    /// 不读取已扫描 mod 包、参数覆盖、旧规则选项或存档目录，也不复用旧 mod UI；
    /// 仍复用节点的生命周期信号、会话隔离与暂停 / 停止 / 自定义控制通道。
    /// 负种子直接拒绝并通过 `bev_error` 报告；内容包由候选后端按 API4 严格校验，
    /// 失败不会替换当前会话。
    #[func]
    fn start_bevy_compiled_survival_with_options(
        &mut self,
        packages: PackedStringArray,
        world_seed: i64,
    ) {
        let Ok(seed) = u64::try_from(world_seed) else {
            self.emit_error(
                "compiled_survival.world_params".into(),
                "世界种子必须是非负整数".to_string(),
            );
            return;
        };
        let content_packages: Vec<PathBuf> = presentation_bridge::packed_strings_to_vec(&packages)
            .into_iter()
            .map(PathBuf::from)
            .collect();
        self.session.launch_compiled_survival(
            self.semantics.clone(),
            CompiledSurvivalLaunch::New(CompiledWorldOptions {
                content_packages,
                seed,
            }),
        );
    }

    /// 恢复由 Godot 读取的快照；冻结定义与参数全部来自存档，不读取当前内容包。
    #[func]
    fn restore_bevy_compiled_survival(&mut self, data: PackedByteArray) {
        self.session.launch_compiled_survival(
            self.semantics.clone(),
            CompiledSurvivalLaunch::Restore(data.as_slice().to_vec()),
        );
    }

    /// 每个会话最多一个未取走的快照，后台在帧间处理。
    #[func]
    fn request_save_bytes(&mut self) -> bool {
        self.session.request_save()
    }

    /// 空字典表示尚未完成；完成时返回 data 或 error。
    #[func]
    fn take_save_bytes(&mut self) -> VarDictionary {
        let mut out = VarDictionary::new();
        match self.session.take_save() {
            Some(Ok(bytes)) => out.set("data", &PackedByteArray::from(bytes.as_slice())),
            Some(Err(error)) => out.set("error", error.as_str()),
            None => {}
        }
        out
    }

    /// 启动性能测试场景：生成 `entity_count` 个每 tick 移动的实体（取代 demo）。
    ///
    /// 用于量化「模拟 → 收集 → 编码 → 发布」各段耗时；Godot 侧可配合
    /// `parse_packed_frame_header()` 读 `command_count` 与 `render_clock_ms`。
    #[func]
    fn start_bevy_perf_test(&mut self, fixed_hz: f64, runner_hz: f64, entity_count: i64) {
        let count = usize::try_from(entity_count).unwrap_or(1).max(1);
        self.start_backend(BevyBackendConfig {
            fixed_hz,
            runner_hz,
            enable_demo: false,
            perf_entity_count: Some(count),
            ..BevyBackendConfig::default()
        });
    }

    /// 启动体素地形 demo：挂 `TerrainConfig::default()`（radius 2 / max_lod 1）。
    ///
    /// 地形在 Startup 生成一次，产出带 `VoxChunkRaw` 的 mesh 块实体；
    /// 贪婪 meshing 在 Godot 侧调 gdext `mesh_voxel_halo` 现算，再由 VoxelMeshNode 渲染。
    /// 同时挂体素观察者（`dev::voxel_viewer`）：一个落在地表上的玩家 + 相机，
    /// 让 break_block / place_block 有射线来源；输入源 ID = 4，Godot 侧
    /// `voxel_demo.tscn` 的 `BevyClient.source_id` 必须与它一致。
    ///
    /// 默认 radius 2 / max_lod 1（144 子块）：release ≈ 2–4 s，**debug ≈ 30 s**
    /// （生成是 debug 下的瓶颈）。只想快速看一眼可以用
    /// `start_bevy_voxel_perf(fixed_hz, runner_hz, 0, 0)`（36 子块，≈ 5 s）。
    #[func]
    fn start_bevy_voxel_demo(&mut self, fixed_hz: f64, runner_hz: f64) {
        self.start_backend(BevyBackendConfig {
            fixed_hz,
            runner_hz,
            enable_demo: false,
            terrain: Some(TerrainConfig::default()),
            voxel_viewer: true,
            ..BevyBackendConfig::default()
        });
    }

    /// 流式体素演示仅使用内存。
    #[func]
    fn start_bevy_streaming(&mut self, fixed_hz: f64, runner_hz: f64) {
        self.start_backend(BevyBackendConfig {
            fixed_hz,
            runner_hz,
            enable_demo: false,
            terrain: Some(TerrainConfig::default()),
            voxel_viewer: true,
            terrain_mode: TerrainMode::Streaming,
            ..BevyBackendConfig::default()
        });
    }

    /// 启动体素性能场景：给定半径 / max_lod 的地形 + 每 tick 移动的观察者。
    ///
    /// `radius_blocks` 是 x/z 上围绕世界原点的基础子块半径（1 块 = 32 体素 ≈ 14.4 m），
    /// `max_lod` 取 0..=3（越界会被夹住）。debug 构建下大半径生成很慢，建议 release 跑；
    /// LOD 合并要半径 ≥ 5 才会越过第一档 32 m 阈值。
    #[func]
    fn start_bevy_voxel_perf(
        &mut self,
        fixed_hz: f64,
        runner_hz: f64,
        radius_blocks: i64,
        max_lod: i64,
    ) {
        let radius_blocks = i32::try_from(radius_blocks).unwrap_or(2).clamp(0, 64);
        let max_lod = u8::try_from(max_lod).unwrap_or(1).min(3);
        let terrain = TerrainConfig {
            radius_blocks,
            max_lod,
            ..TerrainConfig::default()
        };
        self.start_backend(BevyBackendConfig {
            fixed_hz,
            runner_hz,
            enable_demo: false,
            terrain: Some(terrain),
            terrain_perf: true,
            ..BevyBackendConfig::default()
        });
    }

    /// 启动游戏内容测试场景：静态体素平台（可见 + 碰撞）与带碰撞的玩家。
    ///
    /// Godot 侧对应 `test/gameplay_test.tscn`（`BevyClient.mode = gameplay_test`）。
    #[func]
    fn start_bevy_gameplay_test(&mut self, fixed_hz: f64, runner_hz: f64) {
        self.start_backend(BevyBackendConfig {
            fixed_hz,
            runner_hz,
            enable_demo: false,
            gameplay_test: true,
            ..BevyBackendConfig::default()
        });
    }

    #[func]
    fn request_stop(&mut self) {
        self.session.request_shutdown();
    }

    #[func]
    fn stop_bevy(&mut self) {
        self.session.shutdown_blocking();
    }

    #[func]
    fn pause_bevy(&self) {
        self.session.send_control(BevyControlMsg::Pause);
    }

    #[func]
    fn resume_bevy(&self) {
        self.session.send_control(BevyControlMsg::Resume);
    }

    #[func]
    fn send_custom_command(&self, command: GString) {
        self.session
            .send_control(BevyControlMsg::Custom(command.to_string()));
    }

    #[func]
    fn is_bevy_running(&self) -> bool {
        self.session.is_running()
    }

    // ───────────────────── 输入通道（Godot → game-core） ─────────────────────

    /// 拉取动作表：`Array[{ name, bit, channel? }]`（按键由 Godot 侧配置）。
    ///
    /// 名字与通道位的唯一真相源是本次装配解析出的会话动作表
    /// （本会话的核心动作 + mod 动作）；
    /// 世界加载完成后要重新拉一次，mod 动作才会进 Godot 的 `InputMap`。
    #[func]
    fn get_action_table(&self) -> Array<VarDictionary> {
        presentation_bridge::action_table_to_variant(self.session.tables())
    }

    /// mod 表现子种类表：`Array[{ sub_kind, mod_id, name, fields: [{ key, name, vis, required_bits }] }]`。
    ///
    /// Godot 侧按 `sub_kind` 查表即可把 CUSTOM 载荷的字段 key 翻译成人可读的名字，
    /// 并按 `vis` 决定是否交给渲染器。表来自装配期发布的全局快照，世界加载完成后
    /// 要重新拉一次（与 `get_action_table` 同一生命周期）。
    #[func]
    fn get_mod_payload_table(&self) -> Array<VarDictionary> {
        presentation_bridge::mod_payload_table_to_variant(self.session.tables())
    }

    /// Local session descriptors: Array[Dictionary] rows { id, descriptor, actions }.
    /// Empty before Started and once stopping; never fall back to removed legacy packages.
    #[func]
    fn get_active_mod_ui(&self) -> Array<VarDictionary> {
        presentation_bridge::active_mod_ui_to_variant(self.session.active_ui())
    }

    /// 输入通道表：`Array[{ key, mask, mode, actions }]`。
    ///
    /// 供 Godot 的 BevyInputContext 把 INPUTCAPS 的位掩码翻译成通道级
    /// present / available；通道定义与掩码的唯一真相源在 game-core。
    #[func]
    fn get_input_channels(&self) -> Array<VarDictionary> {
        presentation_bridge::input_channels_to_variant()
    }

    /// 每帧一次批量提交（避免 N 次跨 FFI）。
    ///
    /// - `held` / `pressed` / `released`：语义动作**名**列表（不是物理键）；
    /// - `move_axis` / `look_delta`：原始 `f32`，量化在 `game-core`；
    /// - `render_clock_ms`：Godot 渲染时钟，供 `game-core` 算插值 alpha。
    ///
    /// 注意：`u64` 不能跨 gdext FFI，所以这里一律用 `i64`。
    #[func]
    // 参数个数是 GDScript 侧契约（`BevyClient.submit_input_frame` 一次批量提交
    // 全部输入）；收成结构体会改变 Godot 绑定签名，故保留为单函数入口。
    #[allow(
        clippy::too_many_arguments,
        reason = "Godot #[func] 绑定签名，参数个数是对 GDScript 的公开契约"
    )]
    fn submit_input_frame(
        &mut self,
        held: PackedStringArray,
        pressed: PackedStringArray,
        released: PackedStringArray,
        move_axis: Vector2,
        look_delta: Vector2,
        render_clock_ms: i64,
        source_id: i64,
    ) {
        let Some((bridge, tables)) = self.session.input() else {
            return;
        };

        self.input_seq = self.input_seq.wrapping_add(1);

        let (frame, unknown) = presentation_bridge::build_raw_input_frame(
            tables,
            &held,
            &pressed,
            &released,
            move_axis,
            look_delta,
            u64::try_from(render_clock_ms).unwrap_or(0),
            self.input_seq,
        );

        if !unknown.is_empty() {
            // 前向兼容：老客户端遇到新动作名只警告，不崩。
            godot_warn!("[BevyAppManager] 未知动作名（已忽略）：{unknown:?}");
        }

        bridge.submit_input_frame(
            presentation_bridge::source_id_from_i64(source_id),
            frame,
            unknown.len(),
        );
    }

    // ───────────────────── 表现通道（game-core → Godot） ─────────────────────

    /// 一次取走最新表现帧。
    ///
    /// 返回空 `Dictionary` 表示**没有新帧**（正常情况，不是错误）。
    #[func]
    fn take_presentation_frame(&mut self) -> VarDictionary {
        let Some(bridge) = self.session.bridge() else {
            return VarDictionary::new();
        };

        match bridge.take_presentation_frame() {
            Some(frame) => {
                self.last_tick_clock_ms = frame.render_clock_ms;
                self.last_timestep_ms = frame.timestep_ms;
                presentation_bridge::frame_to_dictionary(&frame)
            }
            None => VarDictionary::new(),
        }
    }

    // ─────────────── GPF1 二进制打包（SoA 快通道） ───────────────

    /// 一次取走最新表现字段帧（独立通道，不影响现有表现帧 / GPF 通道）。
    ///
    /// 返回 `{ catalog, batch }`，分别由授权短目录与批量采样结果机械转换而来。
    /// 空 `Dictionary` 只表示**没有新帧**；撤权 / 断线等清空帧仍会返回非空字典，
    /// 包含空目录与空批次，调用方必须整批替换而不能将其视为无新帧。
    #[func]
    fn take_field_frame(&mut self) -> VarDictionary {
        let Some(bridge) = self.session.bridge() else {
            return VarDictionary::new();
        };
        let Some(frame) = bridge.take_field_frame() else {
            return VarDictionary::new();
        };
        let batch = game_core::presentation::FieldBatch {
            observer: frame.observer,
            session: frame.session,
            catalog_version: frame.batch.catalog_version,
            public_catalog_version: frame.public_catalog_version,
            render_tick: frame.batch.render_tick,
            samples: frame.batch.samples.clone(),
            expired: frame.batch.expired.clone(),
        };
        let catalog = presentation_bridge::field_catalog_to_dictionary(&frame.catalog);
        let batch = presentation_bridge::field_batch_to_dictionary(&batch);
        let mut out = VarDictionary::new();
        out.set("catalog", &catalog);
        out.set("batch", &batch);
        out
    }

    /// 一次取走最新表现帧的 GPF1 打包字节。
    ///
    /// 与 `take_presentation_frame()` **互斥**：一帧只能走一条通道。
    /// 返回空 `PackedByteArray` 表示没有新帧（正常情况）。
    #[func]
    fn take_packed_presentation_frame(&mut self) -> PackedByteArray {
        let Some(bridge) = self.session.bridge() else {
            return PackedByteArray::new();
        };
        let Some(bytes) = bridge.take_packed_presentation_frame() else {
            return PackedByteArray::new();
        };

        // 顺带更新插值时钟：只读 44 字节定长头，O(1) 无分配。
        if let Ok(header) = game_core::presentation::packed::decode_header(&bytes) {
            self.last_tick_clock_ms = header.render_clock_ms;
            self.last_timestep_ms = header.timestep_ms;
        }

        PackedByteArray::from(&bytes[..])
    }

    /// 解析 GPF1 打包帧为 SoA 平行数组（快通道，不逐实体构造 Dictionary）。
    #[func]
    fn parse_packed_presentation_streams(&self, data: PackedByteArray) -> VarDictionary {
        presentation_bridge::packed_frame_to_streams(&data)
    }

    /// 解析 GPF1 打包帧为完整 Dictionary（兼容旧通道）。
    #[func]
    fn parse_packed_presentation_frame(&self, data: PackedByteArray) -> VarDictionary {
        presentation_bridge::packed_frame_to_dictionary(&data)
    }

    /// 只解析 GPF1 打包帧头部（O(1)）。
    #[func]
    fn parse_packed_frame_header(&self, data: PackedByteArray) -> VarDictionary {
        presentation_bridge::packed_header_to_dictionary(&data)
    }

    /// 当前渲染时刻的插值 alpha。
    ///
    /// Godot 每帧调用一次，配合自己缓存的 (prev, curr) 采样 —— 这样即使这一帧
    /// 没有新表现帧（例如逻辑没变），插值仍然平滑。采样用与 T_t 同源的进程级
    /// 单调时钟，纯函数在 game-core。
    #[func]
    fn render_alpha(&self) -> f64 {
        game_core::presentation::sample_alpha(
            game_core::presentation::monotonic_now_ms(),
            self.last_tick_clock_ms,
            self.last_timestep_ms,
        ) as f64
    }

    /// 取走全部待处理表现事件（保序，不可丢）。
    #[func]
    fn drain_presentation_events(&mut self) -> Array<VarDictionary> {
        let Some(bridge) = self.session.bridge() else {
            return Array::new();
        };

        let events = bridge.drain_presentation_events();
        presentation_bridge::events_to_array(&events)
    }

    /// 体素渲染数据表（路径 B GPU 渲染启动时拉一次）：
    /// `{ voxel_size, block_names(256 项，下标 == block id，未知 id 为空串) }`。
    /// 外观（颜色 / PBR / 纹理）与 block→面材质绑定都由 Godot 侧资源接管，
    /// Rust 只给 block id→名字；具体布局见
    /// `presentation_bridge::voxel_table_to_variant`。
    #[func]
    fn get_voxel_table(&self) -> VarDictionary {
        let tables = self.session.objects.current();
        presentation_bridge::voxel_table_to_variant(tables.as_ref())
    }

    // ───────────────────── 静态表热重载（dev） ─────────────────────

    /// 从 `user://tables/` 读取四张覆盖表并排队重载。
    ///
    /// 文件不存在时该表沿用嵌入版本；读取与解析分离：**文件读取在 Godot 侧，
    /// Rust 只解析字符串**。请求在下一个 FixedUpdate（tick 边界）生效，
    /// 返回 `{ generation, last_error, reload_enabled }`（generation 是**应用前**的值，
    /// tick 之后才会变）。
    #[cfg(debug_assertions)]
    #[func]
    fn reload_object_tables(&self) -> VarDictionary {
        self.session.objects.queue_reload(ReloadObjectTables {
            voxel_src: read_user_table("voxel_objects.jsonc"),
            biome_src: read_user_table("biomes.jsonc"),
            entity_src: read_user_table("entity_objects.jsonc"),
            item_src: read_user_table("item_placement.jsonc"),
        });
        self.object_tables_status()
    }

    /// 直接以字符串提交四张覆盖表（空串 = 沿用嵌入版本）。调试 / 单测入口，
    /// 与 [reload_object_tables] 走同一条 tick 边界重载路径。
    #[cfg(debug_assertions)]
    #[func]
    fn reload_object_tables_from_strings(
        &self,
        voxel_src: GString,
        biome_src: GString,
        entity_src: GString,
        item_src: GString,
    ) -> VarDictionary {
        let source = |text: GString| {
            let text = text.to_string();
            if text.is_empty() {
                None
            } else {
                Some(text)
            }
        };
        self.session.objects.queue_reload(ReloadObjectTables {
            voxel_src: source(voxel_src),
            biome_src: source(biome_src),
            entity_src: source(entity_src),
            item_src: source(item_src),
        });
        self.object_tables_status()
    }

    /// 当前静态表状态：`{ generation, last_error, reload_enabled }`。
    /// last_error 为空串表示正常。
    #[func]
    fn object_tables_status(&self) -> VarDictionary {
        let mut out = VarDictionary::new();
        out.set("generation", i64::from(self.session.objects.generation()));
        let last_error = self.session.objects.last_error().unwrap_or_default();
        out.set("last_error", last_error.as_str());
        out.set("reload_enabled", self.session.objects.reload_enabled());
        out
    }

    /// 运行期开关：联网会话等场景可临时禁用重载。默认 dev 构建开启、release 关闭；
    /// release 构建中此方法不编译，开关保持关闭。
    #[cfg(debug_assertions)]
    #[func]
    fn set_object_tables_reload_enabled(&self, enabled: bool) {
        self.session.objects.set_reload_enabled(enabled);
    }

    /// 原始体素 halo → 39 bit 矩形流（调用 game-core mesher 现算）。
    ///
    /// lod 越界会被夹到 0..=3；blocks 是 RAWVOXELS 载荷解出的原始体素字节。
    /// skirt_mask 是 6 bit 跨 LOD 接缝裙边掩码（ExternalPlane 顺序；0 = 无裙边）；
    /// Godot 侧 VoxelMeshNode.lod_skirts_enabled=false 时固定传 0，行为退回
    /// 普通 mesh_raw_halo。
    ///
    /// face_material_map 由 Godot 的 VoxelMaterialLibrary.build_face_material_map()
    /// 生成：索引 = block*6 + face（face = plane*2+dir，顺序 [+x, -x, +y, -y, +z, -z]），
    /// 值 = 该面要写的材质 id；Rust 不持有任何材质表，只机械重映射。
    /// **空 map（或长度 != 256*6）= identity 降级**：矩形 material 保持 block id。
    ///
    /// mesher 输出 Vec<u64>，而 u64 没有 ToGodot，这里逐元素按位转 i64
    /// 交给 PackedInt64Array（每个 u64 一个矩形，保留完整 64 位，绝不截断成 32 位）。
    #[func]
    fn mesh_voxel_halo(
        &self,
        lod: i64,
        blocks: PackedByteArray,
        skirt_mask: i64,
        face_material_map: PackedByteArray,
    ) -> PackedInt64Array {
        let bytes = blocks.to_vec();
        let mask = (skirt_mask & 0x3F) as u8;
        let material_map = face_material_map.to_vec();
        let words = game_core::presentation::voxel_mesh::mesh_raw_halo_for_render(
            lod.clamp(0, 3) as u8,
            &bytes,
            mask,
            &material_map,
        );
        let signed: Vec<i64> = words.iter().map(|w| *w as i64).collect();
        PackedInt64Array::from(&signed[..])
    }

    /// 距离（米）-> LOD，用运行期配置（未设置则默认 32/64/128 m）。
    #[func]
    fn voxel_lod_for_distance(&self, distance_m: f64) -> i64 {
        i64::from(self.voxel_lod_config().lod_for_distance_m(distance_m))
    }

    /// 块（米原点 + 边长）-> LOD。距离公式的唯一真相源在 game-core。
    #[func]
    fn voxel_lod_for_block(&self, observer: Vector3, block_origin: Vector3, span_m: f64) -> i64 {
        let distance_m = nearest_block_distance_m(
            [observer.x as f64, observer.y as f64, observer.z as f64],
            [
                block_origin.x as f64,
                block_origin.y as f64,
                block_origin.z as f64,
            ],
            span_m,
        );
        i64::from(self.voxel_lod_config().lod_for_distance_m(distance_m))
    }

    /// 运行时覆写观察者位置（米）；运行期流式系统优先用它。
    #[func]
    fn set_voxel_observer(&mut self, position: Vector3) {
        if let Ok(mut runtime) = self.voxel_lod.lock() {
            // godot 的 `real` 在本工程按单精度（f32）编译，无需再转一次。
            runtime.observer = Some([position.x, position.y, position.z]);
        }
    }

    /// 运行时覆写 LOD 配置：max_lod（0..=3）+ 三档阈值（米）。
    #[func]
    fn set_voxel_lod_config(&mut self, max_lod: i64, t0: f64, t1: f64, t2: f64) {
        if let Ok(mut runtime) = self.voxel_lod.lock() {
            runtime.config = Some(VoxelLodConfig {
                max_lod: u8::try_from(max_lod).unwrap_or(3).min(3),
                thresholds_m: [t0 as f32, t1 as f32, t2 as f32],
            });
        }
    }

    /// 当前生效的 LOD 配置（已 sanitized）：max_lod + thresholds(PackedFloat32Array)。
    #[func]
    fn get_voxel_lod_config(&self) -> VarDictionary {
        let config = self.voxel_lod_config();
        let mut out = VarDictionary::new();
        out.set("max_lod", i64::from(config.max_lod));
        out.set(
            "thresholds",
            &PackedFloat32Array::from(&config.thresholds_m[..]),
        );
        out
    }

    /// 原型表：`Array[{ prototype_id, name, version }]`。
    ///
    /// Godot 用它把 `prototype_id` 映射到自己的 `PackedScene`。
    #[func]
    fn get_prototype_table(&self) -> Array<VarDictionary> {
        let tables = self.session.objects.current();
        presentation_bridge::prototype_table_to_variant(tables.as_ref())
    }

    /// 物品定义表：Array[{ item_id, name, category, category_name, sub_category, tags,
    /// max_stack, mass_grams, stack_capacity_grams, prototype_id, version }]。
    /// Godot 只拿 name 查图标 / 场景，不做业务判断。
    #[func]
    fn get_item_table(&self) -> Array<VarDictionary> {
        let tables = self.session.objects.current();
        presentation_bridge::item_table_to_variant(tables.as_ref())
    }

    /// 品类表：Array[{ id, name }]。封闭核心枚举，mod 不得新增。
    #[func]
    fn get_item_category_table(&self) -> Array<VarDictionary> {
        presentation_bridge::item_category_table_to_variant()
    }

    /// 标签表：Array[{ id, name, partition, source }]。
    #[func]
    fn get_item_tag_table(&self) -> Array<VarDictionary> {
        presentation_bridge::item_tag_table_to_variant()
    }

    /// 子品类表：Array[{ id, name, parent, parent_name, partition, source }]。
    #[func]
    fn get_item_subcategory_table(&self) -> Array<VarDictionary> {
        presentation_bridge::item_subcategory_table_to_variant()
    }

    /// 合并入口：{ categories, subcategories, tags, items }，减少跨 FFI 调用次数。
    #[func]
    fn get_item_tables(&self) -> VarDictionary {
        let tables = self.session.objects.current();
        let mut out = VarDictionary::new();
        out.set(
            "categories",
            &presentation_bridge::item_category_table_to_variant(),
        );
        out.set(
            "subcategories",
            &presentation_bridge::item_subcategory_table_to_variant(),
        );
        out.set("tags", &presentation_bridge::item_tag_table_to_variant());
        out.set(
            "items",
            &presentation_bridge::item_table_to_variant(tables.as_ref()),
        );
        out
    }

    /// 语义表：`{ domain: Array[{ id, name, partition, source }] }`（mod 基石）。
    ///
    /// 合并核心表与运行时注册；`source` 为 `core` / `mod`。
    /// 名字只用于表现层；逻辑 / 协议永远只看 ID。
    #[func]
    fn get_semantic_tables(&self) -> VarDictionary {
        presentation_bridge::semantic_tables_to_variant(&self.semantics)
    }

    /// 运行时注册 / 覆盖一条语义名（任意域名都接受）。
    ///
    /// 返回 `true` 表示新增，`false` 表示覆盖（或 id 非法）。
    /// GDScript mod 用它把自定义状态 / 动画 / 音效名注册进 `game-core`。
    #[func]
    fn register_semantic(&self, domain: GString, id: i64, name: GString) -> bool {
        let Ok(id) = u32::try_from(id) else {
            return false;
        };
        self.semantics
            .register(domain.to_string().as_str(), id, name.to_string().as_str())
    }

    /// 用名字哈希注册（推荐入口）：返回生成的 ID（>= 10000）。
    ///
    /// 例如 `register_semantic_named("overlay_tag", "mymod:wet")`。
    #[func]
    fn register_semantic_named(&self, domain: GString, namespaced_name: GString) -> i64 {
        i64::from(self.semantics.register_named(
            domain.to_string().as_str(),
            namespaced_name.to_string().as_str(),
        ))
    }

    /// mod 名字 -> 确定性语义 ID（>= 10000，不与核心分区冲突）。
    ///
    /// 只计算不注册；例如 `mod_semantic_id("mymod:burning")`。
    #[func]
    fn mod_semantic_id(&self, namespaced_name: GString) -> i64 {
        i64::from(game_core::presentation::semantics::mod_hash_id(
            namespaced_name.to_string().as_str(),
        ))
    }

    /// 诊断信息（可选调用）。
    #[func]
    fn presentation_diagnostics(&self) -> VarDictionary {
        let mut out = VarDictionary::new();
        let Some(bridge) = self.session.bridge() else {
            return out;
        };

        out.set("session", self.session.id() as i64);
        out.set("input_seq", self.input_seq as i64);
        out.set("submitted_frames", bridge.submitted_frames() as i64);
        out.set("unknown_actions", bridge.unknown_actions() as i64);
        out.set("dropped_events", bridge.dropped_events() as i64);
        out.set("input_suspended", bridge.input.is_suspended());
        out.set(
            "streaming",
            &presentation_bridge::streaming_diagnostics_to_dictionary(&bridge.diagnostics()),
        );
        out
    }

    /// 流式 / 驻留诊断快照（Bevy 侧每帧在 Last 集合抄一份，这里只读共享槽）。
    ///
    /// 返回 { stream: {...}, residency: {...}, memory: {...} }；
    /// **未装配那一层时对应子字典为空字典**（0 是合法值，空字典才表示「没跑」）。
    /// 后台未启动 / 已停止时返回空字典。
    #[func]
    fn streaming_diagnostics(&self) -> VarDictionary {
        let Some(bridge) = self.session.bridge() else {
            return VarDictionary::new();
        };
        presentation_bridge::streaming_diagnostics_to_dictionary(&bridge.diagnostics())
    }

    /// 运行期覆盖内存软上限（百分比，0..=100）；传负数撤销覆盖。
    ///
    /// 撤销后立刻回到 ResidencyConfig::memory_soft_limit 的配置值
    /// （覆盖是「读时生效」，不改写配置）。
    #[func]
    fn set_memory_soft_limit(&self, percent: i64) {
        let handle = MemorySoftLimitOverride::from_handle(self.memory_soft_limit.clone());
        if percent < 0 {
            handle.clear();
        } else {
            handle.set_percent(Some(u32::try_from(percent).unwrap_or(100).min(100)));
        }
    }

    /// 当前内存软上限覆盖：{ override: bool, percent: int }（percent=-1 表示关闭上限）。
    #[func]
    fn get_memory_soft_limit(&self) -> VarDictionary {
        let handle = MemorySoftLimitOverride::from_handle(self.memory_soft_limit.clone());
        let mut out = VarDictionary::new();
        match handle.get() {
            None => {
                out.set("override", false);
                out.set("percent", -1i64);
            }
            Some(None) => {
                out.set("override", true);
                out.set("percent", -1i64);
            }
            Some(Some(percent)) => {
                out.set("override", true);
                out.set("percent", i64::from(percent));
            }
        }
        out
    }

    /// 设置运行期规则诊断查询（默认关闭、有界、运行中只读）。
    ///
    /// - `limit < 0` 使用默认上限 4096（始终夹到 65536）；
    /// - `subject < 0` 不筛实体，否则按稳定实体 ID 过滤；
    /// - `rule` 空串不筛规则；
    /// - `phase` 空串不筛阶段，否则必须是
    ///   `collect` / `pre_combat` / `combat` / `reaction` / `cleanup`；
    ///   非法阶段返回 false 且不修改当前配置。
    ///
    /// 配置在下一次后端 `Last` 同步生效；只读会话不接规则运行时，不会产生条目。
    #[func]
    fn set_rule_trace(
        &mut self,
        enabled: bool,
        limit: i64,
        subject: i64,
        rule: GString,
        phase: GString,
    ) -> bool {
        let limit = if limit < 0 {
            RuleTraceHandle::DEFAULT_LIMIT
        } else {
            usize::try_from(limit)
                .unwrap_or(RuleTraceHandle::MAX_ENTRIES)
                .min(RuleTraceHandle::MAX_ENTRIES)
        };
        let subject = (subject >= 0).then_some(TraceSubject::Stable(subject as u64));
        let rule = rule.to_string();
        let rule = (!rule.is_empty()).then_some(rule);
        let phase = phase.to_string();
        let phase = match phase.as_str() {
            "" => None,
            "collect" => Some(TracePhase::Collect),
            "pre_combat" => Some(TracePhase::PreCombat),
            "combat" => Some(TracePhase::Combat),
            "reaction" => Some(TracePhase::Reaction),
            "cleanup" => Some(TracePhase::Cleanup),
            other => {
                godot_warn!("[BevyAppManager] 未知规则跟踪阶段：{other}");
                return false;
            }
        };
        self.session.rule_trace.set_config(RuleTraceConfig {
            enabled,
            limit,
            filter: TraceFilter {
                subject,
                rule,
                phase,
            },
        });
        true
    }

    /// 只读查询最近发布的规则诊断快照。
    ///
    /// 返回 `{ enabled, limit, subject(-1 无), rule("" 无), phase("" 无),
    /// entries: Array[Dictionary] }`；entry 字段契约见
    /// [`crate::presentation_bridge::rule_trace_to_dictionary`]。
    #[func]
    fn get_rule_trace(&self) -> VarDictionary {
        presentation_bridge::rule_trace_to_dictionary(&self.session.rule_trace.snapshot())
    }
}

/// 读 `user://tables/<name>`；文件不存在返回 None（该表沿用嵌入版本）。
/// 仅 dev 构建：release 不编译文件覆盖路径。
///
/// 空文件返回 Some("")：交给 Rust 解析层报错，而不是静默回退到嵌入版本。
#[cfg(debug_assertions)]
fn read_user_table(name: &str) -> Option<String> {
    let path = format!("user://tables/{name}");
    if !FileAccess::file_exists(path.as_str()) {
        return None;
    }
    Some(FileAccess::get_file_as_string(path.as_str()).to_string())
}

impl BevyAppManager {
    /// 启动后台 Bevy 后端的公共实现（被各 `#[func]` 启动入口复用）。
    ///
    /// 参数收进 [`BevyBackendConfig`]：字段名自解释，调用点不必按位置对齐 10 个
    /// 参数（bool 换 bool 位置挪错也能编译通过）。`voxel_lod` 由本节点统一注入 ——
    /// 各启动入口都不持有 LOD 运行时句柄。
    fn start_backend(&mut self, mut config: BevyBackendConfig) {
        config.voxel_lod = Some(self.voxel_lod.clone());
        config.memory_soft_limit = Some(self.memory_soft_limit.clone());
        self.session.launch(config, self.semantics.clone());
    }

    /// 读取当前生效的 LOD 配置（未设置则默认 32/64/128），已 sanitized。
    fn voxel_lod_config(&self) -> VoxelLodConfig {
        self.voxel_lod
            .lock()
            .ok()
            .and_then(|runtime| runtime.config)
            .unwrap_or_default()
            .sanitized()
    }

    fn emit_started(&mut self) {
        let _ = self.base_mut().emit_signal("bev_started", &[]);
    }

    fn emit_paused(&mut self) {
        let _ = self.base_mut().emit_signal("bev_paused", &[]);
    }

    fn emit_resumed(&mut self) {
        let _ = self.base_mut().emit_signal("bev_resumed", &[]);
    }

    fn emit_stopped(&mut self, exit_code: i64) {
        let _ = self
            .base_mut()
            .emit_signal("bev_stopped", &[Variant::from(exit_code)]);
    }

    fn emit_error(&mut self, code: String, message: String) {
        let code = GString::from(code.as_str());
        let msg = GString::from(message.as_str());
        let _ = self
            .base_mut()
            .emit_signal("bev_error", &[Variant::from(code), Variant::from(msg)]);
    }

    fn emit_custom(&mut self, message: String) {
        let msg = GString::from(message.as_str());
        let _ = self
            .base_mut()
            .emit_signal("bev_custom", &[Variant::from(msg)]);
    }
}
