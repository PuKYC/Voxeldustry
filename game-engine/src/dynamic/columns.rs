//! Bevy ECS 0.19.1 动态组件列读取适配：普通查询不读取列，仅在
//! `contiguous_iter` 提供的密集整表块中按字节列访问。

use bevy::ecs::archetype::Archetype;
use bevy::ecs::change_detection::Tick;
use bevy::ecs::component::{ComponentId, Components};
use bevy::ecs::entity::{Entities, Entity};
use bevy::ecs::query::{
    Access, ArchetypeQueryData, ContiguousQueryData, EcsAccessType, FilteredAccess, IterQueryData,
    QueryData, ReadOnlyQueryData, WorldQuery,
};
use bevy::ecs::storage::{Table, TableRow};
use bevy::ecs::world::unsafe_world_cell::UnsafeWorldCell;
use bevy::ecs::world::{FilteredEntityRef, World, WorldId};

use super::{LocalComponent, LocalKind};

/// 动态组件列的只读查询数据标记。
///
/// 普通 `fetch` 不读取任何列，仅返回 `()`；列字节只在同时声明了对应读访问且
/// Bevy 以密集整表调用 [`ContiguousQueryData::fetch_contiguous`] 时由
/// [`Chunk::column`] 暴露。
pub(super) struct DynamicColumns;

/// `contiguous_iter` 返回的单个密集表块。
pub(super) struct Chunk<'w, 's> {
    table: Option<&'w Table>,
    first_row: Option<TableRow>,
    world_id: WorldId,
    access: &'s Access,
}

impl<'w> Chunk<'w, '_> {
    /// 返回动态组件的完整列字节及行宽。
    ///
    /// 仅当该组件属于同一 `World`、为动态组件、当前查询状态声明了读访问、
    /// 表非空且包含该组件列时返回 `Some`；任何缺失或长度溢出均返回 `None`。
    pub(super) fn column(&self, local: LocalComponent) -> Option<(&'w [u8], usize)> {
        if local.world_id != self.world_id {
            return None;
        }
        let LocalKind::Dynamic { id, size, .. } = local.kind else {
            return None;
        };
        if size == 0 || !self.access.has_read(id) {
            return None;
        }
        let table = self.table?;
        let column = table.get_column(id)?;
        let rows = table.entity_count() as usize;
        let total = rows.checked_mul(size)?;
        if total == 0 || total > isize::MAX as usize {
            return None;
        }

        let first_row = self.first_row?;

        // SAFETY:
        // - 表非空，故行 0 在 `[0, len)` 内；`get_data_unchecked` 仅解引用首行；
        // - `column` 来自当前非空表的 `id` 列，动态组件均为表存储、对齐 1，
        //   列分配连续存储 `rows * size` 字节且已全部初始化；
        // - 本块来自 `contiguous_iter`，Bevy 保证密集整表且对 `id` 声明了只读访问
        //   （`access.has_read(id)`），不存在同时可变访问；
        // - `total` 已做检查乘法并确认不超过 `isize::MAX`，长度恰为整列字节数；
        // - 返回切片与表同生命周期 `'w`，只读且不携带可变句柄。
        let first = unsafe { column.get_data_unchecked(first_row) };
        let bytes = unsafe { std::slice::from_raw_parts(first.as_ptr() as *const u8, total) };
        Some((bytes, size))
    }
}

// SAFETY: 仅声明/读取 `State = Access` 中的组件访问；`fetch` 不访问组件，
// `fetch_contiguous` 仅在 `contiguous_iter` 的密集整表上返回只读列视图。
unsafe impl WorldQuery for DynamicColumns {
    type Fetch<'w> = (WorldId, Option<&'w Table>, &'w Entities);
    type State = Access;

