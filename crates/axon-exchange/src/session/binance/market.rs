//! 行情域：WSS 监督任务（重连/退避/ping 保活）+ 消息解析器 + 订阅与 K 线拉取。
//!
//! 旧冻结壳 `adapters/binance.rs` L290-570（WSS 编排）、L570-760（行情解析器）
//! 与 trait `subscribe` / `fetch_ohlcv` 方法体归位（Task 0.9 搬运表）。方法体逐行
//! 沿用，仅三处机械适配：
//! - depth/ticker 缓存与 market_rx 由 tokio Mutex 改 std Mutex：同步读接口
//!   `sync_read_*`/`take_market_rx` 是 &self 纯同步方法，tokio Mutex 需要
//!   `blocking_lock`（async ctx 内 panic 陷阱，冻结壳注释随迁见下）；
//! - 时间戳 `DateTime<Utc>` 改毫秒 i64（中立化后 types.rs 契约）；
//! - fetch_ohlcv 的合约域判定由已删除的 `config.fapi_base_url` 改用
//!   `endpoints.futures_rest`（品牌判定收口到 config.rs）。

use std::collections::HashMap;
use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use rust_decimal::Decimal;
use tokio::sync::{Mutex, Notify, mpsc};
use tokio::time::{Duration, interval};
use tokio_tungstenite::tungstenite::Message;

use axon_core::{Bar, Price, Quantity, Timestamp};

use crate::ability::types::ExchangeEvent;
use crate::error::ExchangeError;
use crate::session::binance::BinanceSession;
use crate::types::{
    DepthSnapshot, OrderId, OrderStatus, ReconnectConfig, Symbol, Ticker, WsMessage, now_ms,
};

