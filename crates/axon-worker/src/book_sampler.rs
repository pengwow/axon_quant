//! 策略盘口视图取样：`axon-book::Book`（完整增量簿）→ kernel `BookSnapshot`。
//!
//! kernel 不能依赖 axon-exchange/axon-book，因此由 worker 每拍非阻塞取样后
//! 经 `Kernel::set_book_snapshot` 注入。这里统一处理档数上限与过期清理，
//! 避免把交易所 depth 增量误当全量快照。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axon_kernel::{BookLevel, BookSnapshot};
use tokio::sync::RwLock;

/// 策略可见档数上限（每侧）：覆盖 top-of-book 与浅层不平衡特征。
pub const BOOK_DEPTH_LIMIT: usize = 20;
/// 簿快照超过该时长未更新则从策略上下文移除，避免使用陈旧 mid。
pub const BOOK_TTL: Duration = Duration::from_secs(30);

/// 一个品种的共享簿句柄。session 维护快照+增量+断链自愈；读锁只在取样时
/// 短暂持有，不跨事件回调。
pub type SharedBook = Arc<RwLock<axon_book::Book>>;

/// 簿取样器：记录每个品种「最后一次序列推进」的墙钟时间，负责 TTL 过期清理。
///
/// 不能在每次成功读取时续期：若簿停滞（last_update_id 不变）而调用方仍每拍
/// 取样，反复续期会让 TTL 永不触发，策略会无限使用陈旧盘口。
#[derive(Default)]
pub struct BookSampler {
    last_progress: HashMap<String, (u64, Instant)>,
}

