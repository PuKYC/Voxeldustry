//! 动态组件的私有 Bevy 适配层：本模块集中全部 `unsafe`。
//!
//! # 安全论证
//!
//! - **布局与对齐**：动态组件统一使用 `Layout::from_size_align(size, 1)`，对齐恒为 1，
//!   大小恰好等于规划阶段按 `FieldId` 升序累加的字段字节数，无隐式填充；`size` 与
//!   `Layout` 对齐倍数天然满足 Bevy 描述符要求。所有原始访问都按字节进行，不把表存储
//!   强转成含对齐要求的 Rust 类型。
//! - **长度**：`LocalComponent` 保存注册时的精确 `size`；插入、读取、写入都在进入原始
//!   操作前确认描述符长度，且字段偏移来自同一份已校验布局。
//! - **初始化**：插入前调用方生成完整 `Vec<u8>`（默认值 + 显式值，所有字节已初始化）；
//!   写入只在独占借用期间原位替换字段对应的小段。布尔字节由
//!   `u8::from(bool)` 生成，解码时再次拒绝非 0/1。
//! - **无引用、无析构**：组件仅由 `i32` 小端字节与 `0/1` 字节组成，不含指针、引用、
//!   泛型或外部所有权；描述符的 `drop` 为 `None`，克隆行为为 `Ignore`。Bevy 删除、
//!   覆盖组件时不会对未知布局执行 Rust 析构。
//! - **连续列读取**：私有 `columns` 子模块只允许在密集查询的完整表上读取声明的动态列。
//!   列视图随当前查询借用失效，原生身份使用 Bevy 类型化查询。带稀疏过滤的查询走逐行读取。
//! - **短生命周期借用**：逐行读取接收 `&World` 或封闭查询系统内部的 `FilteredEntityRef`，
//!   在适配层内临时构造仅存活于闭包调用期间的 `&[u8]` 视图；闭包返回值不携带该借用，
//!   字段解码立即产出拥有的 `DynamicValue`。过滤查询读取前先核对 `LocalComponent` 的
//!   注册 `WorldId` 与 schema 的原始 `WorldId`，且 `get_by_id` 由 Bevy 确认该查询已声明
//!   对应读访问；视图存在期间只读且无同时可变访问，指针、切片与借用都不逃出适配层。
//! - **写入生命周期与无别名**：写入只接收 `&mut World`，通过 Bevy 的 `get_mut_by_id`
//!   获得独占 `MutUntyped`，在本次调用内写入字段并标记变化；插入取得独占
//!   `&mut World`，本地缓冲区在 `insert_by_id` 返回后由 Bevy 完成拷贝，不保留任何指向
//!   组件存储的引用或指针。全过程没有同时存活的共享/可变别名。
//! - **World 对应**：`LocalComponent` 为字段私有结构，只能由本适配层的注册函数基于传入
//!   的 `World` 构造，内部记录注册时的 `WorldId`；每个方法在访问存储或执行原始操作前
//!   先核对当前 `WorldId`，外层不能构造任意 `ComponentId`/大小组合。`ComponentId`
//!   从不对外暴露或接受外部传入。公开入口另校验 `Schema` 的原始 `WorldId` 与活动绑定
//!   资源，跨 World 或陈旧绑定不会进入原始操作。
//! - **所有权转移**：`insert_by_id` 的 `OwningPtr` 指向已初始化、无析构的局部缓冲区，
//!   其生命周期覆盖整个调用；Bevy 在该调用内将字节移动进表存储，随后局部缓冲区释放。

use std::alloc::Layout;
use std::ptr::NonNull;

use bevy::ecs::component::{ComponentCloneBehavior, ComponentDescriptor, ComponentId, StorageType};
use bevy::ecs::entity::Entity;
use bevy::ecs::ptr::OwningPtr;
use bevy::ecs::query::QueryBuilder;
use bevy::ecs::world::{FilteredEntityRef, World, WorldId};

use crate::definition::{NativeWorldBindings, StableTypeId};
use crate::identity::StableEntityId;

#[path = "columns.rs"]
mod columns;
#[path = "query.rs"]
mod query;
pub(crate) use query::{DirectReadParam, RuleReadBatch};
pub use query::{RuleReadParam, RuleReadQuery, RuleReadRow};

