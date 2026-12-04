//! 策略盘口视图取样：`axon-book::Book`（完整增量簿）→ kernel `BookSnapshot`。
//!
//! kernel 不能依赖 axon-exchange/axon-book，因此由 worker 每拍非阻塞取样后
//! 经 `Kernel::set_book_snapshot` 注入。这里统一处理档数上限与过期清理，
//! 避免把交易所 depth 增量误当全量快照。

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axon_core::{
    Event, MarketDataEvent, MarketDataPayload, OrderBookLevel, OrderBookSnapshot, Price, Quantity,
    Timestamp,
};
use axon_kernel::{BookLevel, BookSnapshot};
use tokio::sync::RwLock;

/// 录制格式版本；文件每行一个独立 JSON 对象，便于流式追加/逐行回放。
pub const BOOK_RECORD_VERSION: u8 = 1;

/// JSONL 录制行（v1）。instrument 使用 `BASE/QUOTE`，由 InstrumentMode 还原。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct BookRecordV1 {
    /// 格式版本，当前固定为 1
    pub version: u8,
    /// 品种 key，例如 `BTC/USDT`
    pub instrument: String,
    /// 快照时间戳（纳秒）
    pub ts_ns: i64,
    /// 源簿序号
    #[serde(default)]
    pub sequence: Option<u64>,
    /// 买盘（价格降序）
    #[serde(default)]
    pub bids: Vec<BookLevel>,
    /// 卖盘（价格升序）
    #[serde(default)]
    pub asks: Vec<BookLevel>,
}

impl BookRecordV1 {
    /// 从 kernel 快照构造记录
    pub fn from_snapshot(instrument: &str, snapshot: &BookSnapshot) -> Self {
        Self {
            version: BOOK_RECORD_VERSION,
            instrument: instrument.to_string(),
            ts_ns: snapshot.timestamp,
            sequence: snapshot.sequence,
            bids: snapshot.bids.clone(),
            asks: snapshot.asks.clone(),
        }
    }

    /// 转回 kernel 快照；版本不符返回错误
    pub fn into_snapshot(self) -> Result<(String, BookSnapshot), String> {
        if self.version != BOOK_RECORD_VERSION {
            return Err(format!(
                "不支持的簿录制版本 {}（当前支持 {BOOK_RECORD_VERSION}）",
                self.version
            ));
        }
        Ok((
            self.instrument,
            BookSnapshot {
                timestamp: self.ts_ns,
                bids: self.bids,
                asks: self.asks,
                sequence: self.sequence,
            },
        ))
    }
}

/// 追加式 JSONL 录制器。
///
/// 写盘失败只熔断自身（`failed=true`），不向交易循环传播错误：盘口录制是
/// 观测/研究能力，不能因此中断 paper/live 主流程。
pub struct BookRecorder {
    // Box 仅用于测试注入故障 writer；正常路径仍是带缓冲的文件句柄。
    writer: Option<Box<dyn Write + Send>>,
    /// 失败告警只发一次：writer 熔断后 seq 仍可能推进，不能每拍刷警告。
    failure_reported: bool,
    /// 已写入行数（成功）
    pub written: u64,
}

impl BookRecorder {
    /// 打开/创建追加文件；打开失败返回 Err（装配期可提示配置错误）。
    pub fn open(path: impl AsRef<Path>) -> std::io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Self {
            writer: Some(Box::new(BufWriter::new(file))),
            failure_reported: false,
            written: 0,
        })
    }

    /// 追加一条记录；失败后关闭 writer 并返回 false（调用方只告警一次）。
    pub fn record(&mut self, record: &BookRecordV1) -> bool {
        let Some(writer) = self.writer.as_mut() else {
            return false;
        };
        let ok = (|| -> Result<(), Box<dyn std::error::Error>> {
            serde_json::to_writer(&mut *writer, record)?;
            writer.write_all(b"\n")?;
            writer.flush()?;
            Ok(())
        })()
        .is_ok();
        if ok {
            self.written += 1;
        } else {
            // 丢弃 writer，避免每 tick 重复失败/刷屏；文件句柄随 drop 关闭。
            self.writer = None;
        }
        ok
    }
}