impl BinanceSession {
    /// 启动 WebSocket 连接并管理重连循环
    pub(crate) async fn start_ws(&self) -> Result<(), ExchangeError> {
        let url = self.config.ws_url.clone();
        let proxy_url = self.config.proxy.clone();
        let reconnect_cfg = self.config.reconnect.clone();
        let tx = self.market_tx.clone();
        let depth_cache = self.depth_cache.clone();
        let ticker_cache = self.ticker_cache.clone();
        let subscribed = self.subscribed_symbols.clone();
        let ws_writer_slot = self.ws_writer.clone();
        let disconnect_notify = self.disconnect_notify.clone();
        let shutdown = self.shutdown.clone();
        // kline 订阅周期在监督任务里要用于重连后的重订阅：共享 Arc 锁，
        // set_kline_interval 运行时覆写后重连也能读到最新值
        let kline_interval = self.kline_interval.clone();
        // 行情流就绪信号与失败原因：connect 据此等待真正建立（fail-fast 防假活）
        let ready = self.market_stream_ready.clone();
        let last_error = self.market_stream_last_error.clone();
        // 事件口（M5 deri 流分流用）：监督任务内 clone 一份给读取循环
        let event_tx = self.event_tx.clone();
        // 合约域判定在 spawn 前求值（std 字段读取，监督任务闭包内不能用 self）
        let is_futures = self.is_futures();
        let subscribe_kline_and_derivatives = self.subscribe_kline_and_derivatives;

        // 重连监督任务：负责建立连接、启动读写任务、断线后指数退避重连
        let handle = tokio::spawn(async move {
            let mut backoff = reconnect_cfg.initial_backoff;
            let mut attempt: u32 = 0;
            loop {
                if attempt > 0 {
                    // 等待 shutdown 或退避时长
                    tokio::select! {
                        _ = shutdown.notified() => break,
                        _ = tokio::time::sleep(backoff) => {}
                    }
                }

                match super::open_ws(&url, proxy_url.as_deref()).await {
                    Ok((ws_write, ws_read)) => {
                        attempt = 0;
                        backoff = reconnect_cfg.initial_backoff;
                        *last_error.lock() = None;
                        ready.send_replace(true);
                        let writer = Arc::new(Mutex::new(ws_write));
                        *ws_writer_slot.lock().await = Some(writer.clone());

                        // 连接建立后立即按已订阅列表重新发送 SUBSCRIBE（首次连接与重连均走此路径）
                        {
                            let symbols = subscribed.lock().await.clone();
                            if !symbols.is_empty() {
                                // 立即 clone 释放锁：MutexGuard 活过 await 会让监督任务 future 非 Send
                                let interval = kline_interval
                                    .lock()
                                    .expect("kline interval poisoned")
                                    .clone();
                                let streams = Self::build_streams(
                                    &symbols,
                                    &interval,
                                    is_futures && subscribe_kline_and_derivatives,
                                    subscribe_kline_and_derivatives,
                                );
                                if let Err(e) = Self::send_subscribe_msg(&writer, streams).await {
                                    tracing::warn!("subscribe on (re)connect failed: {}", e);
                                }
                            }
                        }

                        // 启动 Ping 保活
                        let ping_handle = Self::spawn_ping_task(writer.clone(), shutdown.clone());

                        // 启动读取循环（持续到断线）
                        Self::run_read_loop(
                            ws_read,
                            tx.clone(),
                            event_tx.clone(),
                            writer.clone(),
                            depth_cache.clone(),
                            ticker_cache.clone(),
                            shutdown.clone(),
                        )
                        .await;

                        // 清理：清空共享writer、就绪信号复位（下游据此观测行情流终止）
                        *ws_writer_slot.lock().await = None;
                        ready.send_replace(false);
                        ping_handle.abort();
                        tracing::warn!("Binance WebSocket read loop exited, will reconnect");
                        disconnect_notify.notify_waiters();
                    }
                    Err(e) => {
                        attempt += 1;
                        *last_error.lock() = Some(e.to_string());
                        // 重连耗尽不再退出：live 交易里行情流死了 = worker 假活
                        // （引擎永不到 bar、永不动单但状态仍 running）。监督任务
                        // 存在的意义就是无限期把它拉回来；退避已封顶，断网场景
                        // 只是最多每 max_backoff 一次的廉价 TCP 尝试。
                        // ponytail: 升级路径是把 max_retries 语义改成「告警阈值」配置透出
                        if attempt > reconnect_cfg.max_retries {
                            if attempt.is_multiple_of(10) {
                                tracing::error!(
                                    attempt,
                                    error = %e,
                                    "Binance 行情 WS 持续重连失败（不放弃）"
                                );
                            }
                        } else {
                            tracing::warn!(
                                "Binance WebSocket connect failed (attempt {}): {}",
                                attempt,
                                e
                            );
                        }
                        backoff = next_backoff(backoff, &reconnect_cfg);
                    }
                }
            }
        });
        *self.market_stream_handle.lock().await = Some(handle);

        Ok(())
    }

