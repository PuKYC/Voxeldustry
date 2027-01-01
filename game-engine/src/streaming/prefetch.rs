//! 通用预取预算：一批唯一预取项的硬上限、保留结果字节预算、背压与诊断。
//!
//! 本模块只做纯记账，不调度任务、不保存待处理/运行状态，也不复制
//! [`crate::streaming::KeyedStateTable`] 的调度状态机：
//!
//! - 调用方负责按稳定键序去重并**保留所有原请求**；被拒绝的项只是不进入
//!   本批并行预取/缓存，稍后仍由调用方按原顺序按需计算，不得丢失；
//! - [`PrefetchBudget::admit_item`] 限制本批唯一预取项硬上限，超限返回
//!   `false`（背压）；
//! - [`PrefetchBudget::retain_result`] 按调用方声明的结果字节限制保留；累加
//!   用 `checked_add`，溢出按超预算拒绝（不回绕、不 panic）；
//! - `used_bytes` 由调用方用已占用的保留字节初始化；它只统计调用方声明的
//!   记录载荷，不含容器、分配器与其它驻留内存开销，也不承诺整体内存上限。
//!
//! 决策完全由整数比较决定，不依赖哈希、墙钟或线程完工顺序。

/// 预取硬上限：一批最多接收多少唯一预取项、保留多少结果字节。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PrefetchLimits {
    /// 本批唯一预取项的硬上限；超出的项留给调用方按需计算。
    pub max_items: usize,
    /// 预取/缓存结果保留的字节硬上限；超出的结果不保留、按需重算。
    pub max_bytes: usize,
}

impl PrefetchLimits {
    /// 构造上限。
    #[must_use]
    pub const fn new(max_items: usize, max_bytes: usize) -> Self {
        Self {
            max_items,
            max_bytes,
        }
    }
}

/// 预取预算背压与用量诊断。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PrefetchDiagnostics {
    /// 已接收的唯一预取请求数。
    pub admitted_items: usize,
    /// 已按字节预算保留的结果数。
    pub retained_results: usize,
    /// 因唯一项硬上限被拒的请求数。
    pub deferred_items: usize,
    /// 因字节预算（含累加溢出）被拒保留的结果数。
    pub deferred_results: usize,
    /// 当前已占用的保留字节（含初始化时传入的既有占用）。
    pub used_bytes: usize,
    /// 被拒结果声明的字节总数（饱和累加，仅作诊断）。
    pub deferred_bytes: usize,
    /// 触发唯一项硬上限的累计次数。
    pub item_limit_hits: u64,
    /// 触发字节预算（含溢出）的累计次数。
    pub byte_limit_hits: u64,
}

/// 一批预取的硬上限、背压与诊断记账器。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PrefetchBudget {
    limits: PrefetchLimits,
    diagnostics: PrefetchDiagnostics,
}

impl PrefetchBudget {
    /// 新建预算：已占用字节为 0。
    #[must_use]
    pub fn new(limits: PrefetchLimits) -> Self {
        Self::with_used_bytes(limits, 0)
    }

    /// 新建预算，并带上调用方已有的保留字节占用（例如缓存当前载荷字节）。
    #[must_use]
    pub fn with_used_bytes(limits: PrefetchLimits, used_bytes: usize) -> Self {
        Self {
            limits,
            diagnostics: PrefetchDiagnostics {
                used_bytes,
                ..PrefetchDiagnostics::default()
            },
        }
    }

    /// 本次预算的限制。
    #[must_use]
    pub const fn limits(&self) -> PrefetchLimits {
        self.limits
    }

    /// 当前诊断快照。
    #[must_use]
    pub const fn diagnostics(&self) -> PrefetchDiagnostics {
        self.diagnostics
    }

