//! Binance 订单簿增量流装配：WS diff 深度 + REST 快照衔接 + 断链自愈。
//!
//! 衔接语义按 Binance 官方（USDⓈ-M 与现货同构）：
//!   1) 先开 `<symbol>@depth@100ms` WS 并缓存增量；
//!   2) 拉 REST 快照（`lastUpdateId` = N）；
//!   3) 丢弃缓存中 `u < N` 的事件；
//!   4) 首个事件允许 `U <= N+1 <= u`（可能横跨快照点，pu 通常 < N）；
//!   5) 事件落在快照内（`u == N`）按「已在快照中」处理。
//!
//! 任一校验失败（axon-book `ApplyError::Stale`）→ 本次尝试作废 → 发
//! `ExchangeEvent::DepthDepleted` → 指数退避后整条链路重建。重建窗口内共享簿
//! 保留上一份有效视图，消费侧读到的永远是最后一次完整同步的结果。

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use rust_decimal::Decimal;
use serde_json::Value;
use tokio::sync::{Notify, RwLock, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

use axon_book::{ApplyError, Book, DepthDelta, PriceLevel, Snapshot};

use crate::ability::types::ExchangeEvent;
use crate::error::ExchangeError;
use crate::session::binance::market::parse_price_level_array;
use crate::session::binance::{
    BinanceSession, binance_rest_symbol, binance_stream_symbol, open_ws,
};
use crate::types::{Symbol, now_ms};

/// `subscribe_book` 等待首个快照同步完成的上限
const BOOK_READY_TIMEOUT: Duration = Duration::from_secs(15);
/// 单次 REST 快照超时
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(30);
/// 快照在途期间的增量缓冲上限（超出丢最旧；长缺口迟早 Stale，丢弃只是省内存）
const MAX_BUFFERED_DELTAS: usize = 2000;
const INITIAL_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(4);
/// 连续失败（期间无一次完整同步）超过该值即放弃并上报
const MAX_CONSECUTIVE_FAILURES: u32 = 5;

/// 回放缓存的增量到快照簿。
///
/// 官方步骤 3：`u <= 快照 N` 的事件整条丢弃（改动已全部体现在快照中，
/// 回放 u==N 事件在旧判据下还可能被误判 Stale）；其余按序 `apply`，
/// 出错立即返回（调用方据 Stale 废簿重建）。
pub(crate) fn replay_buffered(book: &mut Book, buffered: &[DepthDelta]) -> Result<(), ApplyError> {
    for delta in buffered {
        if delta.final_update_id <= book.last_update_id {
            continue;
        }
        book.apply(delta)?;
    }
    Ok(())
}

/// 解析一条 depthUpdate（非 depthUpdate / 缺 U/u → None）。
///
/// `pu` 只在合约流出现；现货流缺失时记 0，由 axon-book 的 pu 豁免兜住。
pub(crate) fn parse_depth_delta(v: &Value) -> Option<DepthDelta> {
    if v.get("e").and_then(Value::as_str) != Some("depthUpdate") {
        return None;
    }
    Some(DepthDelta {
        first_update_id: v.get("U").and_then(Value::as_i64)?,
        final_update_id: v.get("u").and_then(Value::as_i64)?,
        prev_final_update_id: v.get("pu").and_then(Value::as_i64).unwrap_or(0),
        bids: parse_price_level_array(v.get("b")),
        asks: parse_price_level_array(v.get("a")),
    })
}

/// 订阅订单簿：幂等注册 + 启动维护任务 + 等首个快照同步完成。
pub(crate) async fn subscribe_book(
    session: &BinanceSession,
    symbol: Symbol,
) -> Result<Arc<RwLock<Book>>, ExchangeError> {
    let key = symbol.to_string();
    let handle = {
        // std Mutex 临界区内无 await；同一 symbol 并发订阅只会有一次 spawn
        let mut books = session.books.lock().expect("books poisoned");
        if let Some(existing) = books.get(&key) {
            return Ok(existing.clone());
        }
        // 占位簿：同步完成前读到空盘口（last_update_id = 0 表示尚未就绪）
        let placeholder = Arc::new(RwLock::new(Book::from_snapshot(
            &key,
            Snapshot {
                bids: vec![],
                asks: vec![],
                final_update_id: 0,
            },
        )));
        books.insert(key.clone(), placeholder.clone());
        placeholder
    };

    let (ready_tx, ready_rx) = oneshot::channel();
    let task = BookMaintenance {
        symbol: symbol.clone(),
        stream_symbol: binance_stream_symbol(&symbol),
        ws_url: session.config.ws_url.clone(),
        proxy: session.config.proxy.clone(),
        client: session.client.clone(),
        snapshot_url: snapshot_url(session, &symbol),
        book: handle.clone(),
        event_tx: session.event_tx.clone(),
        shutdown: session.shutdown.clone(),
    };
    session
        .book_handles
        .lock()
        .await
        .push(tokio::spawn(task.run(Some(ready_tx))));

    match tokio::time::timeout(BOOK_READY_TIMEOUT, ready_rx).await {
        Ok(Ok(())) => Ok(handle),
        // 首发就绪信号前任务已放弃（连续失败超限），此时簿从未同步
        Ok(Err(_)) => {
            // 维护任务已退出，这张占位簿不会再被更新；必须从表中移除，
            // 否则调用方重试时只会拿到永不更新的死簿（占位簿留在表中=LIVE 冻结）
            session.books.lock().expect("books poisoned").remove(&key);
            Err(ExchangeError::ConnectionFailed(format!(
                "order book 维护任务在首次同步前退出: {key}"
            )))
        }
        Err(_) => Err(ExchangeError::ConnectionFailed(format!(
            "order book {}s 内未完成首次快照同步: {key}",
            BOOK_READY_TIMEOUT.as_secs()
        ))),
    }
}

/// 快照 URL：合约 `/fapi/v1/depth`，现货 `/api/v3/depth`
fn snapshot_url(session: &BinanceSession, symbol: &Symbol) -> String {
    let (base, path) = if session.is_futures() {
        (session.fapi_base_url(), "/fapi/v1/depth")
    } else {
        (session.config.rest_base_url.as_str(), "/api/v3/depth")
    };
    format!(
        "{}{path}?symbol={}&limit=1000",
        base.trim_end_matches('/'),
        binance_rest_symbol(symbol)
    )
}

fn to_levels(raw: Vec<(Decimal, Decimal)>) -> Vec<PriceLevel> {
    raw.into_iter()
        .map(|(price, size)| PriceLevel { price, size })
        .collect()
}

/// 维护任务上下文（会话字段的持有态快照；任务需要 'static）。
struct BookMaintenance {
    symbol: Symbol,
    stream_symbol: String,
    ws_url: String,
    proxy: Option<String>,
    client: reqwest::Client,
    snapshot_url: String,
    book: Arc<RwLock<Book>>,
    event_tx: mpsc::Sender<ExchangeEvent>,
    shutdown: Arc<Notify>,
}

/// 单次尝试的结局
enum Attempt {
    /// 收到 shutdown，任务干净退出
    Stop,
    /// 本次尝试结束（含正常断链）；`applied` 表示本轮已完成过一次完整同步
    Ended { reason: String, applied: bool },
}

impl BookMaintenance {
    async fn run(self, mut ready: Option<oneshot::Sender<()>>) {
        let mut failures: u32 = 0;
        let mut backoff = INITIAL_BACKOFF;
        loop {
            match self.sync_once(&mut ready).await {
                Attempt::Stop => return,
                Attempt::Ended { reason, applied } => {
                    // 接收端可能未 take；发送失败静默忽略
                    let _ = self
                        .event_tx
                        .send(ExchangeEvent::DepthDepleted {
                            symbol: self.symbol.clone(),
                            reason: reason.clone(),
                        })
                        .await;
                    if applied {
                        // 同步成功过就不算「连续失败」：断链重连是常态网络抖动，
                        // 不能因为「同步成功→首次增量就 Stale」把任务热循环判死
                        failures = 0;
                    } else {
                        failures += 1;
                    }
                    if failures > MAX_CONSECUTIVE_FAILURES {
                        tracing::error!(
                            symbol = %self.symbol,
                            reason = %reason,
                            "order book 维护任务连续失败超限，放弃"
                        );
                        // 首发就绪信号尚未发出：丢弃 sender，等待方收到 RecvError 即失败
                        drop(ready.take());
                        return;
                    }
                    tracing::warn!(
                        symbol = %self.symbol,
                        reason = %reason,
                        "order book 断链，退避后重建"
                    );
                    // 退避等待期间可被 shutdown 打断
                    tokio::select! {
                        _ = self.shutdown.notified() => return,
                        _ = tokio::time::sleep(backoff) => {}
                    }
                    // ponytail: 退避只增不减（封顶 4s）——每次重试都是一次 REST 快照
                    // （depth limit=1000 权重高）+ WS 握手，不能按 250ms 热循环打限流。
                    // 上限：一条长期抖动但能自愈的链路重连间隔会停到 4s，可接受。
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
            }
        }
    }

    /// 一次完整尝试：开 WS → 并发拉快照并缓冲增量 → 回放 → 发布 → 持续读流。
    ///
    /// M6：两个阶段都挂死流看门狗——快照阶段收不到衔接增量、稳态阶段长时间
    /// 无 depth 变化（冷门标的盘口可以几分钟不动）时，链路活性由本连接自己的
    /// 协议层 Ping 维持（对端栈自动回 Pong 刷新 StallWatch）；超过
    /// [`super::WS_STALL_TIMEOUT`] 无任何入站帧即判死流，结束本次尝试走重建。
    async fn sync_once(&self, ready: &mut Option<oneshot::Sender<()>>) -> Attempt {
        let (mut sink, mut read) = match open_ws(&self.ws_url, self.proxy.as_deref()).await {
            Ok(pair) => pair,
            Err(e) => {
                return Attempt::Ended {
                    reason: format!("ws 连接失败: {e}"),
                    applied: false,
                };
            }
        };
        let subscribe = serde_json::json!({
            "method": "SUBSCRIBE",
            "params": [format!("{}@depth@100ms", self.stream_symbol)],
            "id": now_ms(),
        });
        if let Err(e) = sink.send(Message::Text(subscribe.to_string())).await {
            return Attempt::Ended {
                reason: format!("订阅发送失败: {e}"),
                applied: false,
            };
        }
        let mut stall = super::StallWatch::new();
        let mut ws_ping = tokio::time::interval_at(
            tokio::time::Instant::now() + super::WS_PING_INTERVAL,
            super::WS_PING_INTERVAL,
        );

        // 快照与增量并发：快照在途时到达的 depthUpdate 必须先缓存，否则丢衔接事件
        let snapshot = tokio::time::timeout(SNAPSHOT_TIMEOUT, self.fetch_snapshot());
        tokio::pin!(snapshot);
        let mut buffered: Vec<DepthDelta> = Vec::new();
        let snapshot = loop {
            tokio::select! {
                result = &mut snapshot => {
                    match result {
                        Ok(Ok(snap)) => break snap,
                        Ok(Err(e)) => {
                            return Attempt::Ended {
                                reason: format!("REST 快照失败: {e}"),
                                applied: false,
                            };
                        }
                        Err(_) => {
                            return Attempt::Ended {
                                reason: format!("REST 快照 {}s 超时", SNAPSHOT_TIMEOUT.as_secs()),
                                applied: false,
                            };
                        }
                    }
                }
                msg = read.next() => {
                    // 任意成功入站帧（衔接增量 / 服务器 Ping / Pong）刷新看门狗
                    if matches!(msg, Some(Ok(_))) {
                        stall.on_frame();
                    }
                    match msg {
                        Some(Ok(Message::Text(text))) => {
                            if let Some(delta) =
                                serde_json::from_str::<Value>(&text).ok().as_ref().and_then(parse_depth_delta)
                            {
                                if buffered.len() >= MAX_BUFFERED_DELTAS {
                                    buffered.remove(0);
                                    tracing::warn!(
                                        symbol = %self.symbol,
                                        "depth 增量缓冲溢出，丢弃最旧事件"
                                    );
                                }
                                buffered.push(delta);
                            }
                        }
                        Some(Ok(Message::Ping(data))) => {
                            let _ = sink.send(Message::Pong(data)).await;
                        }
                        None | Some(Ok(Message::Close(_))) => {
                            return Attempt::Ended {
                                reason: "快照返回前 WS 已关闭".into(),
                                applied: false,
                            };
                        }
                        Some(Err(e)) => {
                            return Attempt::Ended {
                                reason: format!("WS 读错误: {e}"),
                                applied: false,
                            };
                        }
                        _ => {}
                    }
                }
                _ = ws_ping.tick() => {
                    // 快照阶段的活性敲钟：写失败由读侧很快感知，这里不额外处理
                    let _ = sink.send(Message::Ping(Vec::new())).await;
                }
                _ = tokio::time::sleep_until(stall.deadline()) => {
                    return Attempt::Ended {
                        reason: format!(
                            "快照阶段死流超时（{}s 无入站帧）",
                            super::WS_STALL_TIMEOUT.as_secs()
                        ),
                        applied: false,
                    };
                }
                _ = self.shutdown.notified() => return Attempt::Stop,
            }
        };

        let mut book = Book::from_snapshot(&self.symbol.to_string(), snapshot);
        if let Err(e) = replay_buffered(&mut book, &buffered) {
            return Attempt::Ended {
                reason: format!("缓冲回放断链（last={}）: {e:?}", book.last_update_id),
                applied: false,
            };
        }
        // 整体替换共享簿：读侧永远拿到一份完整视图，不暴露中间态
        *self.book.write().await = book;
        if let Some(tx) = ready.take() {
            let _ = tx.send(());
        }

        // 持续读流（本轮唯一稳态）：apply 校验在前，失败不改簿。
        // 稳态阶段同挂看门狗：冷门标的 depth 可以几分钟无变化，活性由本连接
        // 自己的 Ping → 对端 Pong 维护（每次 Pong 都会刷新 stall）。
        loop {
            tokio::select! {
                _ = self.shutdown.notified() => return Attempt::Stop,
                msg = read.next() => {
                    if matches!(msg, Some(Ok(_))) {
                        stall.on_frame();
                    }
                    match msg {
                        None => {
                            return Attempt::Ended {
                                reason: "WS 流结束".into(),
                                applied: true,
                            };
                        }
                        Some(Ok(Message::Text(text))) => {
                            let Some(delta) =
                                serde_json::from_str::<Value>(&text).ok().as_ref().and_then(parse_depth_delta)
                            else {
                                continue;
                            };
                            let mut book = self.book.write().await;
                            match book.apply(&delta) {
                                Ok(()) => {}
                                Err(ApplyError::Stale) => {
                                    return Attempt::Ended {
                                        reason: format!(
                                            "增量断链 U={} u={} pu={} last={}",
                                            delta.first_update_id,
                                            delta.final_update_id,
                                            delta.prev_final_update_id,
                                            book.last_update_id
                                        ),
                                        applied: true,
                                    };
                                }
                            }
                        }
                        Some(Ok(Message::Ping(data))) => {
                            let _ = sink.send(Message::Pong(data)).await;
                        }
                        Some(Ok(Message::Close(_))) => {
                            return Attempt::Ended {
                                reason: "WS 关闭帧".into(),
                                applied: true,
                            };
                        }
                        Some(Err(e)) => {
                            return Attempt::Ended {
                                reason: format!("WS 读错误: {e}"),
                                applied: true,
                            };
                        }
                        _ => {}
                    }
                }
                _ = ws_ping.tick() => {
                    let _ = sink.send(Message::Ping(Vec::new())).await;
                }
                _ = tokio::time::sleep_until(stall.deadline()) => {
                    return Attempt::Ended {
                        reason: format!(
                            "稳态死流超时（{}s 无入站帧）",
                            super::WS_STALL_TIMEOUT.as_secs()
                        ),
                        applied: true,
                    };
                }
            }
        }
    }

    /// REST 快照（`lastUpdateId` + 双侧档位）
    async fn fetch_snapshot(&self) -> Result<Snapshot, ExchangeError> {
        let resp = self.client.get(&self.snapshot_url).send().await?;
        let status = resp.status();
        let body: Value = resp.json().await?;
        if !status.is_success() {
            return Err(ExchangeError::ApiError {
                code: body.get("code").and_then(Value::as_i64).unwrap_or(-1) as i32,
                message: body
                    .get("msg")
                    .and_then(Value::as_str)
                    .unwrap_or("depth snapshot failed")
                    .to_string(),
            });
        }
        let final_update_id = body
            .get("lastUpdateId")
            .and_then(Value::as_i64)
            .ok_or_else(|| {
                ExchangeError::ParseError("depth snapshot missing lastUpdateId".into())
            })?;
        Ok(Snapshot {
            bids: to_levels(parse_price_level_array(body.get("bids"))),
            asks: to_levels(parse_price_level_array(body.get("asks"))),
            final_update_id,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    fn snapshot_book() -> Book {
        Book::from_snapshot(
            "BTCUSDT",
            Snapshot {
                bids: vec![
                    PriceLevel {
                        price: d("99"),
                        size: d("1"),
                    },
                    PriceLevel {
                        price: d("98"),
                        size: d("2"),
                    },
                ],
                asks: vec![
                    PriceLevel {
                        price: d("101"),
                        size: d("1"),
                    },
                    PriceLevel {
                        price: d("102"),
                        size: d("2"),
                    },
                ],
                final_update_id: 100,
            },
        )
    }

    #[test]
    fn parse_depth_delta_reads_binance_fields() {
        let v = serde_json::json!({
            "e": "depthUpdate", "U": 11, "u": 12, "pu": 10,
            "b": [["99.5", "3"]], "a": [["101", "0"]],
        });
        let delta = parse_depth_delta(&v).unwrap();
        assert_eq!(
            (
                delta.first_update_id,
                delta.final_update_id,
                delta.prev_final_update_id
            ),
            (11, 12, 10)
        );
        assert_eq!(delta.bids, vec![(d("99.5"), d("3"))]);
        assert_eq!(delta.asks, vec![(d("101"), d("0"))]);

        // 现货流无 pu → 0；非 depthUpdate → None
        let spot = serde_json::json!({ "e": "depthUpdate", "U": 1, "u": 2, "b": [], "a": [] });
        assert_eq!(parse_depth_delta(&spot).unwrap().prev_final_update_id, 0);
        assert!(parse_depth_delta(&serde_json::json!({ "e": "aggTrade" })).is_none());
    }

    #[test]
    fn replay_drops_snapshot_covered_and_bridges() {
        let mut book = snapshot_book();
        let buffered = vec![
            // u=99 < 快照 N=100 → 官方步骤 4 丢弃
            DepthDelta {
                first_update_id: 97,
                final_update_id: 99,
                prev_final_update_id: 96,
                bids: vec![(d("1"), d("1"))],
                asks: vec![],
            },
            // 横跨快照点：U=99 <= N，u=105 >= N → 首事件豁免接受
            DepthDelta {
                first_update_id: 99,
                final_update_id: 105,
                prev_final_update_id: 98,
                bids: vec![(d("100.5"), d("4"))],
                asks: vec![(d("101"), d("0"))],
            },
            DepthDelta {
                first_update_id: 106,
                final_update_id: 106,
                prev_final_update_id: 105,
                bids: vec![],
                asks: vec![(d("103"), d("1"))],
            },
        ];
        replay_buffered(&mut book, &buffered).unwrap();
        assert_eq!(book.last_update_id, 106);
        assert_eq!(book.best_bid(), Some(d("100.5")));
        assert_eq!(book.best_ask(), Some(d("102"))); // 101 档被删
    }

    #[test]
    fn replay_gap_is_stale() {
        let mut book = snapshot_book();
        let buffered = vec![DepthDelta {
            first_update_id: 103,
            final_update_id: 103,
            prev_final_update_id: 102,
            bids: vec![],
            asks: vec![],
        }];
        assert_eq!(
            replay_buffered(&mut book, &buffered),
            Err(ApplyError::Stale)
        );
    }

    #[test]
    fn replay_wrong_pu_in_chain_is_stale() {
        let mut book = snapshot_book();
        let buffered = vec![
            DepthDelta {
                first_update_id: 101,
                final_update_id: 101,
                prev_final_update_id: 100,
                bids: vec![],
                asks: vec![],
            },
            DepthDelta {
                first_update_id: 102,
                final_update_id: 102,
                prev_final_update_id: 42,
                bids: vec![],
                asks: vec![],
            },
        ];
        assert_eq!(
            replay_buffered(&mut book, &buffered),
            Err(ApplyError::Stale)
        );
        // 第一条已应用、第二条被拒（簿整体作废，由调用方重建）
        assert_eq!(book.last_update_id, 101);
    }
}
