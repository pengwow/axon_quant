//! 用户数据流域：listenKey 生命周期 + 合约 ORDER_TRADE_UPDATE 接入。
//!
//! 旧冻结壳 `adapters/binance.rs` L760-1130（常量/自由 fn/监督任务）与
//! L1101-1184（事件解析）归位（Task 0.9 搬运表）。方法体逐行沿用，机械适配：
//! - WS 入口 `user_stream_ws_base(&config)` 自由 fn 随品牌字段下沉收编为
//!   `BinanceEndpoints::user_stream_ws`（config.rs，URL 逐字符保真），监督任务
//!   改由调用方传入已推断的基址；
//! - `open_ws` 从冻结壳关联函数改为 session/binance/mod.rs 的共享自由 fn。

use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex as PkMutex;
use reqwest::Client;
use rust_decimal::Decimal;
use tokio::sync::{Mutex, Notify, mpsc, watch};
use tokio::time::{Duration, interval_at};
use tokio_tungstenite::tungstenite::Message;

use super::user_events::{self, UserEvent};
use crate::ability::types::ExchangeEvent;
use crate::error::ExchangeError;
use crate::session::binance::BinanceSession;
use crate::types::{ExchangeConfig, OrderId, OrderStatus, OrderUpdate, WsMessage};

/// listenKey 续期周期：Binance 要求 60 分钟内至少续期一次，25 分钟留足抖动余量
const LISTEN_KEY_KEEPALIVE: Duration = Duration::from_secs(25 * 60);
/// user data stream 重连的初始退避与上限
const USER_STREAM_INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const USER_STREAM_MAX_BACKOFF: Duration = Duration::from_secs(30);
/// 续期连续失败达到该次数即视为 key 已不可用：重建 listenKey 并重连
const KEEPALIVE_MAX_FAILURES: u32 = 3;
/// 连接稳定超过该时长才把退避清零，避免「连上即断」时 1 秒一次地打交易所
const USER_STREAM_STABLE_AFTER: Duration = Duration::from_secs(60);
/// connect() 等 user data stream 建立的上限
///
/// ready 链路 = POST listenKey（REST）+ WS 握手：testnet 慢时单次 REST 就可能
/// 超过 15s，且监督任务自带指数退避重试。5s 的旧值在正常网络下刚好卡住，
/// 慢网络下必然误报。30s 覆盖「一次退避重试 + 慢 REST + 慢握手」的最坏常规路径。
pub(crate) const USER_STREAM_READY_TIMEOUT: Duration = Duration::from_secs(30);

fn user_stream_api_error(status: reqwest::StatusCode, body: &serde_json::Value) -> ExchangeError {
    ExchangeError::ApiError {
        code: body["code"].as_i64().unwrap_or(status.as_u16() as i64) as i32,
        message: body["msg"].as_str().unwrap_or("unknown error").to_string(),
    }
}

/// `POST /fapi/v1/listenKey`：只带 `X-MBX-APIKEY`，**没有签名参数**
///
/// fapi 基址由调用方从 endpoints 传入（品牌判定已在构造期收口 config.rs）。
async fn create_listen_key(
    config: &ExchangeConfig,
    client: &Client,
    fapi_base: &str,
) -> Result<String, ExchangeError> {
    let url = format!("{fapi_base}/fapi/v1/listenKey");
    let resp = client
        .post(&url)
        .header("X-MBX-APIKEY", config.api_key.as_str())
        .send()
        .await?;
    let status = resp.status();
    let body: serde_json::Value = resp.json().await?;
    if !status.is_success() {
        return Err(user_stream_api_error(status, &body));
    }
    body["listenKey"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| ExchangeError::ParseError("listenKey 响应缺 listenKey 字段".into()))
}