    /// 尝试接收一个唯一预取请求；撞上项数硬上限时背压返回 `false`。
    pub fn admit_item(&mut self) -> bool {
        if self.diagnostics.admitted_items < self.limits.max_items {
            self.diagnostics.admitted_items = self.diagnostics.admitted_items.saturating_add(1);
            true
        } else {
            self.diagnostics.deferred_items = self.diagnostics.deferred_items.saturating_add(1);
            self.diagnostics.item_limit_hits = self.diagnostics.item_limit_hits.saturating_add(1);
            false
        }
    }

    /// 尝试保留一个预取/缓存结果（`bytes` 为调用方声明的载荷字节）。
    ///
    /// 超过字节预算或 `used_bytes + bytes` 溢出时返回 `false`（背压），已用
    /// 字节保持不变；调用方仍须使用本次结果，只是不把它保留进缓存。
    pub fn retain_result(&mut self, bytes: usize) -> bool {
        let fits = self
            .diagnostics
            .used_bytes
            .checked_add(bytes)
            .is_some_and(|total| total <= self.limits.max_bytes);
        if fits {
            self.diagnostics.used_bytes += bytes;
            self.diagnostics.retained_results = self.diagnostics.retained_results.saturating_add(1);
            true
        } else {
            self.diagnostics.deferred_results = self.diagnostics.deferred_results.saturating_add(1);
            self.diagnostics.deferred_bytes = self.diagnostics.deferred_bytes.saturating_add(bytes);
            self.diagnostics.byte_limit_hits = self.diagnostics.byte_limit_hits.saturating_add(1);
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn item_and_byte_caps_are_hard_boundaries() {
        let mut budget = PrefetchBudget::with_used_bytes(PrefetchLimits::new(2, 10), 4);
        assert!(budget.admit_item());
        assert!(budget.admit_item());
        assert!(!budget.admit_item(), "超过唯一项硬上限必须背压");
        assert!(budget.retain_result(6), "恰好填满字节预算仍允许");
        assert!(!budget.retain_result(1), "超过字节预算必须拒绝");
        let diagnostics = budget.diagnostics();
        assert_eq!(diagnostics.admitted_items, 2);
        assert_eq!(diagnostics.deferred_items, 1);
        assert_eq!(diagnostics.item_limit_hits, 1);
        assert_eq!(diagnostics.retained_results, 1);
        assert_eq!(diagnostics.used_bytes, 10);
        assert_eq!(diagnostics.deferred_results, 1);
        assert_eq!(diagnostics.deferred_bytes, 1);
        assert_eq!(diagnostics.byte_limit_hits, 1);
    }

    #[test]
    fn byte_overflow_is_backpressure_not_wraparound() {
        let mut budget =
            PrefetchBudget::with_used_bytes(PrefetchLimits::new(1, usize::MAX), usize::MAX - 1);
        assert!(budget.admit_item());
        assert!(budget.retain_result(1), "恰好补到 usize::MAX 必须允许");
        assert_eq!(budget.diagnostics().used_bytes, usize::MAX);
        assert!(!budget.retain_result(1), "再累加会溢出，必须拒绝");
        let diagnostics = budget.diagnostics();
        assert_eq!(diagnostics.used_bytes, usize::MAX, "拒绝后不得回绕");
        assert_eq!(diagnostics.deferred_results, 1);
        assert_eq!(diagnostics.deferred_bytes, 1);
        assert_eq!(diagnostics.byte_limit_hits, 1);
    }

    #[test]
    fn zero_limits_and_over_budget_usage_reject_without_panicking() {
        let mut zero = PrefetchBudget::new(PrefetchLimits::new(0, 0));
        assert!(!zero.admit_item());
        assert!(zero.retain_result(0), "零字节结果不占预算");
        assert!(!zero.retain_result(1));
        assert_eq!(zero.diagnostics().item_limit_hits, 1);
        assert_eq!(zero.diagnostics().byte_limit_hits, 1);

        let mut over = PrefetchBudget::with_used_bytes(PrefetchLimits::new(1, 4), 5);
        assert!(!over.retain_result(0), "已有占用已超预算时不再保留");
        assert_eq!(over.diagnostics().used_bytes, 5);
    }
}