impl BookSampler {
    /// 取样一个品种。`now` 由调用方注入便于测试。
    ///
    /// - 锁被占用（正在应用增量）：本次返回 None，不阻塞事件线程；
    /// - 簿为空/尚未完成快照：返回 None（不注入误导性的空 mid）；
    /// - 成功：返回限档快照。已过期且序号未推进的簿返回 None（tombstone），
    ///   只有 `last_update_id` 前进才重新激活，避免过期后同序号循环复活。
    pub fn sample(&mut self, key: &str, book: &SharedBook, now: Instant) -> Option<BookSnapshot> {
        let guard = book.try_read().ok()?;
        if guard.bids.levels.is_empty() || guard.asks.levels.is_empty() {
            return None;
        }
        let sequence = guard.last_update_id as u64;
        if let Some((last_seq, last_progress)) = self.last_progress.get(key)
            && *last_seq == sequence
            && now.duration_since(*last_progress) > BOOK_TTL
        {
            return None;
        }
        let snapshot = BookSnapshot {
            // axon-book 只保留 update id，没有源事件时间；用取样时刻的墙钟
            // 纳秒填充（仅展示用），TTL 由 last_progress 的 Instant 独立判断。
            timestamp: chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0),
            bids: guard
                .bids
                .levels
                .iter()
                .take(BOOK_DEPTH_LIMIT)
                .map(|level| BookLevel {
                    price: level.price.to_string().parse().unwrap_or(f64::NAN),
                    quantity: level.size.to_string().parse().unwrap_or(0.0),
                })
                .filter(|level| level.price.is_finite() && level.price > 0.0)
                .collect(),
            asks: guard
                .asks
                .levels
                .iter()
                .take(BOOK_DEPTH_LIMIT)
                .map(|level| BookLevel {
                    price: level.price.to_string().parse().unwrap_or(f64::NAN),
                    quantity: level.size.to_string().parse().unwrap_or(0.0),
                })
                .filter(|level| level.price.is_finite() && level.price > 0.0)
                .collect(),
            sequence: Some(sequence),
        };
        match self.last_progress.get(key) {
            // 只有序号推进才视为"簿仍鲜活"；序号不变时保留最初的进展时间，
            // 让 TTL 能在真正停滞时到期。
            Some((last_seq, _)) if *last_seq == sequence => {}
            _ => {
                self.last_progress.insert(key.to_string(), (sequence, now));
            }
        }
        Some(snapshot)
    }

    /// 返回已过期、需要从 kernel 移除的品种 key。
    pub fn expired_keys(&self, now: Instant) -> Vec<String> {
        self.last_progress
            .iter()
            .filter(|(_, (_, last))| now.duration_since(*last) > BOOK_TTL)
            .map(|(key, _)| key.clone())
            .collect()
    }

    /// 清理已移除品种的记录
    pub fn forget(&mut self, key: &str) {
        self.last_progress.remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axon_book::{BookSide, PriceLevel};
    use rust_decimal::Decimal;

    fn book() -> SharedBook {
        Arc::new(RwLock::new(axon_book::Book {
            symbol: "BTCUSDT".to_string(),
            bids: BookSide {
                levels: vec![
                    PriceLevel {
                        price: Decimal::new(100, 0),
                        size: Decimal::new(3, 0),
                    },
                    PriceLevel {
                        price: Decimal::new(99, 0),
                        size: Decimal::new(5, 0),
                    },
                ],
            },
            asks: BookSide {
                levels: vec![PriceLevel {
                    price: Decimal::new(101, 0),
                    size: Decimal::new(2, 0),
                }],
            },
            last_update_id: 42,
            first_usable_update_id: 1,
        }))
    }

    #[test]
    fn sample_converts_limits_and_sequence() {
        let mut sampler = BookSampler::default();
        let now = Instant::now();
        let snapshot = sampler
            .sample("BTC/USDT", &book(), now)
            .expect("完整簿应可取样");
        assert_eq!(snapshot.bids.len(), 2);
        assert_eq!(snapshot.best_bid(), Some(100.0));
        assert_eq!(snapshot.best_ask(), Some(101.0));
        assert_eq!(snapshot.sequence, Some(42));
        assert!(
            sampler
                .expired_keys(now + BOOK_TTL + Duration::from_nanos(1))
                .contains(&"BTC/USDT".to_string())
        );
    }

    #[test]
    fn stalled_sequence_expires_even_with_repeated_samples() {
        let mut sampler = BookSampler::default();
        let shared = book();
        let t0 = Instant::now();
        sampler.sample("BTC/USDT", &shared, t0).expect("首次取样");
        // 反复以更晚的 now 取样但 last_update_id 不变：不得续期
        sampler
            .sample("BTC/USDT", &shared, t0 + Duration::from_secs(10))
            .expect("重复取样");
        let expired = sampler.expired_keys(t0 + BOOK_TTL + Duration::from_nanos(1));
        assert!(
            expired.contains(&"BTC/USDT".to_string()),
            "序号停滞的簿必须按首次进展时间过期：{expired:?}"
        );
    }

    #[test]
    fn expired_book_stays_suppressed_until_sequence_advances() {
        let mut sampler = BookSampler::default();
        let shared = book();
        let t0 = Instant::now();
        sampler.sample("BTC/USDT", &shared, t0).expect("首次取样");
        let after_ttl = t0 + BOOK_TTL + Duration::from_nanos(1);
        assert!(sampler.sample("BTC/USDT", &shared, after_ttl).is_none());

        // 同 seq 更晚时间仍被抑制
        let later = after_ttl + Duration::from_secs(1);
        assert!(sampler.sample("BTC/USDT", &shared, later).is_none());

        // seq 前进后重新激活
        shared.try_write().expect("写锁").last_update_id += 1;
        assert!(sampler.sample("BTC/USDT", &shared, later).is_some());
    }

    #[test]
    fn empty_or_locked_book_returns_none_without_blocking() {
        let mut sampler = BookSampler::default();
        let shared = book();
        // 模拟写锁被占用：try_read 必须立即失败而不是阻塞
        let _guard = shared.try_write().expect("测试获取写锁");
        assert!(
            sampler
                .sample("BTC/USDT", &shared, Instant::now())
                .is_none()
        );
    }
}