/// Bevy 0.19 的 Entity 为 repr(C, align(8)) 的两个 32 位字段，无填充。
/// 仅用于本机相等性判断，不解释字段位序或持久化。
#[inline]
pub(crate) fn entity_words(entities: &[Entity]) -> &[u64] {
    const {
        assert!(std::mem::size_of::<Entity>() == 8);
        assert!(std::mem::align_of::<Entity>() >= std::mem::align_of::<u64>());
    }
    // SAFETY: 上述布局的所有字节都已初始化；只读借用与源切片同寿命。
    unsafe { std::slice::from_raw_parts(entities.as_ptr().cast(), entities.len()) }
}

impl super::DynamicWorld {
    /// 独占阶段单列事务。返回 false 时还没有写过字节或变更标记。
    pub(crate) fn try_column_commit(
        &self,
        world: &mut World,
        entities: &[Entity],
        ids: &[StableEntityId],
        target: (StableTypeId, crate::definition::FieldId),
        selected: &[u32],
        outputs: &[i32],
    ) -> bool {
        if self.check_world(world).is_err() || entities.is_empty() || entities.len() != ids.len() {
            return false;
        }
        let Ok(location) = world.entities().get_spawned(entities[0]) else {
            return false;
        };
        let Some(table) = world.storages().tables.get(location.table_id) else {
            return false;
        };
        if entity_words(table.entities()) != entity_words(entities) {
            return false;
        }
        let Some(identity) = world.component_id::<StableEntityId>() else {
            return false;
        };
        // SAFETY: 组件 ID 来自本 World 的类型注册，独占 World 下只读已初始化的整列。
        let Some(current) = (unsafe { table.get_data_slice_for::<StableEntityId>(identity) })
        else {
            return false;
        };
        // SAFETY: 未持有其他可变借用，身份列与动态写入列不同。
        let current =
            unsafe { std::slice::from_raw_parts(current.as_ptr().cast::<u64>(), current.len()) };
        if current != crate::identity::id_words(ids) {
            return false;
        }
        self.commit_current_table(
            world,
            (entities[0], entities.len()),
            target,
            selected,
            outputs,
        )
    }

    /// 仅限同一次独占调用：读取后无结构变更，表和行由本次查询提供。
    pub(crate) fn commit_current_table(
        &self,
        world: &mut World,
        table_key: (Entity, usize),
        target: (StableTypeId, crate::definition::FieldId),
        selected: &[u32],
        outputs: &[i32],
    ) -> bool {
        if self.check_world(world).is_err() {
            return false;
        }
        if outputs.is_empty() {
            return true;
        }
        let Ok(location) = world.entities().get_spawned(table_key.0) else {
            return false;
        };
        let Some(table) = world.storages().tables.get(location.table_id) else {
            return false;
        };
        let entities = table.entities();
        if entities.first() != Some(&table_key.0) || entities.len() != table_key.1 {
            return false;
        }
        let Ok((binding, plan)) = self.write_plan(target.0, target.1) else {
            return false;
        };
        let LocalKind::Dynamic {
            id,
            size,
            mutable: true,
        } = binding.local.kind
        else {
            return false;
        };
        let super::layout::FieldEncoding::I32 { offset } = plan.encoding else {
            return false;
        };
        if binding.local.world_id != world.id()
            || offset.checked_add(4).is_none_or(|end| end > size)
            || selected.len() != outputs.len()
            || selected
                .iter()
                .copied()
                .max()
                .is_some_and(|row| row as usize >= entities.len())
            || plan.min.is_some_and(|min| outputs.iter().any(|&v| v < min))
            || plan.max.is_some_and(|max| outputs.iter().any(|&v| v > max))
        {
            return false;
        }
        let Some(changes) = table.get_changed_ticks_slice_for(id) else {
            return false;
        };
        let callers = table.get_changed_by_slice_for(id).into_option().flatten();
        let tick = world.read_change_tick();
        // SAFETY: 注册的动态组件恰是 size 个对齐 1 的已初始化字节，无析构。
        // 各分支数组布局精确匹配；独占 World，数据、tick、调用点位于不同的 UnsafeCell 列。
        // 所有行号和字段边界已预检，下面无可失败的字段转换或 ECS 结构变更。
        macro_rules! column {
            ($n:literal) => {{
                let Some(data) = (unsafe { table.get_data_slice_for::<[u8; $n]>(id) }) else {
                    return false;
                };
                std::cell::UnsafeCell::raw_get(data.as_ptr()).cast::<u8>()
            }};
        }
        let base = match size {
            4 => column!(4),
            5 => column!(5),
            8 => column!(8),
            9 => column!(9),
            12 => column!(12),
            16 => column!(16),
            24 => column!(24),
            32 => column!(32),
            _ => return false,
        };
        for (&row, &value) in selected.iter().zip(outputs) {
            let row = row as usize;
            // SAFETY: 以上独占借用和整列预检保证目标行有效，字节写入无需对齐。
            unsafe {
                base.add(row * size + offset)
                    .cast::<[u8; 4]>()
                    .write(value.to_le_bytes());
                *changes[row].get() = tick;
                if let Some(callers) = callers {
                    *callers[row].get() = std::panic::Location::caller();
                }
            }
        }
        true
    }
}

