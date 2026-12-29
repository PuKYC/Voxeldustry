//! 通用准入票据与固定步生命周期。
//!
//! 准入表只保存请求的逻辑状态、代次和超时；不持有 `World`、坐标、回调或
//! 生成策略。调用方以稳定键登记请求，在提供者确认资源就绪后标记
//! [`AdmissionState::Ready`]，且只在提交阶段调用 [`AdmissionTable::admit`]。
//! 超时以固定步计数，不依赖墙钟，保证相同步数下的结果一致。

use std::collections::BTreeMap;

/// 一次请求的唯一标识。标识不复用，即使所属键之后重新发起请求。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AdmissionId(u64);

/// 请求代次，由全表单调发号器派生（等于本次 [`AdmissionId`]）。
/// 新票据严格递增，但不要求同一键的代次连续。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Generation(u64);

/// 准入票据。`key` 标识请求来源，`id` 标识一次具体请求，`generation`
/// 由全表单调发号器派生，用于拒绝迟到的旧票据。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AdmissionTicket<K> {
    pub key: K,
    pub id: AdmissionId,
    pub generation: Generation,
}

/// 请求生命周期。`Admitted`、`Rejected`、`Cancelled`、`TimedOut` 为终态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdmissionState {
    Pending,
    Ready,
    Admitted,
    Rejected,
    Cancelled,
    TimedOut,
}

impl AdmissionState {
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Admitted | Self::Rejected | Self::Cancelled | Self::TimedOut
        )
    }

    #[must_use]
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Pending | Self::Ready)
    }
}

#[derive(Debug)]
struct Slot {
    id: AdmissionId,
    state: AdmissionState,
    deadline: Option<u64>,
}

/// 键控准入表。键有序遍历，因此过期和清理顺序不依赖插入或哈希顺序。
#[derive(Debug)]
pub struct AdmissionTable<K> {
    slots: BTreeMap<K, Slot>,
    next_id: u64,
    tick: u64,
}

impl<K> Default for AdmissionTable<K> {
    fn default() -> Self {
        Self {
            slots: BTreeMap::new(),
            next_id: 0,
            tick: 0,
        }
    }
}

impl<K: Ord + Clone> AdmissionTable<K> {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 登记请求。同一键已有活动请求时返回 `Err` 和该活动票据；若旧请求已终态，
    /// 则分配新 ID 并以同一全表发号值作为新代次。
    pub fn request(
        &mut self,
        key: K,
        timeout_ticks: Option<u32>,
    ) -> Result<AdmissionTicket<K>, AdmissionTicket<K>> {
        if let Some(slot) = self.slots.get(&key) {
            if slot.state.is_active() {
                return Err(Self::ticket(key, slot));
            }
        }
        self.next_id = self.next_id.checked_add(1).expect("admission id overflow");
        let deadline = timeout_ticks.map(|ticks| self.tick.saturating_add(u64::from(ticks)));
        let slot = Slot {
            id: AdmissionId(self.next_id),
            state: AdmissionState::Pending,
            deadline,
        };
        let ticket = Self::ticket(key.clone(), &slot);
        self.slots.insert(key, slot);
        Ok(ticket)
    }

    /// 推进一个固定步，返回本步超时的票据（按键序）。超时同时覆盖
    /// `Pending` 与已就绪但尚未提交的 `Ready`。
    pub fn tick(&mut self) -> Vec<AdmissionTicket<K>> {
        self.tick = self.tick.saturating_add(1);
        let now = self.tick;
        let mut expired = Vec::new();
        for (key, slot) in &mut self.slots {
            if slot.state.is_active() && slot.deadline.is_some_and(|deadline| deadline <= now) {
                slot.state = AdmissionState::TimedOut;
                slot.deadline = None;
                expired.push(Self::ticket(key.clone(), slot));
            }
        }
        expired
    }

    /// 当前活动票据（`Pending` 或 `Ready`）。
    #[must_use]
    pub fn active_ticket(&self, key: &K) -> Option<AdmissionTicket<K>> {
        self.slots
            .get(key)
            .filter(|slot| slot.state.is_active())
            .map(|slot| Self::ticket(key.clone(), slot))
    }

    /// 当前表内槽位数量（含待清理的终态槽位）。
    #[must_use]
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    /// 当前表是否无任何槽位。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// 票据对应的当前状态；未知票据或旧代次返回 `None`。
    #[must_use]
    pub fn state(&self, ticket: &AdmissionTicket<K>) -> Option<AdmissionState> {
        self.slots
            .get(&ticket.key)
            .and_then(|slot| Self::matches(slot, ticket).then_some(slot.state))
    }

    /// 提供者确认所需数据已就绪：`Pending -> Ready`。
    pub fn mark_ready(&mut self, ticket: &AdmissionTicket<K>) -> bool {
        self.transition(ticket, AdmissionState::Pending, AdmissionState::Ready)
    }

    /// 提交成功：`Ready -> Admitted`。
    pub fn admit(&mut self, ticket: &AdmissionTicket<K>) -> bool {
        self.transition(ticket, AdmissionState::Ready, AdmissionState::Admitted)
    }

    /// 拒绝请求：活动状态 -> `Rejected`。
    pub fn reject(&mut self, ticket: &AdmissionTicket<K>) -> bool {
        let Some(slot) = self.current_mut(ticket) else {
            return false;
        };
        if !slot.state.is_active() {
            return false;
        }
        slot.state = AdmissionState::Rejected;
        slot.deadline = None;
        true
    }

