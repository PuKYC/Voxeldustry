//! 体素区块内容态：只定义具体内容态与合法迁移策略，通用状态机在
//! [`crate::streaming::KeyedStateTable`]。
//!
//! 内容态只允许单向推进 `Unloaded -> Undetermined -> Determined`；回到
//! `Unloaded` 必须走 `cancel` + `reset`。已定稿槽在驻留生命周期安全结束后由
//! 通用 `KeyedStateTable::retire` 显式移除（缺键读到的仍是默认 `Unloaded`）。
//! 调度进度（`WorkState`）与内容态互不影响。

use crate::streaming::ContentState;

/// 内容态：区块内容走到哪一步。
///
/// - `Unloaded`：无数据（初始）；
/// - `Undetermined`：只有物体提案，没有体素；
/// - `Determined`：提案已裁决，体素已生成（整块内容定稿）。
///
/// 排序按推进顺序（`Unloaded < Undetermined < Determined`），见 `Self::rank`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GenState {
    /// 未加载：没有任何数据。
    #[default]
    Unloaded,
    /// 未确定：有提案（类型、原点、范围、权重），体素还没生成。
    Undetermined,
    /// 已确定：裁决完成、体素已生成，内容定稿。
    Determined,
}

impl GenState {
    /// 推进序号（`Unloaded = 0`、`Undetermined = 1`、`Determined = 2`）。
    ///
    /// 序只用于判定“单向推进”，不参与生成判定。
    #[must_use]
    pub const fn rank(self) -> u8 {
        match self {
            Self::Unloaded => 0,
            Self::Undetermined => 1,
            Self::Determined => 2,
        }
    }
}

impl ContentState for GenState {
    fn rank(self) -> u8 {
        GenState::rank(self)
    }

    fn rollback(self) -> Option<Self> {
        // 只有提案态可回退；已定稿的体素可能已经存档，不能当半成品丢掉。
        (self == Self::Undetermined).then_some(Self::Unloaded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::streaming::{KeyedStateTable, StateError, WorkState};

    type GenStates = KeyedStateTable<(u32, i32), GenState>;

    #[test]
    fn gen_state_policy_is_one_way_and_rolls_back_only_proposal() {
        let key = (1, 0);
        let mut table = GenStates::new();
        assert_eq!(table.advance(key, GenState::Undetermined), Ok(true));
        assert_eq!(table.content_state(key), GenState::Undetermined);
        assert_eq!(
            table.advance(key, GenState::Unloaded),
            Err(StateError::BackwardTransition {
                from: GenState::Undetermined,
                to: GenState::Unloaded,
            })
        );
        assert_eq!(
            table.content_state(key),
            GenState::Undetermined,
            "反向推进被拒绝后保持原状"
        );
        assert_eq!(table.reset(key), Ok(true));
        assert_eq!(table.content_state(key), GenState::Unloaded);

        assert!(table.advance(key, GenState::Determined).unwrap());
        assert_eq!(
            GenState::rollback(GenState::Determined),
            None,
            "已确定的内容不能被回退"
        );

        assert_eq!(table.enqueue(key), Ok(true));
        assert!(table.cancel(key));
        assert_eq!(table.reset(key), Ok(true));
        assert_eq!(table.content_state(key), GenState::Determined);
        assert_eq!(table.work_state(key), WorkState::Idle);

        let proposal_key = (1, 1);
        assert_eq!(
            table.advance(proposal_key, GenState::Undetermined),
            Ok(true)
        );
        assert_eq!(table.enqueue(proposal_key), Ok(true));
        assert!(table.cancel(proposal_key));
        assert_eq!(table.reset(proposal_key), Ok(true));
        assert_eq!(table.content_state(proposal_key), GenState::Unloaded);
    }
}