#[test]
fn dense_chunks_only_expose_declared_columns_in_the_original_world() {
    use columns::DynamicColumns;
    let mut world = World::new();
    let mut other = World::new();
    let bytes = LocalComponent::register_dynamic(&mut world, "bytes".into(), 5, true);
    let foreign = LocalComponent::register_dynamic(&mut other, "foreign".into(), 8, true);
    let presence = LocalComponent::register_dynamic(&mut world, "presence".into(), 1, true);
    for id in 1..=3 {
        let entity = world.spawn(StableEntityId(id)).id();
        assert!(bytes.insert_bytes(&mut world, entity, vec![id as u8; 5]));
        if id < 3 {
            assert!(presence.insert_bytes(&mut world, entity, vec![1]));
        }
    }
    let mut state = QueryBuilder::<(Entity, &StableEntityId, DynamicColumns)>::new(&mut world)
        .ref_id(bytes.query_component_id())
        .with_id(presence.query_component_id())
        .build();
    let query = state.query(&world);
    let mut chunks = query.contiguous_iter().unwrap();
    let (entities, ids, chunk) = chunks.next().unwrap();
    assert_eq!(entities.len(), 2);
    assert_eq!(ids, &[StableEntityId(1), StableEntityId(2)]);
    let (data, stride) = chunk.column(bytes).unwrap();
    assert_eq!(stride, 5);
    assert_eq!(data, &[1, 1, 1, 1, 1, 2, 2, 2, 2, 2]);
    assert!(chunk.column(foreign).is_none());
    assert!(chunk.column(presence).is_none());
    assert!(chunks.next().is_none());
}

#[derive(Clone, Copy, Debug)]
enum LocalKind {
    Dynamic {
        id: ComponentId,
        size: usize,
        mutable: bool,
    },
    NativeIdentity {
        id: ComponentId,
    },
    Native {
        id: ComponentId,
    },
}

/// 私有本地组件句柄：字段不对外可见，且自带注册所在 `WorldId`。
#[derive(Clone, Copy, Debug)]
pub(super) struct LocalComponent {
    world_id: WorldId,
    kind: LocalKind,
}

impl LocalComponent {
    /// 注册一个对齐 1、无析构、按字节解释的动态组件描述符。
    pub(super) fn register_dynamic(
        world: &mut World,
        name: String,
        size: usize,
        mutable: bool,
    ) -> Self {
        let world_id = world.id();
        let layout =
            Layout::from_size_align(size, 1).expect("plan_component 已校验动态组件布局大小与对齐");
        // SAFETY:
        // - `layout` 的对齐为 1、大小为 `size`，且 `size` 是 1 的倍数；
        // - `drop` 为 `None` 与纯字节、无析构值的表示一致；
        // - 值只含整数/布尔字节，天然满足 Send + Sync；
        // - 不注册任何关系访问器。
        let descriptor = unsafe {
            ComponentDescriptor::new_with_layout(
                name,
                StorageType::Table,
                layout,
                None,
                mutable,
                ComponentCloneBehavior::Ignore,
                None,
            )
        };
        let id = world.register_component_with_descriptor(descriptor);
        Self {
            world_id,
            kind: LocalKind::Dynamic { id, size, mutable },
        }
    }

    /// 把原生身份绑定到现有 Bevy 组件 [`StableEntityId`]。
    pub(super) fn register_native_identity(world: &mut World) -> Self {
        let world_id = world.id();
        let id = world.register_component::<StableEntityId>();
        Self {
            world_id,
            kind: LocalKind::NativeIdentity { id },
        }
    }