/// `PUT /fapi/v1/listenKey`：续期（同样只带 API key，无签名）
async fn put_listen_key(
    config: &ExchangeConfig,
    client: &Client,
    fapi_base: &str,
) -> Result<(), ExchangeError> {
    let url = format!("{fapi_base}/fapi/v1/listenKey");
    let resp = client
        .put(&url)
        .header("X-MBX-APIKEY", config.api_key.as_str())
        .send()
        .await?;
    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        let body: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        return Err(user_stream_api_error(status, &body));
    }
    Ok(())
}

/// `DELETE /fapi/v1/listenKey`：断开时释放 key
pub(crate) async fn delete_listen_key(
    config: &ExchangeConfig,
    client: &Client,
    fapi_base: &str,
) -> Result<(), ExchangeError> {
    let url = format!("{fapi_base}/fapi/v1/listenKey");
    let resp = client
        .delete(&url)
        .header("X-MBX-APIKEY", config.api_key.as_str())
        .send()
        .await?;
    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        let body: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        return Err(user_stream_api_error(status, &body));
    }
    Ok(())
}

/// 复用内存里的 listenKey；没有才去申请新的
async fn ensure_listen_key(
    config: &ExchangeConfig,
    client: &Client,
    fapi_base: &str,
    slot: &Arc<PkMutex<Option<String>>>,
) -> Result<String, ExchangeError> {
    if let Some(key) = slot.lock().clone() {
        return Ok(key);
    }
    let key = create_listen_key(config, client, fapi_base).await?;
    *slot.lock() = Some(key.clone());
    tracing::info!("Binance 合约 user data stream: listenKey 已获取");
    Ok(key)
}

