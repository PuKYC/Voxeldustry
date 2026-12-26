# Actor 检查点

`ActorCheckpoint::capture` 在固定帧之间捕获内存状态。`encode_v1` 和 `decode_v1` 可独立往返一个 Actor 段，载荷为 UTF-8 JSON，根为 `{"V1":"Absent"}` 或 `{"V1":{"Present":{…}}}`。没有运行时且没有 Actor 实例和输入生产者时才捕获 `Absent`。本模块不读写文件，也不负责启用世界存档。

## 上游字段核实

`Cargo.lock` 锁定 ActorRuntime [`76f6adb`](https://github.com/PuKYC/ActorRuntime/tree/76f6adb63ae3fe45bfabdde9ca587b1116c2c3da)。`game-engine` 使用其默认特性 `assets-json`、`attributes`、`tags`。`assets-json` 提供配置加载；[Parts 契约](https://github.com/PuKYC/ActorRuntime/blob/76f6adb63ae3fe45bfabdde9ca587b1116c2c3da/src/parts/mod.rs#L1-L21) 把快照格式和兼容性留给宿主。当前启用字段均有公开的读出和重建路径：

| 上游源码 | V1 映射 |
| --- | --- |
| `src/parts/world.rs` | `WorldParts::new`、`EntityParts::new` 可创建标记为 `non_exhaustive` 的结构，再回填公开字段。保存 `machine_id`、原顺序实体数组、每个实体独立可选的 Actor、属性和标签。 |
| `src/dispatcher/parts.rs` | `RuntimeParts::new` 接收 tick 和分配器；回填固定步长、计时队列、初始效果、收件箱。保留目标、剩余 tick、消息次序和两类消息体。`ActorParts::new` 和 `ActorMachineParts::new` 用于恢复原型、生成帧、活动配置、意图、动作序号、逻辑计时器、下一序号和权限。时长按秒和纳秒编码。 |
| `src/core/model.rs`、`src/{attributes,tags}/id.rs` | 编译 ID 的内部字段为 `pub(crate)`，但可用 `index()` 和 `from_raw(u32)` 往返；动作实例用 `raw()` 和 `from_raw(u64)`。 |
| `vendor/plusthree-core-0.1.9/src/types.rs`、`vendor/plusthree-ir-0.1.9/src/lib.rs` | `TimerKey` 分为 `Id`、`Seq`、`Builtin`。`TimerName` 以 `as_str()` 读取、`From<String>` 重建，按字符串判等；`TimerId(pub u32)` 公开。计时事件分别保存内置 ID、延迟事件或动作实例与可选下一阶段。 |
| `src/permissions/{mod,parts}.rs` | 显式来源保留令牌、授予和屏蔽的状态与能力、速度倍率及移动锁。`ExtensionIdAllocatorParts` 保存两个分配游标；每个输入源保存 `ActorProducerParts` 的 ID 和序号。死亡生产者由 `DeathCheckpoint` 单独保存。 |
| `src/{attributes,tags}/parts.rs` | 保留基础值、可选当前值、修改来源、操作、优先级、脏 ID 和有序标签贡献。所有 `f32` 按 `u32` 位模式保存。空集合与组件缺失可区分。 |

上游 `effects`、`ability-gameplay` 未开启。若启用或升级依赖，须复核 `WorldParts`、`EntityParts` 及下层结构新增字段，尤其是 `non_exhaustive` 结构；V1 没有定义这两个特性的额外状态。

## 恢复与验证

1. 捕获时由 `try_map_entities` 把所有引用改成稳定 ID，包括只被收件箱或计时器引用的目标。保留实体数组位置作为相对次序，输入源沿用 `BTreeMap` 顺序。
2. 宿主应先限制模块大小、核对规则和注册表版本。编译索引只在同一套冻结表中有效，`machine_id` 无法证明表内容相同。解码拒绝未知版本、重复实体、重复输入源和无效输入生产者。
3. 在独立目标世界安装同一插件和冻结表，按原相对次序建壳，补齐所有引用，避免提前 `attach_actor`。`restore` 回映实体、检查次序，经 `prepare` 验证后 `apply`，再安装原输入生产者。宿主另行恢复死亡状态、时间和其他玩法段。

`checkpoint/v1/tests.rs` 用合成 Parts 检查枚举、可选值、顺序、字节往返及损坏载荷；`checkpoint.rs` 用真实运行时检查独立世界解码恢复、下一帧状态和生产者序号。