    /// 绑定宿主注册表在当前 World 中登记的 typed native 组件 ID。
    pub(super) fn bind_native(
        world: &World,
        bindings: &NativeWorldBindings,
        type_id: StableTypeId,
    ) -> Option<Self> {
        let world_id = world.id();
        let id = bindings.component_id_in(world, type_id)?;
        Some(Self {
            world_id,
            kind: LocalKind::Native { id },
        })
    }

    fn belongs_to(&self, world: &World) -> bool {
        world.id() == self.world_id
    }

    pub(super) fn contains(&self, world: &World, entity: Entity) -> bool {
        if !self.belongs_to(world) {
            return false;
        }
        let id = match self.kind {
            LocalKind::Dynamic { id, .. }
            | LocalKind::NativeIdentity { id }
            | LocalKind::Native { id } => id,
        };
        world
            .get_entity(entity)
            .is_ok_and(|entity_ref| entity_ref.contains_id(id))
    }

    pub(super) fn insert_bytes(
        &self,
        world: &mut World,
        entity: Entity,
        mut bytes: Vec<u8>,
    ) -> bool {
        if !self.belongs_to(world) {
            return false;
        }
        let LocalKind::Dynamic { id, size, .. } = self.kind else {
            return false;
        };
        if size == 0 || bytes.len() != size || world.get_entity(entity).is_err() {
            return false;
        }
        let raw = bytes.as_mut_ptr();
        // SAFETY:
        // - `raw` 指向长度为 `size` 的完整初始化字节缓冲区，且非空；
        // - 布局对齐为 1，满足组件布局要求；
        // - 缓冲区在本调用期间保持存活，所有权由 `insert_by_id` 在调用内移入 World；
        // - `id` 由同一个 World 注册，且该 World 以独占可变借用传入。
        let owning = unsafe { OwningPtr::new(NonNull::new_unchecked(raw)) };
        let mut entity_mut = world.entity_mut(entity);
        // SAFETY:
        // - `id` 来自同一个 World；
        // - `owning` 指向与描述符 `size` 完全一致的有效字节值；
        // - 该动态组件无析构，覆盖旧值不会遗漏释放。
        unsafe {
            entity_mut.insert_by_id(id, owning);
        }
        // `bytes` 只释放已由 Bevy 复制到表存储的普通字节缓冲区。
        true
    }