    /// Ping 保活任务：定时向 ws 写入 ping 帧，断线时退出。
    ///
    /// 对端 WS 栈按 RFC 6455 自动回 Pong（与订阅无关），Pong 到达读循环即刷新
    /// StallWatch（M6 死流看门狗）——本任务只负责敲钟，判定在读循环侧。
    fn spawn_ping_task(
        writer: Arc<Mutex<super::rest::WsSink>>,
        shutdown: Arc<Notify>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut ticker = interval(super::WS_PING_INTERVAL);
            loop {
                tokio::select! {
                    _ = shutdown.notified() => break,
                    _ = ticker.tick() => {
                        let mut w = writer.lock().await;
                        if w.send(Message::Ping(Vec::new())).await.is_err() {
                            break;
                        }
                    }
                }
            }
        })
    }

    /// 读取循环：解析消息后更新缓存并通过 market_tx 转发；
    /// 断线（读取或写入失败）或收到 shutdown 信号后返回。
    ///
    /// M5：文本消息先经 deri 分流（markPrice 推流 → 事件口），未命中才走
    /// 行情解析。deri 事件走 try_send——时效性信息，事件通道满时丢弃本条
    /// 绝不背压阻塞 WS 读循环（与行情通道丢帧同哲学）。
    ///
    /// M6：死流看门狗——任何成功入站帧（数据帧 / 服务器 Ping / 本方 Ping 的
    /// Pong）刷新 StallWatch；超过 [`super::WS_STALL_TIMEOUT`] 无入站帧即判死流
    /// （半开连接的唯一可靠特征），主动 return 走上方监督任务的清理 + 重连。
    async fn run_read_loop(
        mut ws_read: super::rest::WsRead,
        tx: mpsc::Sender<WsMessage>,
        event_tx: mpsc::Sender<ExchangeEvent>,
        writer: Arc<Mutex<super::rest::WsSink>>,
        depth_cache: Arc<std::sync::Mutex<HashMap<String, DepthSnapshot>>>,
        ticker_cache: Arc<std::sync::Mutex<HashMap<String, Ticker>>>,
        shutdown: Arc<Notify>,
    ) {
        let mut stall = super::StallWatch::new();
        loop {
            tokio::select! {
                _ = shutdown.notified() => return,
                _ = tokio::time::sleep_until(stall.deadline()) => {
                    tracing::warn!(
                        timeout_secs = super::WS_STALL_TIMEOUT.as_secs(),
                        "Binance 行情 WS 死流超时（连接在但入站静止），主动断开重连"
                    );
                    return;
                }
                msg = ws_read.next() => {
                    let Some(msg) = msg else { return; };
                    // Err 说明 TCP 层已报错，交给下方分支走断线路径，无需刷新看门狗
                    if msg.is_ok() {
                        stall.on_frame();
                    }
                    match msg {
                        Ok(Message::Text(text)) => {
                            if let Some(deri_event) = super::deri_stream::parse_deri_event(&text) {
                                // 事件通道满 = 消费方落后，丢最廉价的推流帧（下一秒就有新的）
                                match event_tx.try_send(deri_event) {
                                    Err(mpsc::error::TrySendError::Closed(_)) => return,
                                    Err(mpsc::error::TrySendError::Full(_)) => {
                                        tracing::debug!("deri 推流事件被丢弃（事件通道满）")
                                    }
                                    Ok(()) => {}
                                }
                            } else if let Ok(parsed) = parse_ws_message(&text) {
                                // 缓存：深度 / Ticker（std Mutex 临界区内无 await，无死锁面）
                                match &parsed {
                                    WsMessage::Depth(d) => {
                                        depth_cache
                                            .lock()
                                            .expect("depth cache poisoned")
                                            .insert(d.symbol.to_string(), d.clone());
                                    }
                                    WsMessage::Ticker(t) => {
                                        ticker_cache
                                            .lock()
                                            .expect("ticker cache poisoned")
                                            .insert(t.symbol.to_string(), t.clone());
                                    }
                                    _ => {}
                                }
                                if tx.send(parsed).await.is_err() {
                                    return;
                                }
                            }
                        }
                        Ok(Message::Ping(data)) => {
                            // 按 Binance 协议回 Pong
                            let mut w = writer.lock().await;
                            if w.send(Message::Pong(data)).await.is_err() {
                                return;
                            }
                            let _ = tx.send(WsMessage::Pong).await;
                        }
                        Ok(Message::Close(_)) => return,
                        Err(e) => {
                            tracing::warn!("Binance WebSocket read error: {}", e);
                            return;
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    /// 通过共享 writer 发送订阅消息
    async fn send_subscribe_msg(
        writer: &Arc<Mutex<super::rest::WsSink>>,
        streams: Vec<String>,
    ) -> Result<(), ExchangeError> {
        let msg = serde_json::json!({
            "method": "SUBSCRIBE",
            "params": streams,
            "id": now_ms(),
        });
        let payload =
            serde_json::to_string(&msg).map_err(|e| ExchangeError::ParseError(e.to_string()))?;
        let mut w = writer.lock().await;
        w.send(Message::Text(payload))
            .await
            .map_err(|e| ExchangeError::WebSocket(e.to_string()))?;
        Ok(())
    }

    /// 构造交易对 stream 名称列表
    ///
    /// `kline_interval` 必须是 Binance 合法周期串（如 "1m"/"15m"/"1h"/"1d"）。
    /// 非法值会被 Binance 静默忽略（订阅成功、零推送），与带斜杠 symbol 同陷阱，
    /// 因此由调用方（LiveDriver::new）在构造期校验合法性。
    ///
    /// `include_deri`：M5 起合约域每品种附带标记价流（`{sym}@markPrice@1s`，
    /// 1 条/秒——按品种定向订阅，testnet 全市场数组流实测不含主要品种）；现货域
    /// 无此流（调用方传 is_futures 判定）。
    pub(super) fn build_streams(
        symbols: &[Symbol],
        kline_interval: &str,
        include_deri: bool,
        include_kline: bool,
    ) -> Vec<String> {
        symbols
            .iter()
            .flat_map(|s| {
                let lower = super::binance_stream_symbol(s);
                let mut streams = vec![
                    format!("{lower}@depth@100ms"),
                    format!("{lower}@ticker"),
                    format!("{lower}@trade"),
                ];
                if include_kline {
                    streams.push(format!("{lower}@kline_{kline_interval}"));
                }
                if include_deri {
                    streams.push(format!("{lower}@markPrice@1s"));
                }
                streams
            })
            .collect()
    }

    /// 记录已订阅的 symbol，重连时用于重新订阅（trait 方法体自冻结壳 subscribe 归位）
    pub(crate) async fn subscribe(&self, symbols: &[Symbol]) -> Result<(), ExchangeError> {
        {
            let mut sub = self.subscribed_symbols.lock().await;
            for s in symbols {
                if !sub.iter().any(|x| x.to_string() == s.to_string()) {
                    sub.push(s.clone());
                }
            }
        }

        // 立即 clone 释放锁：下方 ws_writer 的 await 不能被打锁的 guard 拖成非 Send future
        let interval = self
            .kline_interval
            .lock()
            .expect("kline interval poisoned")
            .clone();
        let streams = Self::build_streams(
            symbols,
            &interval,
            self.is_futures() && self.subscribe_kline_and_derivatives,
            self.subscribe_kline_and_derivatives,
        );
        tracing::info!("Subscribing to {} streams", streams.len());

        // 通过共享 writer 发送订阅消息
        let writer_opt = self.ws_writer.lock().await.clone();
        match writer_opt {
            Some(writer) => Self::send_subscribe_msg(&writer, streams).await,
            None => {
                // WebSocket 尚未建立，消息将在重连后由 start_ws 循环中的重新订阅逻辑发出
                tracing::warn!("WebSocket not ready; subscription will be applied on reconnect");
                Ok(())
            }
        }
    }

    /// 订单簿订阅（装配逻辑全在 book.rs；此处只做能力面 → 会话固有方法的落点）
    pub(crate) async fn subscribe_book(
        &self,
        symbol: Symbol,
    ) -> Result<Arc<tokio::sync::RwLock<axon_book::Book>>, ExchangeError> {
        super::book::subscribe_book(self, symbol).await
    }

    /// 拉 K 线（公开端点；合约域判定收口 endpoints.futures_rest）
    pub(crate) async fn fetch_ohlcv(
        &self,
        symbol: &Symbol,
        interval: &str,
        limit: usize,
    ) -> Result<Vec<Bar>, ExchangeError> {
        // klines 是公开接口，优先用合约域（rest_base_url 落在合约域时），否则现货域
        let (base_url, path) = if self.endpoints.futures_rest {
            (self.fapi_base_url().to_string(), "/fapi/v1/klines")
        } else {
            (self.config.rest_base_url.clone(), "/api/v3/klines")
        };
        let url = format!(
            "{base_url}{path}?symbol={}&interval={interval}&limit={limit}",
            super::binance_rest_symbol(symbol),
        );
        let resp = self.client.get(&url).send().await?;
        let status = resp.status();
        let body: serde_json::Value = resp.json().await?;
        if !status.is_success() {
            let code = body["code"].as_i64().unwrap_or(-1);
            let msg = body["msg"].as_str().unwrap_or("unknown error");
            return Err(ExchangeError::ApiError {
                code: code as i32,
                message: msg.to_string(),
            });
        }

        let arr = body.as_array().ok_or_else(|| {
            ExchangeError::ParseError("fetch_ohlcv: response is not an array".into())
        })?;

        let bars: Vec<Bar> = arr
            .iter()
            .filter_map(|k| {
                // Binance kline: [open_time, open, high, low, close, volume, ...]
                let open_time = k.get(0)?.as_i64()?;
                Some(Bar {
                    timestamp: Timestamp::from_millis(open_time),
                    open: Price::from_f64(k.get(1)?.as_str()?.parse().ok()?),
                    high: Price::from_f64(k.get(2)?.as_str()?.parse().ok()?),
                    low: Price::from_f64(k.get(3)?.as_str()?.parse().ok()?),
                    close: Price::from_f64(k.get(4)?.as_str()?.parse().ok()?),
                    volume: Quantity::from_f64(k.get(5)?.as_str()?.parse().ok()?),
                })
            })
            .collect();

        Ok(bars)
    }
}

/// 计算下一次退避时长，上限为 max_backoff
fn next_backoff(current: Duration, cfg: &ReconnectConfig) -> Duration {
    let next = Duration::from_secs_f64(current.as_secs_f64() * cfg.backoff_multiplier);
    if next > cfg.max_backoff {
        cfg.max_backoff
    } else {
        next
    }
}

/// 解析 Binance WebSocket 推送消息
fn parse_ws_message(text: &str) -> Result<WsMessage, serde_json::Error> {
    let v: serde_json::Value = serde_json::from_str(text)?;

    // Ping/Pong
    if v.get("ping").is_some() || v.get("result").is_some() {
        return Ok(WsMessage::Pong);
    }

    let event = v.get("e").and_then(|e| e.as_str()).unwrap_or("");

    match event {
        "24hrTicker" => {
            let symbol = v.get("s").and_then(|s| s.as_str()).unwrap_or("");
            let ticker = Ticker {
                symbol: Symbol::new(symbol),
                bid: v
                    .get("b")
                    .and_then(|b| b.as_str())
                    .unwrap_or("0")
                    .parse()
                    .unwrap_or_default(),
                ask: v
                    .get("a")
                    .and_then(|a| a.as_str())
                    .unwrap_or("0")
                    .parse()
                    .unwrap_or_default(),
                last: v
                    .get("c")
                    .and_then(|c| c.as_str())
                    .unwrap_or("0")
                    .parse()
                    .unwrap_or_default(),
                volume_24h: v
                    .get("v")
                    .and_then(|vol| vol.as_str())
                    .unwrap_or("0")
                    .parse()
                    .unwrap_or_default(),
                timestamp_ms: now_ms(),
            };
            Ok(WsMessage::Ticker(ticker))
        }
        "depthUpdate" => {
            let symbol = v.get("s").and_then(|s| s.as_str()).unwrap_or("");
            let bids = parse_price_level_array(v.get("b"));
            let asks = parse_price_level_array(v.get("a"));
            Ok(WsMessage::Depth(DepthSnapshot {
                symbol: Symbol::new(symbol),
                bids,
                asks,
                timestamp_ms: now_ms(),
            }))
        }
        "trade" | "aggTrade" => {
            let symbol = v.get("s").and_then(|s| s.as_str()).unwrap_or("");
            let price = v
                .get("p")
                .and_then(|p| p.as_str())
                .unwrap_or("0")
                .parse()
                .unwrap_or_default();
            let quantity = v
                .get("q")
                .and_then(|q| q.as_str())
                .unwrap_or("0")
                .parse()
                .unwrap_or_default();
            let side = if v.get("m").and_then(|m| m.as_bool()).unwrap_or(false) {
                crate::types::Side::Sell
            } else {
                crate::types::Side::Buy
            };
            Ok(WsMessage::Trade(crate::types::Trade {
                symbol: Symbol::new(symbol),
                price,
                quantity,
                side,
                timestamp_ms: now_ms(),
            }))
        }
        "kline" => {
            let symbol = v.get("s").and_then(|s| s.as_str()).unwrap_or("");
            let k = v.get("k").unwrap_or(&serde_json::Value::Null);
            let interval = k.get("i").and_then(|i| i.as_str()).unwrap_or("");
            let is_closed = k.get("x").and_then(|x| x.as_bool()).unwrap_or(false);
            // `k.t` 是 K 线**起始时间**（毫秒）。内核聚合器用它做去重 / 缺口检测 /
            // 收市时刻推导，不能用接收时刻（此前误用 Utc::now()）。字段缺失时
            // 退回当前时间，保证不 panic。
            let bar_timestamp = k.get("t").and_then(|t| t.as_i64()).unwrap_or_else(now_ms);
            Ok(WsMessage::Kline(crate::types::Kline {
                symbol: Symbol::new(symbol),
                interval: interval.to_string(),
                open: k
                    .get("o")
                    .and_then(|o| o.as_str())
                    .unwrap_or("0")
                    .parse()
                    .unwrap_or_default(),
                high: k
                    .get("h")
                    .and_then(|h| h.as_str())
                    .unwrap_or("0")
                    .parse()
                    .unwrap_or_default(),
                low: k
                    .get("l")
                    .and_then(|l| l.as_str())
                    .unwrap_or("0")
                    .parse()
                    .unwrap_or_default(),
                close: k
                    .get("c")
                    .and_then(|c| c.as_str())
                    .unwrap_or("0")
                    .parse()
                    .unwrap_or_default(),
                volume: k
                    .get("v")
                    .and_then(|v| v.as_str())
                    .unwrap_or("0")
                    .parse()
                    .unwrap_or_default(),
                timestamp_ms: bar_timestamp,
                is_closed,
            }))
        }
        "executionReport" | "executionReportAlgo" => {
            let client_order_id = v.get("c").and_then(|c| c.as_str()).unwrap_or("");
            let status_str = v.get("X").and_then(|x| x.as_str()).unwrap_or("");
            let filled_qty = v
                .get("z")
                .and_then(|z| z.as_str())
                .unwrap_or("0")
                .parse()
                .unwrap_or_default();
            let avg_price = v
                .get("Z")
                .and_then(|z| z.as_str())
                .unwrap_or("0")
                .parse()
                .unwrap_or_default();
            let status = match status_str {
                "NEW" => OrderStatus::Acknowledged,
                "PARTIALLY_FILLED" => OrderStatus::PartiallyFilled {
                    filled_qty,
                    avg_price,
                },
                "FILLED" => OrderStatus::Filled {
                    filled_qty,
                    avg_price,
                },
                "CANCELED" | "CANCELLED" => OrderStatus::Cancelled { filled_qty },
                "REJECTED" => OrderStatus::Rejected {
                    reason: v
                        .get("r")
                        .and_then(|r| r.as_str())
                        .unwrap_or("rejected")
                        .to_string(),
                },
                _ => OrderStatus::Pending,
            };
            Ok(WsMessage::OrderUpdate(crate::types::OrderUpdate {
                order_id: v
                    .get("i")
                    .and_then(|i| i.as_str())
                    .unwrap_or("")
                    .to_string(),
                client_order_id: OrderId(
                    uuid::Uuid::parse_str(client_order_id).unwrap_or_default(),
                ),
                status,
                filled_qty,
                avg_price: Some(avg_price),
                // 现货 `executionReport` 的 `n` 是手续费，但返佣币可能是 BNB（`N`）；
                // 影子账本只按 USDT 计价，这里不猜币种，留 0。
                fee: Decimal::ZERO,
                // 现货侧暂不透出原生成交号：现货成交对账还没有消费方
                trade_id: None,
                timestamp_ms: now_ms(),
            }))
        }
        _ => Ok(WsMessage::Ping),
    }
}

/// 解析 Binance 价格层数组 `[["price","qty"], ...]`
pub(crate) fn parse_price_level_array(val: Option<&serde_json::Value>) -> Vec<(Decimal, Decimal)> {
    val.and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let price = item.get(0)?.as_str()?.parse().ok()?;
                    let qty = item.get(1)?.as_str()?.parse().ok()?;
                    Some((price, qty))
                })
                .collect()
        })
        .unwrap_or_default()
}
