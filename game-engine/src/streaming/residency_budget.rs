//! 通用驻留字节预算：可延后新工作的准入与确定性用量统计。
//!
//! - 权威 `used_bytes` 只由调用方给出**可确定、可复现**的逻辑载荷字节
//!   （例如提案记录、缓存记录、已卸载编辑载荷的精确和）。调用方按增量或
//!   绝对值同步，本模块不扫描业务大表，也不读取 RSS、墙钟或线程完工顺序；
//!   相同状态得到相同准入结果。
//! - `estimate_bytes` 仅作诊断（例如体素 interner 的 `estimated_total_bytes`，
//!   包含节点池预分配与内部结构开销）。它在代码中明确标为估算，**不是**
//!   精确内存，**不是** RSS，也不参与准入。
//! - `max_bytes == usize::MAX` 表示不限制（默认保持既有行为）；达到上限后
//!   调用方只应抑制可延后新工作，已接纳任务结算、卸载/取消、已加载数据与
//!   读失败诊断不得被本预算阻断。

use bevy::prelude::Resource;

/// 驻留字节预算上限。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResidencyBudgetLimits {
    /// 新工作准入阈值；已接纳的任务仍可完成。`usize::MAX` 表示不限制。
    pub max_bytes: usize,
}

impl ResidencyBudgetLimits {
    /// 构造预算上限。
    #[must_use]
    pub const fn new(max_bytes: usize) -> Self {
        Self { max_bytes }
    }
}

impl Default for ResidencyBudgetLimits {
    fn default() -> Self {
        Self::new(usize::MAX)
    }
}

/// 驻留字节预算统计与背压诊断。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResidencyBudgetDiagnostics {
    /// 当前配置的权威字节上限（`usize::MAX` 表示不限制）。
    pub max_bytes: usize,
    /// 当前权威确定性逻辑载荷字节（用于准入）。
    pub used_bytes: usize,
    /// 仅诊断估算字节（如 interner 节点池估算，含预分配；不是精确值/RSS，不参与准入）。
    pub estimate_bytes: usize,
    /// 历史最高权威确定性逻辑载荷字节。
    pub peak_used_bytes: usize,
    /// 被准入的可延后新工作累计次数。
    pub admitted: u64,
    /// 因达到预算被延后的可延后新工作累计次数。
    pub deferred: u64,
    /// 触发预算限制的累计次数（含延后与缓存保留被拒）。
    pub limit_hits: u64,
}

impl Default for ResidencyBudgetDiagnostics {
    fn default() -> Self {
        Self {
            max_bytes: ResidencyBudgetLimits::default().max_bytes,
            used_bytes: 0,
            estimate_bytes: 0,
            peak_used_bytes: 0,
            admitted: 0,
            deferred: 0,
            limit_hits: 0,
        }
    }
}

/// 可复用驻留字节预算记账器。
#[derive(Resource, Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResidencyBudget {
    limits: ResidencyBudgetLimits,
    diagnostics: ResidencyBudgetDiagnostics,
}

impl ResidencyBudget {
    /// 按上限新建预算，用量为 0。
    #[must_use]
    pub fn new(limits: ResidencyBudgetLimits) -> Self {
        Self {
            limits,
            diagnostics: ResidencyBudgetDiagnostics {
                max_bytes: limits.max_bytes,
                ..ResidencyBudgetDiagnostics::default()
            },
        }
    }

    /// 当前限制。
    #[must_use]
    pub const fn limits(&self) -> ResidencyBudgetLimits {
        self.limits
    }

    /// 当前统计快照。
    #[must_use]
    pub const fn diagnostics(&self) -> ResidencyBudgetDiagnostics {
        self.diagnostics
    }

    /// 更新上限，保留已累计计数。
    pub fn set_limits(&mut self, limits: ResidencyBudgetLimits) {
        self.limits = limits;
        self.diagnostics.max_bytes = limits.max_bytes;
    }

    /// 同步当前权威确定性字节与仅诊断估算字节；不改变累计计数。
    ///
    /// `used_bytes` 允许随卸载/取消回落，从而恢复准入资格；`estimate_bytes`
    /// 绝不参与准入判断。
    pub fn observe(&mut self, used_bytes: usize, estimate_bytes: usize) {
        self.diagnostics.used_bytes = used_bytes;
        self.diagnostics.estimate_bytes = estimate_bytes;
        self.diagnostics.peak_used_bytes = self.diagnostics.peak_used_bytes.max(used_bytes);
    }