    /// 以短生命周期只读字节切片访问动态组件内容。
    ///
    /// 闭包只能在本调用内使用切片，返回值不能借用该切片；调用结束后不保留任何指向
    /// 组件存储的指针或引用。
    pub(super) fn with_bytes<R>(
        &self,
        world: &World,
        entity: Entity,
        f: impl for<'a> FnOnce(&'a [u8]) -> R,
    ) -> Option<R> {
        if !self.belongs_to(world) {
            return None;
        }
        let LocalKind::Dynamic { id, size, .. } = self.kind else {
            return None;
        };
        if size == 0 {
            return None;
        }
        let entity_ref = world.get_entity(entity).ok()?;
        let source = entity_ref.get_by_id(id).ok()?;
        // SAFETY:
        // - `source` 指向该描述符约定大小 `size` 的已初始化组件存储，对齐 1；
        // - `size` 非零且来自同一份描述符布局，字节范围为已初始化存储；
        // - 切片只在闭包 `f` 的本次调用期间存活，闭包返回的 `R` 不携带该借用；
        // - `&World` 排除同时可变访问，且不向闭包暴露 World 或可变句柄。
        let bytes = unsafe { std::slice::from_raw_parts(source.as_ptr(), size) };
        Some(f(bytes))
    }

    pub(super) fn with_bytes_mut<R>(
        &self,
        world: &mut World,
        entity: Entity,
        f: impl for<'a> FnOnce(&'a mut [u8]) -> R,
    ) -> Option<R> {
        if !self.belongs_to(world) {
            return None;
        }
        let LocalKind::Dynamic { id, size, mutable } = self.kind else {
            return None;
        };
        if !mutable || size == 0 {
            return None;
        }
        let mut component = world.get_mut_by_id(entity, id)?;
        // `as_mut` 触发 Bevy 变更标记，同时给出本次独占调用的可写指针。
        let target = component.as_mut();
        // SAFETY: id、size 来自本 World 的同一个动态描述符。存储完全初始化、
        // 对齐 1、无析构。MutUntyped 排除别名；闭包返回值无法携带切片借用。
        Some(f(unsafe {
            std::slice::from_raw_parts_mut(target.as_ptr(), size)
        }))
    }

    pub(super) fn remove(&self, world: &mut World, entity: Entity) -> bool {
        if !self.belongs_to(world) {
            return false;
        }
        let id = match self.kind {
            LocalKind::Dynamic { id, .. } | LocalKind::NativeIdentity { id } => id,
            LocalKind::Native { .. } => return false,
        };
        let exists = world
            .get_entity(entity)
            .is_ok_and(|entity_ref| entity_ref.contains_id(id));
        if !exists {
            return false;
        }
        world.entity_mut(entity).remove_by_id(id);
        true
    }

    pub(super) fn insert_identity(
        &self,
        world: &mut World,
        entity: Entity,
        value: StableEntityId,
    ) -> bool {
        if !self.belongs_to(world) {
            return false;
        }
        let LocalKind::NativeIdentity { id } = self.kind else {
            return false;
        };
        if world.get_entity(entity).is_err() {
            return false;
        }
        debug_assert_eq!(world.component_id::<StableEntityId>(), Some(id));
        world.entity_mut(entity).insert(value);
        true
    }

    pub(super) fn read_identity(&self, world: &World, entity: Entity) -> Option<StableEntityId> {
        if !self.belongs_to(world) {
            return None;
        }
        let LocalKind::NativeIdentity { id } = self.kind else {
            return None;
        };
        debug_assert_eq!(world.component_id::<StableEntityId>(), Some(id));
        world
            .get_entity(entity)
            .ok()?
            .get::<StableEntityId>()
            .copied()
    }

    fn query_component_id(&self) -> ComponentId {
        match self.kind {
            LocalKind::Dynamic { id, .. }
            | LocalKind::NativeIdentity { id }
            | LocalKind::Native { id } => id,
        }
    }

    /// 向动态过滤查询声明「仅存在」要求（不声明读访问）。
    fn declare_query_required(
        &self,
        builder: &mut QueryBuilder<'_, FilteredEntityRef<'static, 'static>>,
    ) {
        if builder.world().id() == self.world_id {
            builder.with_id(self.query_component_id());
        }
    }

    /// 向动态过滤查询声明读访问及存在要求。
    fn declare_query_read(
        &self,
        builder: &mut QueryBuilder<'_, FilteredEntityRef<'static, 'static>>,
    ) {
        if builder.world().id() == self.world_id {
            builder.ref_id(self.query_component_id());
        }
    }

    /// 在封闭查询系统内部，以短生命周期只读字节切片访问动态组件。
    ///
    /// 私有可见性只对适配层子模块 `query` 开放；`entity_ref` 由封闭查询参数持有且
    /// 不暴露给外部，`get_by_id` 已确认 Bevy 为该组件声明了读访问。
    fn filtered_bytes<R>(
        &self,
        expected_world_id: WorldId,
        entity_ref: &FilteredEntityRef<'_, '_>,
        f: impl for<'a> FnOnce(&'a [u8]) -> R,
    ) -> Option<R> {
        if self.world_id != expected_world_id {
            return None;
        }
        let LocalKind::Dynamic { id, size, .. } = self.kind else {
            return None;
        };
        if size == 0 {
            return None;
        }
        let source = entity_ref.get_by_id(id)?;
        // SAFETY:
        // - `entity_ref` 只可能由本模块 `query` 子模块的封闭查询参数取得：构建查询时
        //   校验 WorldId，`readings*` 每次调用又核对运行时 WorldId 与活跃 schema Arc；
        //   `get_by_id` 只在 Bevy 确认已声明读访问且实体存在该组件时返回 `Some`；
        // - `LocalComponent` 与 schema 同属一个 World，组件布局大小/对齐与描述符一致；
        // - 切片长度恰为 `size`，对齐 1，只在闭包 `f` 本次调用期间存活且不可写，
        //   返回值 `R` 不携带该借用。
        let bytes = unsafe { std::slice::from_raw_parts(source.as_ptr(), size) };
        Some(f(bytes))
    }

    /// 在封闭查询系统内部读取原生身份组件；仅对 `query` 子模块开放。
    fn filtered_identity(
        &self,
        expected_world_id: WorldId,
        entity_ref: &FilteredEntityRef<'_, '_>,
    ) -> Option<StableEntityId> {
        if self.world_id != expected_world_id {
            return None;
        }
        let LocalKind::NativeIdentity { id } = self.kind else {
            return None;
        };
        if !entity_ref.contains_id(id) {
            return None;
        }
        entity_ref.get::<StableEntityId>().copied()
    }
}