    /// 取消请求：活动状态 -> `Cancelled`。
    pub fn cancel(&mut self, ticket: &AdmissionTicket<K>) -> bool {
        let Some(slot) = self.current_mut(ticket) else {
            return false;
        };
        if !slot.state.is_active() {
            return false;
        }
        slot.state = AdmissionState::Cancelled;
        slot.deadline = None;
        true
    }

    /// 清理终态槽位，释放键占用。活动票据不会被移除。
    pub fn remove(&mut self, ticket: &AdmissionTicket<K>) -> bool {
        let Some(slot) = self.slots.get(&ticket.key) else {
            return false;
        };
        if !Self::matches(slot, ticket) || !slot.state.is_terminal() {
            return false;
        }
        self.slots.remove(&ticket.key);
        true
    }

    fn ticket(key: K, slot: &Slot) -> AdmissionTicket<K> {
        AdmissionTicket {
            key,
            id: slot.id,
            generation: Generation(slot.id.0),
        }
    }

    fn matches(slot: &Slot, ticket: &AdmissionTicket<K>) -> bool {
        slot.id == ticket.id && ticket.generation == Generation(slot.id.0)
    }

    fn current_mut(&mut self, ticket: &AdmissionTicket<K>) -> Option<&mut Slot> {
        self.slots
            .get_mut(&ticket.key)
            .filter(|slot| Self::matches(slot, ticket))
    }

    fn transition(
        &mut self,
        ticket: &AdmissionTicket<K>,
        from: AdmissionState,
        to: AdmissionState,
    ) -> bool {
        let Some(slot) = self.current_mut(ticket) else {
            return false;
        };
        if slot.state != from {
            return false;
        }
        slot.state = to;
        if to.is_terminal() {
            slot.deadline = None;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_ready_admit_lifecycle() {
        let mut table = AdmissionTable::<u32>::new();
        let ticket = table.request(7, None).unwrap();
        assert_eq!(table.state(&ticket), Some(AdmissionState::Pending));
        assert!(!table.admit(&ticket), "cannot admit before ready");
        assert!(table.mark_ready(&ticket));
        assert_eq!(table.state(&ticket), Some(AdmissionState::Ready));
        assert!(table.admit(&ticket));
        assert_eq!(table.state(&ticket), Some(AdmissionState::Admitted));
        assert!(!table.cancel(&ticket));
        assert!(table.remove(&ticket));
        assert_eq!(table.state(&ticket), None);
    }

    #[test]
    fn duplicate_active_request_returns_same_ticket_and_new_generation_after_cleanup() {
        let mut table = AdmissionTable::<u32>::new();
        let first = table.request(1, None).unwrap();
        assert_eq!(table.request(1, None), Err(first));
        assert!(table.cancel(&first));
        assert!(table.remove(&first));
        assert!(table.is_empty());
        let other_key = table.request(2, None).unwrap();
        assert!(other_key.generation > first.generation);
        assert!(table.cancel(&other_key));
        assert!(table.remove(&other_key));
        let second = table.request(1, None).unwrap();
        assert!(second.id > first.id && second.id > other_key.id);
        assert!(second.generation > first.generation);
        assert!(second.generation > other_key.generation);
        assert_eq!(table.state(&first), None);
        assert!(
            !table.mark_ready(&first),
            "stale generation must be ignored"
        );
        assert!(!table.cancel(&first), "stale generation cannot cancel");
        assert!(
            !table.admit(&first),
            "delayed ready cannot admit stale ticket"
        );
        assert!(
            !table.reject(&first),
            "delayed rejection cannot touch new slot"
        );
        assert!(!table.remove(&first));
        assert!(table.mark_ready(&second));
        assert!(table.admit(&second));
    }

    #[test]
    fn timeout_counts_fixed_ticks_and_rejects_late_ready() {
        let mut table = AdmissionTable::<u32>::new();
        let pending = table.request(2, Some(2)).unwrap();
        let ready = table.request(1, Some(2)).unwrap();
        let no_timeout = table.request(3, None).unwrap();
        assert!(table.mark_ready(&ready));
        assert!(table.tick().is_empty());
        let expired = table.tick();
        assert_eq!(
            expired,
            vec![ready, pending],
            "expired tickets are key ordered"
        );
        assert_eq!(table.state(&pending), Some(AdmissionState::TimedOut));
        assert_eq!(table.state(&ready), Some(AdmissionState::TimedOut));
        assert!(!table.mark_ready(&pending));
        assert!(!table.admit(&ready));
        assert!(table.tick().is_empty());
        assert_eq!(table.state(&no_timeout), Some(AdmissionState::Pending));
        assert!(table.cancel(&no_timeout));
    }

    #[test]
    fn remove_only_accepts_matching_terminal_ticket() {
        let mut table = AdmissionTable::<u32>::new();
        let active = table.request(4, None).unwrap();
        assert!(!table.remove(&active));
        assert!(table.reject(&active));
        let replacement = table.request(4, None).unwrap();
        assert!(!table.remove(&replacement));
        assert!(table.cancel(&replacement));
        assert!(
            !table.remove(&active),
            "old ticket cannot remove replacement"
        );
        assert!(table.remove(&replacement));
    }

    #[test]
    fn removing_cancelled_keys_leaves_no_slots() {
        let mut table = AdmissionTable::<u32>::new();
        for key in 0..256 {
            let ticket = table.request(key, None).unwrap();
            assert!(table.cancel(&ticket));
            assert!(table.remove(&ticket));
        }
        assert!(table.is_empty());
        assert_eq!(table.len(), 0);
    }
}