    /// 当前是否还能接纳可延后新工作：达到或超过上限即抑制。
    #[must_use]
    pub fn can_admit(&self) -> bool {
        self.diagnostics.used_bytes < self.limits.max_bytes
    }

    /// 在当前用量上再增加 `additional_bytes` 后是否仍在预算内。
    ///
    /// 达到上限同样抑制；累加溢出按超预算处理，不回绕。
    #[must_use]
    pub fn can_admit_bytes(&self, additional_bytes: usize) -> bool {
        self.can_admit()
            && self
                .diagnostics
                .used_bytes
                .checked_add(additional_bytes)
                .is_some_and(|total| total <= self.limits.max_bytes)
    }

    /// 尝试准入一个可延后新工作；失败时记入延后与触限计数。
    pub fn try_admit(&mut self) -> bool {
        if self.can_admit() {
            self.note_admitted();
            true
        } else {
            self.note_deferred();
            false
        }
    }

    /// 记录一个已被接纳的新工作。
    pub fn note_admitted(&mut self) {
        self.diagnostics.admitted = self.diagnostics.admitted.saturating_add(1);
    }

    /// 记录一个因预算被延后/拒绝的新工作。
    pub fn note_deferred(&mut self) {
        self.diagnostics.deferred = self.diagnostics.deferred.saturating_add(1);
        self.diagnostics.limit_hits = self.diagnostics.limit_hits.saturating_add(1);
    }
}

impl Default for ResidencyBudget {
    fn default() -> Self {
        Self::new(ResidencyBudgetLimits::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limit_rejects_at_or_over_and_recovers_below() {
        let mut budget = ResidencyBudget::new(ResidencyBudgetLimits::new(10));
        assert!(budget.try_admit());
        budget.observe(9, 9999);
        assert!(budget.can_admit());
        assert!(budget.try_admit());
        budget.observe(10, 0);
        assert!(!budget.can_admit(), "达到上限必须抑制可延后新工作");
        assert!(!budget.try_admit());
        budget.observe(0, 9999);
        assert!(budget.can_admit(), "用量回落后必须恢复准入");
        assert!(budget.try_admit());

        let diagnostics = budget.diagnostics();
        assert_eq!(diagnostics.max_bytes, 10);
        assert_eq!(diagnostics.used_bytes, 0);
        assert_eq!(diagnostics.peak_used_bytes, 10);
        assert_eq!(diagnostics.admitted, 3);
        assert_eq!(diagnostics.deferred, 1);
        assert_eq!(diagnostics.limit_hits, 1);
    }

    #[test]
    fn diagnostic_estimate_never_grants_or_blocks_admission() {
        let mut low_estimate = ResidencyBudget::new(ResidencyBudgetLimits::new(4));
        low_estimate.observe(0, 0);
        assert!(low_estimate.can_admit());
        let mut huge_estimate = ResidencyBudget::new(ResidencyBudgetLimits::new(4));
        huge_estimate.observe(0, usize::MAX);
        assert!(
            huge_estimate.can_admit(),
            "估算字节只做诊断，不得影响权威准入"
        );
        huge_estimate.observe(4, 0);
        assert!(!huge_estimate.can_admit());
    }

    #[test]
    fn additional_bytes_overflow_is_backpressure_and_unlimited_allows() {
        let mut budget = ResidencyBudget::new(ResidencyBudgetLimits::new(usize::MAX));
        budget.observe(usize::MAX, 0);
        assert!(
            !budget.can_admit(),
            "默认不限制也按确定逻辑边界处理极端用量"
        );
        let mut budget = ResidencyBudget::new(ResidencyBudgetLimits::new(4));
        budget.observe(3, 0);
        assert!(budget.can_admit_bytes(1));
        assert!(!budget.can_admit_bytes(2));
        budget.observe(usize::MAX - 1, 0);
        assert!(!budget.can_admit_bytes(2), "累加溢出按超预算拒绝");
    }

    #[test]
    fn default_is_unbounded() {
        let mut budget = ResidencyBudget::default();
        assert_eq!(ResidencyBudgetDiagnostics::default(), budget.diagnostics());
        assert_eq!(budget.limits().max_bytes, usize::MAX);
        budget.observe(1 << 40, 0);
        assert!(budget.can_admit());
        assert!(budget.try_admit());
    }
}