/// user data stream 监督任务：拿 key → 连 WS → 读回报 → 25 分钟续期 → 断线退避重连
// 11 个参数为监督任务需要的并行上下文，打包 struct 属于纯样板
#[allow(clippy::too_many_arguments)]
async fn run_user_stream(
    config: ExchangeConfig,
    client: Client,
    ws_base: String,
    fapi_base: String,
    listen_key: Arc<PkMutex<Option<String>>>,
    tx: mpsc::Sender<WsMessage>,
    event_tx: mpsc::Sender<ExchangeEvent>,
    connected: Arc<Mutex<bool>>,
    shutdown: Arc<Notify>,
    ready: watch::Sender<bool>,
    last_error: Arc<PkMutex<Option<String>>>,
) {
    let mut backoff = USER_STREAM_INITIAL_BACKOFF;
    let mut attempt: u32 = 0;
    // 是否已成功建立过流：区分「进程内首次建流」与「重连」。首次建流没有
    // 丢失窗口，不发 SessionRebuilt；其后每次重连成功都要发（见下）。
    let mut ever_connected = false;
    // 只反映本轮监督任务的状态，不吃上一轮 connect 留下的历史值
    *last_error.lock() = None;

    'supervisor: loop {
        if !*connected.lock().await {
            break;
        }
        if attempt > 0 {
            tokio::select! {
                _ = shutdown.notified() => break,
                _ = tokio::time::sleep(backoff) => {}
            }
            if !*connected.lock().await {
                break;
            }
        }

        let key = match ensure_listen_key(&config, &client, &fapi_base, &listen_key).await {
            Ok(key) => key,
            Err(err) => {
                attempt += 1;
                *last_error.lock() = Some(err.to_string());
                // 长时间断网时不刷屏：前 3 次 + 每 10 次记一条
                if attempt <= 3 || attempt.is_multiple_of(10) {
                    tracing::warn!(attempt, error = %err, "Binance user data stream: 获取 listenKey 失败");
                }
                backoff = (backoff * 2).min(USER_STREAM_MAX_BACKOFF);
                continue;
            }
        };

        let url = format!("{ws_base}/{key}");
        let (mut write, mut read) = match super::open_ws(&url, config.proxy.as_deref()).await {
            Ok(pair) => pair,
            Err(err) => {
                attempt += 1;
                *last_error.lock() = Some(err.to_string().replace(&key, "<listenKey>"));
                // 握手失败必须作废旧 key，否则 key 服务端已过期（断网超 60min 且
                // 没收到 ListenKeyExpired 事件）时，下一轮 ensure_listen_key 复用
                // 同一个过期 key 握手、再失败，陷入无限循环、回报永久断流。
                // 作废的代价只是重连时多一次 POST listenKey。
                listen_key.lock().take();
                if attempt <= 3 || attempt.is_multiple_of(10) {
                    // 握手错误可能把含 listenKey 的 URL 带进 message，先脱敏再打日志
                    let redacted = err.to_string().replace(&key, "<listenKey>");
                    tracing::warn!(attempt, error = %redacted, "Binance user data stream: 连接失败");
                }
                backoff = (backoff * 2).min(USER_STREAM_MAX_BACKOFF);
                continue;
            }
        };

        tracing::info!("Binance 合约 user data stream 已连接");
        *last_error.lock() = None;
        ready.send_replace(true);
        // 重连（非首次建流）成功后发 SessionRebuilt：重连期间（断流到新流建立，
        // 含 listenKey 过期触发整体重建的窗口）可能丢事件，交易所不会重播，
        // SessionRebuilt 是消费方的全量快照对账触发器。
        // 顺序语义：「先刷挂起、再对账」——账户域事件（Balance/Position/MarginCall）
        // 与 SessionRebuilt 同走 event_tx，mpsc 保序，消费方必然先收到重建前的
        // 账户事件再收到本事件；订单回报走 tx 通道与统一事件口无顺序保证，挂起的
        // 旧回报由消费方在对账前清空（live_driver 的 SessionRebuilt 处理第一步）。
        // 会话侧不含 OrderLifecycleManager 实例（lifecycle.rs 属旧 adapter 桥接面，
        // live 路径未接线，也从未有 flush/mark_pending 接口），无可 flush 的挂起态；
        // 挂起订单在断流窗口的漏账由消费方的全量快照对账兜底。
        let is_reconnect = ever_connected;
        ever_connected = true;
        if is_reconnect
            && event_tx
                .send(ExchangeEvent::SessionRebuilt {
                    timestamp_ms: crate::types::now_ms(),
                })
                .await
                .is_err()
        {
            // 消费端已销毁 = 进程在收尾，跳出外层循环走退出清理
            break 'supervisor;
        }
        let connected_at = tokio::time::Instant::now();
        let mut keepalive = interval_at(
            tokio::time::Instant::now() + LISTEN_KEY_KEEPALIVE,
            LISTEN_KEY_KEEPALIVE,
        );
        keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // M6 死流看门狗：user 流业务事件稀疏（不下单可以几分钟无一根业务帧），
        // 链路活性只能靠自己的协议层 Ping——每 WS_PING_INTERVAL 发一次，对端栈
        // 自动回 Pong 刷新 StallWatch；WS_STALL_TIMEOUT 无任何入站帧即判死流。
        let mut stall = super::StallWatch::new();
        let mut ws_ping = interval_at(
            tokio::time::Instant::now() + super::WS_PING_INTERVAL,
            super::WS_PING_INTERVAL,
        );
        // 服务端明确说过 key 失效 / 续期连续失败：下一轮必须重新 POST
        let mut need_new_key = false;

        loop {
            tokio::select! {
                _ = shutdown.notified() => break,
                _ = ws_ping.tick() => {
                    // 本地写失败只意味着 TCP 已断（读侧也会很快感知），break 走重连
                    if let Err(err) = write.send(Message::Ping(Vec::new())).await {
                        tracing::warn!(error = %err, "Binance user data stream: 发 Ping 失败");
                        break;
                    }
                }
                _ = tokio::time::sleep_until(stall.deadline()) => {
                    tracing::warn!(
                        timeout_secs = super::WS_STALL_TIMEOUT.as_secs(),
                        "Binance user data stream 死流超时（连接在但入站静止），主动断开重连"
                    );
                    break;
                }
                _ = keepalive.tick() => {
                    // 续期失败立刻做短重试（不是等下一个 25 分钟）：listenKey 只有
                    // 60 分钟寿命，等下一轮再试就已经过期了。
                    let mut last_error = None;
                    let mut renewed = false;
                    for attempt in 1..=KEEPALIVE_MAX_FAILURES {
                        match put_listen_key(&config, &client, &fapi_base).await {
                            Ok(()) => {
                                renewed = true;
                                break;
                            }
                            Err(err) => {
                                last_error = Some(err.to_string());
                                if attempt < KEEPALIVE_MAX_FAILURES {
                                    tracing::warn!(
                                        attempt,
                                        error = %err,
                                        "Binance user data stream: listenKey 续期失败，5s 后重试"
                                    );
                                    tokio::time::sleep(Duration::from_secs(5)).await;
                                }
                            }
                        }
                    }
                    if !renewed {
                        // 连续 3 次失败基本等于 key 已死：重建 listenKey 并重连，记 error 不 panic
                        tracing::error!(
                            failures = KEEPALIVE_MAX_FAILURES,
                            error = last_error.as_deref().unwrap_or("unknown"),
                            "Binance user data stream: listenKey 续期连续失败，重建 listenKey"
                        );
                        need_new_key = true;
                        break;
                    }
                }
                message = read.next() => {
                    // 任意成功入站帧（业务事件 / 服务器 Ping / 本方 Pong）都证明
                    // 链路活着：先刷新看门狗再分类，落到任何现有分支都不重复处理
                    if matches!(message, Some(Ok(_))) {
                        stall.on_frame();
                    }
                    match message {
                        Some(Ok(Message::Text(text))) => {
                            match serde_json::from_str::<serde_json::Value>(&text) {
                                Ok(v) => match user_events::classify_user_event(&v) {
                                    Some(UserEvent::Order(update)) => {
                                        // 订单域事件走原有 WsMessage 通道：网关从里面筛 OrderUpdate。
                                        // 顺序铁律：manager 消费订单事件先于账户域事件，监督循环
                                        // 单线程处理，天然保持到达序。
                                        if tx.send(WsMessage::OrderUpdate(update)).await.is_err() {
                                            // 消费端已销毁 = 进程在收尾，直接退出并释放 key
                                            break 'supervisor;
                                        }
                                    }
                                    Some(UserEvent::Account(update)) => {
                                        // 账户域事件走统一事件口（余额/持仓逐条化）
                                        for event in user_events::map_account_update(&update) {
                                            if event_tx.send(event).await.is_err() {
                                                break 'supervisor;
                                            }
                                        }
                                    }
                                    Some(UserEvent::MarginCall(raw)) => {
                                        if let Some(event) = user_events::map_margin_call(&raw)
                                            && event_tx.send(event).await.is_err()
                                        {
                                            break 'supervisor;
                                        }
                                    }
                                    Some(UserEvent::ListenKeyExpired) => {
                                        tracing::warn!(
                                            "Binance user data stream: listenKey 过期，重建并重连"
                                        );
                                        need_new_key = true;
                                        break;
                                    }
                                    // 非账户域事件（行情心跳等）直接忽略
                                    None => {}
                                },
                                Err(err) => {
                                    tracing::warn!(error = %err, "Binance user data stream: 收到非 JSON 消息");
                                }
                            }
                        }
                        Some(Ok(Message::Ping(data))) => {
                            if let Err(err) = write.send(Message::Pong(data)).await {
                                tracing::warn!(error = %err, "Binance user data stream: 回 Pong 失败");
                                break;
                            }
                        }
                        Some(Ok(Message::Close(_))) | None => break,
                        Some(Err(err)) => {
                            tracing::warn!(error = %err, "Binance user data stream: 读取失败");
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }

        // 连接已断：先对 connect() 侧标记「未就绪」，重连成功后再置回 true
        ready.send_replace(false);
        if need_new_key {
            // 旧 key 已失效，丢弃内存值让下一轮重新申请
            listen_key.lock().take();
        }
        if !*connected.lock().await {
            break;
        }

        // 稳定连接过一段时间的断开按首次重连处理；连上即断的则继续指数退避
        if connected_at.elapsed() >= USER_STREAM_STABLE_AFTER {
            attempt = 1;
            backoff = USER_STREAM_INITIAL_BACKOFF;
        } else {
            attempt += 1;
            backoff = (backoff * 2).min(USER_STREAM_MAX_BACKOFF);
        }
        if attempt <= 3 || attempt.is_multiple_of(10) {
            tracing::warn!(attempt, "Binance user data stream 断开，准备重连");
        }
    }

    // 退出（shutdown / 通道关闭）：先撤「就绪」标记，再主动释放 key
    ready.send_replace(false);
    if listen_key.lock().take().is_some() {
        let _ = delete_listen_key(&config, &client, &fapi_base).await;
    }
}

impl BinanceSession {
    /// 启动合约 user data stream（成交 / 撤单回报的来源）
    ///
    /// 现货分支本阶段明确不支持：`/api/v3/userDataStream` 的生命周期与这里相同，
    /// 但现货 `executionReport` 报文字段与合约 `ORDER_TRADE_UPDATE` 不同，未经
    /// testnet 验证不做猜测。现货行情路径不受影响（`connect` 只在合约下调用本方法）。
    pub(crate) async fn start_user_stream(&self) -> Result<(), ExchangeError> {
        if !self.is_futures() {
            return Err(ExchangeError::ConnectionFailed(
                "Binance 现货 user data stream 暂不支持（仅合约可用）".into(),
            ));
        }

        // 重连（connect 被再次调用）时先停掉上一轮的监督任务，避免两个任务同抢一条流。
        self.user_stream_ready.send_replace(false);
        if let Some(handle) = self.user_stream_handle.lock().await.take() {
            handle.abort();
        }

        let config = self.config.clone();
        let client = self.client.clone();
        // WS 基址与 fapi 基址已在构造期推断（endpoints），监督任务内不再做品牌判定
        let ws_base = self.endpoints.user_stream_ws.clone();
        let fapi_base = self.endpoints.fapi_base_url.clone();
        let listen_key = self.listen_key.clone();
        let tx = self.market_tx.clone();
        let event_tx = self.event_tx.clone();
        let connected = self.connected.clone();
        let shutdown = self.shutdown.clone();
        let ready = self.user_stream_ready.clone();
        let last_error = self.user_stream_last_error.clone();

        // 先把 listenKey 拿到手：失败要让 connect() 直接报错，而不是静默地收不到回报。
        ensure_listen_key(&config, &client, &fapi_base, &listen_key).await?;

        let handle = tokio::spawn(async move {
            run_user_stream(
                config, client, ws_base, fapi_base, listen_key, tx, event_tx, connected, shutdown,
                ready, last_error,
            )
            .await;
        });
        *self.user_stream_handle.lock().await = Some(handle);
        Ok(())
    }
}

/// ORDER_TRADE_UPDATE 裸事件 → 统一订单回报（分类器的 Order 分支）。
///
/// 其余事件（ACCOUNT_UPDATE / MARGIN_CALL / listenKeyExpired）由
/// user_events.rs 分类处理；`ACCOUNT_UPDATE` / `MARGIN_CALL` 此前无消费方，
/// M1 Task 1.1 起随本函数同层挂接进统一事件口。
pub(crate) fn order_update_from_raw(v: &serde_json::Value) -> Option<OrderUpdate> {
    let o = v.get("o").unwrap_or(&serde_json::Value::Null);
    let raw_client_id = o.get("c").and_then(|c| c.as_str()).unwrap_or("");
    // 我们的 client order id 就是 Uuid；解析不出来就无法归因到 OMS 订单，跳过。
    let Ok(client_uuid) = uuid::Uuid::parse_str(raw_client_id) else {
        tracing::warn!(
            client_order_id = tail6(raw_client_id),
            "Binance user stream: client order id 不是 Uuid，跳过该条回报"
        );
        return None;
    };

    // `z` 是累计成交量，`ap` 是累计均价（未成交时为空串 → 0）
    let filled_qty = super::decimal_field(o, "z");
    let avg_price = super::decimal_field(o, "ap");
    // `t` 是撮合引擎成交号（与 REST userTrades 的 `id` 同源）。成交号归一
    // 后透传给 gateway，成交对账两侧才会得到同一个键；无成交的事件
    // （NEW / CANCELED 等 `t=0`）或 symbol 缺失都归 None，走合成路径兜底。
    let trade_id = match (
        o.get("s").and_then(|s| s.as_str()),
        o.get("t").and_then(|t| t.as_i64()),
    ) {
        (Some(symbol), Some(native_id)) if native_id > 0 => {
            Some(super::normalized_futures_trade_id(symbol, native_id))
        }
        _ => None,
    };
    let status = match o.get("X").and_then(|x| x.as_str()).unwrap_or("") {
        "NEW" => OrderStatus::Acknowledged,
        "PARTIALLY_FILLED" => OrderStatus::PartiallyFilled {
            filled_qty,
            avg_price,
        },
        "FILLED" => OrderStatus::Filled {
            filled_qty,
            avg_price,
        },
        "CANCELED" | "EXPIRED" => OrderStatus::Cancelled { filled_qty },
        "REJECTED" => OrderStatus::Rejected {
            reason: o
                .get("r")
                .and_then(|r| r.as_str())
                .filter(|r| !r.is_empty() && *r != "NONE")
                .unwrap_or("rejected")
                .to_string(),
        },
        _ => OrderStatus::Pending,
    };
    // `E` 是事件时间（毫秒）；缺失退回当前时间，保证不 panic
    let timestamp = v
        .get("E")
        .and_then(|e| e.as_i64())
        .unwrap_or_else(crate::types::now_ms);

    Some(OrderUpdate {
        order_id: o
            .get("i")
            .and_then(|i| i.as_i64())
            .map(|i| i.to_string())
            .unwrap_or_default(),
        client_order_id: OrderId(client_uuid),
        status,
        filled_qty,
        // 只在真正成交后带均价；NEW / CANCELED 的 `ap` 是 0
        avg_price: (avg_price > Decimal::ZERO).then_some(avg_price),
        // `n` 是本笔增量成交的手续费（USDT-M 结算币为 USDT）
        fee: super::decimal_field(o, "n"),
        trade_id,
        timestamp_ms: timestamp,
    })
}

/// 只留尾部 6 位，日志里不出现完整订单号。
///
/// 外部系统可能经 c 字段透传非 ASCII 客户端单号，字节下标硬切若落在
/// 多字节字符边界内会 panic（user 流监督任务内无 catch_unwind，panic 即
/// 假活）：get 切片失败时退回原串，仅日志变长，不改变控制流。
fn tail6(value: &str) -> &str {
    value.get(value.len().saturating_sub(6)..).unwrap_or(value)
}

#[cfg(test)]
mod tests {
    #[test]
    fn tail6_handles_multibyte_without_panic() {
        use super::tail6;
        // len-6=1 落在首个"中"（字节 0-2）区段中间：旧行为字节硬切必 panic，
        // 新行为退回原串（仅日志变长）
        assert_eq!(tail6("中c中"), "中c中");
        // len-6 恰在字符边界（"ab中中中"长 11，5 是第二个"中"的起点）：正常截尾
        assert_eq!(tail6("ab中中中"), "中中");
        assert_eq!(tail6("中中中中"), "中中");
        assert_eq!(tail6("abcdefgh"), "cdefgh");
    }
}