/// 构造一个仅用于触发 `on_quote` 的行情事件。
///
/// payload 携带同一快照，但 kernel 不会用它覆盖 `ctx.books`，也不会据此更新
/// 最新价（depth 增量可能只是变动档，不是完整簿）。实时主订阅的 depth 事件
/// 与文件回放都走这里的语义；调用方需先 `Kernel::set_book_snapshot`。
pub fn quote_trigger_event(instrument: axon_core::Instrument, snapshot: &BookSnapshot) -> Event {
    let ts = Timestamp::from_nanos(snapshot.timestamp);
    let to_levels = |levels: &[BookLevel]| {
        levels
            .iter()
            .map(|level| {
                OrderBookLevel::new(
                    Price::from_f64(level.price),
                    Quantity::from_f64(level.quantity),
                )
            })
            .collect()
    };
    Event::MarketData(MarketDataEvent::with_instrument(
        0,
        ts,
        instrument,
        MarketDataPayload::OrderBookSnapshot(OrderBookSnapshot {
            timestamp: ts,
            bids: to_levels(&snapshot.bids),
            asks: to_levels(&snapshot.asks),
        }),
    ))
}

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
    /// 每个品种上一次（按 seq）快照的展示时间戳
    last_snapshot_ts: HashMap<String, i64>,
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
        // 同一 seq 的重复取样复用上一次的展示时间戳：源簿没有事件时间，
        // 这样"序号不变"的快照逐字段稳定，录制去重/回放比较才有确定口径。
        let timestamp = match self.last_progress.get(key) {
            Some((last_seq, _)) if *last_seq == sequence => self
                .last_snapshot_ts
                .get(key)
                .copied()
                .unwrap_or_else(|| chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)),
            _ => chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0),
        };
        let snapshot = BookSnapshot {
            timestamp,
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
        self.last_snapshot_ts.insert(key.to_string(), timestamp);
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

    /// 清理已移除品种的记录（仅在确定不再订阅时使用；TTL 场景应保留
    /// tombstone，见 [`Self::sample`]）。
    pub fn forget(&mut self, key: &str) {
        self.last_progress.remove(key);
        self.last_snapshot_ts.remove(key);
    }

    /// 共享的"取样→注入 kernel→过期清理"流程，paper/live 每拍调用。
    ///
    /// `key_of` 由调用方提供（通常 `BASE/QUOTE`），避免本模块依赖具体
    /// Instrument 格式化方式。`recorder` 可选：仅在 seq 首次出现或推进时
    /// 追加一行；录制失败熔断但不影响交易。
    pub fn sync_to_kernel(
        &mut self,
        kernel: &mut axon_kernel::Kernel,
        books: &HashMap<axon_core::Instrument, SharedBook>,
        now: Instant,
        mut key_of: impl FnMut(&axon_core::Instrument) -> String,
        mut recorder: Option<&mut BookRecorder>,
    ) {
        for (instrument, book) in books {
            let key = key_of(instrument);
            let before_seq = self.last_progress.get(&key).map(|(seq, _)| *seq);
            let Some(snapshot) = self.sample(&key, book, now) else {
                continue;
            };
            let progressed = before_seq != snapshot.sequence;
            if progressed && let Some(recorder) = recorder.as_deref_mut() {
                let record = BookRecordV1::from_snapshot(&key, &snapshot);
                if !recorder.record(&record) && !recorder.failure_reported {
                    recorder.failure_reported = true;
                    tracing::warn!(instrument = %key, "簿录制写盘失败，已停止录制（不影响交易）");
                }
            }
            kernel.set_book_snapshot(instrument.clone(), snapshot);
        }
        for key in self.expired_keys(now) {
            if let Some((instrument, _)) = books.iter().find(|(inst, _)| key_of(inst) == key) {
                kernel.remove_book(instrument);
            }
            // 不 forget：保留 tombstone，直至 seq 前进（见 sample）。
        }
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
    fn record_v1_serde_roundtrip_and_version_check() {
        let snapshot = BookSnapshot {
            timestamp: 123,
            bids: vec![BookLevel {
                price: 100.0,
                quantity: 2.0,
            }],
            asks: vec![BookLevel {
                price: 101.0,
                quantity: 3.0,
            }],
            sequence: Some(9),
        };
        let record = BookRecordV1::from_snapshot("BTC/USDT", &snapshot);
        let json = serde_json::to_string(&record).expect("序列化");
        assert!(json.contains("\"version\":1"));
        let parsed: BookRecordV1 = serde_json::from_str(&json).expect("反序列化");
        let (key, back) = parsed.into_snapshot().expect("版本正确");
        assert_eq!(key, "BTC/USDT");
        assert_eq!(back, snapshot);

        let mut bad = record.clone();
        bad.version = 99;
        assert!(bad.into_snapshot().is_err());
    }

    #[test]
    fn recorder_appends_and_survives_bad_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("books.jsonl");
        let mut recorder = BookRecorder::open(&path).expect("打开录制");
        let snapshot = BookSnapshot {
            timestamp: 1,
            bids: vec![],
            asks: vec![],
            sequence: Some(1),
        };
        assert!(recorder.record(&BookRecordV1::from_snapshot("BTC/USDT", &snapshot)));
        assert_eq!(recorder.written, 1);
        let content = std::fs::read_to_string(&path).expect("读取");
        assert_eq!(content.lines().count(), 1);

        // 路径是目录：打开阶段报错（装配期可提示），不会 panic。
        assert!(BookRecorder::open(dir.path()).is_err());
    }

    #[test]
    fn recorded_file_replays_back_same_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("roundtrip.jsonl");
        let shared = book();
        let mut sampler = BookSampler::default();
        let mut recorder = BookRecorder::open(&path).expect("录制");
        let instrument =
            axon_core::Instrument::from_symbol(&axon_core::types::Symbol::from("BTC/USDT"));
        let books = HashMap::from([(instrument.clone(), shared.clone())]);
        let mut kernel = axon_kernel::Kernel::new(
            axon_kernel::KernelConfig::default(),
            Box::new(axon_kernel::NullSink),
        );
        // sync_to_kernel 只注入不产生行情事件；测试宿主无需注册，录制内容
        // 直接读文件即可，因此这里不需要访问 kernel 内部 ctx。
        let t0 = Instant::now();

        // 走生产接线 sync_to_kernel：首次写、同 seq 重复不写、推进再写。
        sampler.sync_to_kernel(
            &mut kernel,
            &books,
            t0,
            |_| "BTC/USDT".into(),
            Some(&mut recorder),
        );
        sampler.sync_to_kernel(
            &mut kernel,
            &books,
            t0 + Duration::from_secs(1),
            |_| "BTC/USDT".into(),
            Some(&mut recorder),
        );
        assert_eq!(recorder.written, 1, "同 seq 不得重复录制");
        shared.try_write().expect("写锁").last_update_id += 1;
        sampler.sync_to_kernel(
            &mut kernel,
            &books,
            t0 + Duration::from_secs(2),
            |_| "BTC/USDT".into(),
            Some(&mut recorder),
        );
        assert_eq!(recorder.written, 2);
        drop(recorder);

        let mut replay =
            crate::book_replay::FileBookReplay::open(&path, axon_kernel::InstrumentMode::Spot, 10)
                .expect("回放");
        let batch = replay.poll_batch();
        assert_eq!(batch.len(), 2);
        // 第一行是 seq=42，第二行是 seq=43；价格/档数/时间戳逐字段可还原。
        assert_eq!(batch[0].1.sequence, Some(42));
        assert_eq!(batch[1].1.sequence, Some(43));
        assert_eq!(batch[0].1.bids.len(), 2);
        assert_eq!(batch[0].1.best_bid(), Some(100.0));
        assert_eq!(batch[1].1.best_ask(), Some(101.0));
        assert_eq!(batch[0].0.base().as_str(), "BTC");
        assert_eq!(batch[0].0.quote().as_str(), "USDT");
        assert!(replay.finished);
    }

    #[test]
    fn recorder_write_failure_trips_without_panicking() {
        struct FailingWriter;
        impl Write for FailingWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("模拟磁盘故障"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::other("模拟磁盘故障"))
            }
        }

        let mut recorder = BookRecorder {
            writer: Some(Box::new(FailingWriter)),
            failure_reported: false,
            written: 0,
        };
        let record = BookRecordV1::from_snapshot(
            "BTC/USDT",
            &BookSnapshot {
                timestamp: 1,
                bids: vec![],
                asks: vec![],
                sequence: Some(1),
            },
        );
        assert!(!recorder.record(&record), "写失败必须返回 false 供上层告警");
        assert!(recorder.writer.is_none(), "失败后必须熔断，不再重试");
        assert_eq!(recorder.written, 0);
        assert!(!recorder.record(&record), "熔断后仍安全返回 false");
    }

    #[test]
    fn sync_survives_recorder_failure_and_warns_once() {
        struct FailingWriter;
        impl Write for FailingWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("模拟磁盘故障"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::other("模拟磁盘故障"))
            }
        }

        let shared = book();
        let instrument =
            axon_core::Instrument::from_symbol(&axon_core::types::Symbol::from("BTC/USDT"));
        let books = HashMap::from([(instrument, shared.clone())]);
        let mut kernel = axon_kernel::Kernel::new(
            axon_kernel::KernelConfig::default(),
            Box::new(axon_kernel::NullSink),
        );
        let mut sampler = BookSampler::default();
        let mut recorder = BookRecorder {
            writer: Some(Box::new(FailingWriter)),
            failure_reported: false,
            written: 0,
        };
        let t0 = Instant::now();
        for step in 0..3 {
            if step > 0 {
                shared.try_write().expect("写锁").last_update_id += 1;
            }
            // 返回 ()：录制失败不得向交易主循环传播。
            sampler.sync_to_kernel(
                &mut kernel,
                &books,
                t0 + Duration::from_secs(step),
                |_| "BTC/USDT".into(),
                Some(&mut recorder),
            );
        }
        assert!(recorder.failure_reported, "失败告警闩锁应已置位");
        assert!(recorder.writer.is_none(), "失败后 writer 已熔断");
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
