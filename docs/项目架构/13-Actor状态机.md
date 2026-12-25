---
title: Actor 状态机
type: 架构文档
status: active
created: 2026-12-12
updated: 2026-12-25
tags:
  - 项目架构
  - 状态机
source: "game-engine/src/actor.rs；PuKYC/ActorRuntime @ 76f6adb6"
---

# Actor 状态机

状态机回答两个问题：**这个实体现在能做什么？收到事件后，它要保持或切换到什么状态？** 例如，角色可以一边跑一边蹲伏，重击结束后仍保持蹲伏。状态机给出移动和动作意图，位移、伤害和动画仍由各自的系统执行。

**接入现状**：`game-engine/src/actor.rs` 通过 `game_engine::actor` 导出上游 API，并用 `EngineActorPlugin` 安排固定帧顺序。`actor` 默认关闭，现有玩法尚未迁移。下文使用[上游原型图](https://github.com/PuKYC/ActorRuntime/blob/76f6adb6/src/prototype.rs)解释机制，不代表本游戏已经定义这些角色或数值。

## 一张状态图，多个实例

| 对象 | 谁持有 | 职责 |
| --- | --- | --- |
| `ActorRuntime` | World 只读资源 | 共享状态图、事件和原型定义。 |
| 原型（Archetype） | 状态图 | 指定初始能力与可用状态。例如鸟能飞，鱼能游，玩家能重击。这里指角色模板，不是 Bevy 的组件组合。 |
| `ActorInstance` | 实体组件 | 保存该实体的状态快照、权限和当前意图。相同原型的两个实体可以处于不同状态。 |
| `ActorEffects` | 插件维护的资源 | 提供本 tick 的一次性通知和诊断。持续行为应读实例，不靠重复消费通知维持。 |

## 层级与并行区域

根状态在 `actor.alive` 和 `actor.dead` 中二选一。进入 `actor.alive` 后，移动、姿态、动作三个区域同时生效，每个区域各选一个子状态。这里的并行指状态共存，不要求多线程执行。

```mermaid
flowchart TD
  Root[Actor] --> Alive[actor.alive · 默认]
  Root --> Dead[actor.dead]
  Alive --> M[移动 Movement]
  Alive --> P[姿态 Posture]
  Alive --> A[动作 Action]
  M --> MS[Idle / Run / Fly / Swim]
  P --> PS[Standing / Crouch]
  A --> AS[None / Executing · 技能执行]
```

图中的线表示包含关系。死亡事件让实体整体退出 `actor.alive`，不必在每个移动、姿态和动作子状态中重复定义死亡转换。复活重新进入默认组合 `Idle + Standing + None`，不恢复死亡前的技能执行。

## 示例：跑动中蹲伏并重击

下面按事件处理顺序展示玩家实例。每行是一次转换后的快照，不要求每个事件独占一个 tick。

| 事件 | 移动 | 姿态 | 动作 | 结果 |
| --- | --- | --- | --- | --- |
| 创建实例 | Idle | Standing | None | 进入三个区域的默认状态 |
| `move` | Run | Standing | None | 产生跑动意图 |
| `crouch` | Run | Crouch | None | 蹲伏贡献 0.8 倍速修正 |
| `RequestAbility("heavy")` | Run | Crouch | Executing | 重击额外贡献 0.4 倍速修正并禁止飞行 |
| 匹配的 `ability.finish` | Run | Crouch | None | 只撤销重击的限制，蹲伏的 0.8 倍速仍生效 |

技能动作开始时记录 `ActionInstanceId`，`ActionIntent` 与生命周期通知都带回当时的 ID。若旧动画的回调迟到，不能临时读取当前动作的 ID 代替，否则可能结束后一次动作。

## 权限、回退与故障

- **进入状态**：可选状态及其可选祖先必须获准，还要满足目标状态要求的能力。原型中重击需要 `attack` 和 `heavy_attack`，鸟有普通攻击能力也不能重击。
- **撤销能力**：装备、Buff 等来源分别持有 `SourceToken`。移除一个来源不会撤销其他来源的禁止。飞行中的鸟失去飞行权限时，原型图规定从 `Fly` 回退到 `Idle`。
- **故障隔离**：状态协调超限、内核错误或 Action 返回 `Err` 时，上游隔离该实例并取消其定时器。可通过 `ActorInstance::fault()` 排查；回调 panic 不在隔离保证内。

## 定义业务状态图

1. 在业务层注册 Rust Guard（判断能否转换）和 Action（转换时执行的行为）。JSON 只引用已注册回调，不执行脚本。
2. 用 manifest 按序组织状态、转换和原型片段。转换可由事件、无条件转换（`always`）或延时（`after`）触发。同源同触发条件先比较优先级，再看声明顺序。
3. 用 `load_actor_runtime` 加载整张图，成功后再插入 World。按原型调用 `spawn_actor` 创建实例。不要用替换资源的方式热更新：旧实例会被隔离。
4. 在决策阶段发送定向消息，在位移或结算系统消费最终意图。当前适配不自动接管存档与预测回滚，迁移玩法前需另外定义快照恢复和消息重放规则。

## 相关入口

- [[01-分层与依赖#ActorRuntime 接入与更新|启用功能、拉取 GitHub 更新及回退版本]]
- [[03-ECS与调度#ActorRuntime 固定帧调度|固定帧执行顺序与消息排序]]
- [[09-构建测试与CI#ActorRuntime 回归测试|验证同一 tick 的决策与动作]]