    fn shrink_fetch<'wlong: 'wshort, 'wshort>(fetch: Self::Fetch<'wlong>) -> Self::Fetch<'wshort> {
        fetch
    }

    unsafe fn init_fetch<'w, 's>(
        world: UnsafeWorldCell<'w>,
        _state: &'s Self::State,
        _last_run: Tick,
        _this_run: Tick,
    ) -> Self::Fetch<'w> {
        (world.id(), None, world.entities())
    }

    const IS_DENSE: bool = true;

    unsafe fn set_archetype<'w, 's>(
        fetch: &mut Self::Fetch<'w>,
        _state: &'s Self::State,
        _archetype: &'w Archetype,
        _table: &'w Table,
    ) {
        // 普通/原型迭代不暴露列；只有 `contiguous_iter` 的 `set_table` 提供表。
        fetch.1 = None;
    }

    unsafe fn set_table<'w, 's>(
        fetch: &mut Self::Fetch<'w>,
        _state: &'s Self::State,
        table: &'w Table,
    ) {
        fetch.1 = Some(table);
    }

    fn update_component_access(state: &Self::State, access: &mut FilteredAccess) {
        <FilteredEntityRef<'static, 'static> as WorldQuery>::update_component_access(state, access);
    }

    fn init_state(world: &mut World) -> Self::State {
        <FilteredEntityRef<'static, 'static> as WorldQuery>::init_state(world)
    }

    fn get_state(components: &Components) -> Option<Self::State> {
        <FilteredEntityRef<'static, 'static> as WorldQuery>::get_state(components)
    }

    fn matches_component_set(
        state: &Self::State,
        set_contains_id: &impl Fn(ComponentId) -> bool,
    ) -> bool {
        <FilteredEntityRef<'static, 'static> as WorldQuery>::matches_component_set(
            state,
            set_contains_id,
        )
    }
}

// SAFETY: `ReadOnly = Self`，访问仅限于 `State = Access` 声明的只读访问，
// 且匹配集合与 `Self::ReadOnly` 相同；`IS_READ_ONLY` 为 `true`。
unsafe impl QueryData for DynamicColumns {
    const IS_READ_ONLY: bool = true;
    const IS_ARCHETYPAL: bool = true;
    type ReadOnly = Self;
    type Item<'w, 's> = ();

    fn shrink<'wlong: 'wshort, 'wshort, 's>(
        item: Self::Item<'wlong, 's>,
    ) -> Self::Item<'wshort, 's> {
        item
    }

    fn provide_extra_access(
        state: &mut Self::State,
        access: &mut Access,
        available_access: &Access,
    ) {
        <FilteredEntityRef<'static, 'static> as QueryData>::provide_extra_access(
            state,
            access,
            available_access,
        );
    }

    unsafe fn fetch<'w, 's>(
        _state: &'s Self::State,
        _fetch: &mut Self::Fetch<'w>,
        _entity: Entity,
        _table_row: TableRow,
    ) -> Option<Self::Item<'w, 's>> {
        Some(())
    }

    fn iter_access(state: &Self::State) -> impl Iterator<Item = EcsAccessType<'_>> {
        <FilteredEntityRef<'static, 'static> as QueryData>::iter_access(state)
    }
}

// SAFETY: 只读且 `fetch` 无组件访问；列块只读且不与其他实体访问冲突。
unsafe impl IterQueryData for DynamicColumns {}

// SAFETY: 仅声明只读访问，`ReadOnly = Self`。
unsafe impl ReadOnlyQueryData for DynamicColumns {}

// `IS_ARCHETYPAL = true` 且 `fetch` 恒返回 `Some`。
impl ArchetypeQueryData for DynamicColumns {}

impl ContiguousQueryData for DynamicColumns {
    type Contiguous<'w, 's> = Chunk<'w, 's>;

    unsafe fn fetch_contiguous<'w, 's>(
        state: &'s Self::State,
        fetch: &mut Self::Fetch<'w>,
        entities: &'w [Entity],
    ) -> Self::Contiguous<'w, 's> {
        let world_id = fetch.0;
        let table = fetch.1.filter(|table| {
            let table_entities = table.entities();
            table_entities.len() == entities.len()
                && core::ptr::eq(table_entities.as_ptr(), entities.as_ptr())
        });
        // 每表仅查一次实体位置，由 Bevy 提供合法 TableRow，避免依赖行号内部编码。
        let first_row = entities
            .first()
            .and_then(|&id| fetch.2.get_spawned(id).ok())
            .map(|location| location.table_row)
            .filter(|row| row.index() == 0);
        Chunk {
            table,
            first_row,
            world_id,
            access: state,
        }
    }
}
