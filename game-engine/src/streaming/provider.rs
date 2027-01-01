//! 通用流式加载提供者契约：与坐标、体素、存档格式无关。
//!
//! [`StreamProvider`] 只回答“这个键现在能不能加载到内容”：命中、明确缺失、仍在
//! 等待，或显式错误（损坏 / 读取失败）。损坏与失败都不得被调用方当成缺失回退
//! 生成。

use std::path::PathBuf;

/// 一次分区加载查询的结果契约。
///
/// - [`LoadResult::Hit`]：拿到已保存内容，成功应用后调用
///   [`StreamProvider::commit`] 让提供者移除待交付项；
/// - [`LoadResult::Miss`]：**明确**没有已保存内容，允许调用方按生成计划产出；
/// - [`LoadResult::Pending`]：结果未就绪，调用方保留请求稍后再问；
/// - [`LoadResult::Corrupt`] / [`LoadResult::Failed`]：显式错误，必须保留诊断，
///   绝不回退生成或覆盖原数据。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoadResult<T> {
    /// 命中：返回已保存内容。
    Hit(T),
    /// 已确认缺失：允许按生成计划产出。
    Miss,
    /// 仍在等待结果：保留请求，下一轮再查。
    Pending,
    /// 数据损坏，无法安全解码。
    Corrupt {
        /// 损坏数据涉及的路径（内存来源可为空）。
        path: PathBuf,
        /// 人类可读原因。
        reason: String,
    },
    /// 读取失败、超时或其他显式错误。
    Failed {
        /// 失败涉及的路径（内存来源可为空）。
        path: PathBuf,
        /// 人类可读原因。
        reason: String,
    },
}

impl<T> LoadResult<T> {
    /// 是否仍在等待结果。
    #[must_use]
    pub fn is_pending(&self) -> bool {
        matches!(self, Self::Pending)
    }

    /// 是否是显式错误（损坏或读取失败），不得回退生成。
    #[must_use]
    pub fn is_failed(&self) -> bool {
        matches!(self, Self::Corrupt { .. } | Self::Failed { .. })
    }

    /// 命中时借出内容，其余返回 `None`。
    #[must_use]
    pub fn record(&self) -> Option<&T> {
        match self {
            Self::Hit(record) => Some(record),
            Self::Miss | Self::Pending | Self::Corrupt { .. } | Self::Failed { .. } => None,
        }
    }
}

/// 通用流式加载提供者：按键查询已保存内容。
///
/// 默认 [`commit`](StreamProvider::commit) 为空操作，适合只读来源；持有待交付
/// 数据的提供者应在调用方成功接纳 [`LoadResult::Hit`] 后于 `commit` 中移除该键，
/// 失败时保留原数据。
pub trait StreamProvider<K>: Send + Sync {
    /// 命中的内容类型。
    type Output;

    /// 查询键对应的加载结果。
    fn load(&self, key: K) -> LoadResult<Self::Output>;

    /// 命中内容已被调用方成功接纳；默认无需清理。
    fn commit(&mut self, _key: K) {}
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use super::*;

    /// 非体素键/值：字符串键映射到整数分区。
    struct ScriptedProvider {
        answers: BTreeMap<String, LoadResult<u32>>,
        committed: Mutex<Vec<String>>,
    }

    impl ScriptedProvider {
        fn new(answers: impl IntoIterator<Item = (&'static str, LoadResult<u32>)>) -> Self {
            Self {
                answers: answers
                    .into_iter()
                    .map(|(key, result)| (key.to_string(), result))
                    .collect(),
                committed: Mutex::new(Vec::new()),
            }
        }
    }

    impl StreamProvider<String> for ScriptedProvider {
        type Output = u32;

        fn load(&self, key: String) -> LoadResult<u32> {
            self.answers.get(&key).cloned().unwrap_or(LoadResult::Miss)
        }

        fn commit(&mut self, key: String) {
            self.committed.lock().expect("committed 锁未毒化").push(key);
        }
    }

    #[test]
    fn non_voxel_provider_distinguishes_every_load_outcome() {
        let corrupt_path = PathBuf::from("partition-a.bin");
        let failed_path = PathBuf::from("partition-b.bin");
        let mut provider = ScriptedProvider::new([
            ("hit", LoadResult::Hit(42)),
            ("pending", LoadResult::Pending),
            (
                "corrupt",
                LoadResult::Corrupt {
                    path: corrupt_path.clone(),
                    reason: "bad digest".to_string(),
                },
            ),
            (
                "failed",
                LoadResult::Failed {
                    path: failed_path.clone(),
                    reason: "short read".to_string(),
                },
            ),
        ]);

        assert_eq!(provider.load("hit".into()), LoadResult::Hit(42));
        assert_eq!(provider.load("pending".into()), LoadResult::Pending);
        assert_eq!(
            provider.load("corrupt".into()),
            LoadResult::Corrupt {
                path: corrupt_path,
                reason: "bad digest".to_string(),
            }
        );
        assert_eq!(
            provider.load("failed".into()),
            LoadResult::Failed {
                path: failed_path,
                reason: "short read".to_string(),
            }
        );
        assert_eq!(provider.load("missing".into()), LoadResult::Miss);
        assert!(provider
            .committed
            .lock()
            .expect("committed 锁未毒化")
            .is_empty());

        provider.commit("hit".into());
        assert_eq!(
            *provider.committed.lock().expect("committed 锁未毒化"),
            vec!["hit".to_string()]
        );
    }

    #[test]
    fn corrupt_and_failed_are_explicit_errors_not_misses() {
        let corrupt = LoadResult::<u32>::Corrupt {
            path: PathBuf::new(),
            reason: "decode error".to_string(),
        };
        let failed = LoadResult::<u32>::Failed {
            path: PathBuf::new(),
            reason: "io error".to_string(),
        };
        assert!(corrupt.is_failed());
        assert!(failed.is_failed());
        assert!(!corrupt.is_pending());
        assert!(!failed.is_pending());
        assert!(corrupt.record().is_none());
        assert!(failed.record().is_none());

        let miss = LoadResult::<u32>::Miss;
        assert!(!miss.is_failed());
        assert!(miss.record().is_none());
        let hit = LoadResult::Hit(7u32);
        assert!(!hit.is_failed());
        assert_eq!(hit.record(), Some(&7));
    }
}
