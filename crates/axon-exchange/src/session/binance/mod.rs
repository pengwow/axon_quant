//! Binance 会话装配（归位形态，Task 0.9 拆桥完成）。
//!
//! 旧过桥形态（持 `BinanceAdapter` 的 `inner` 锁 + `frozen_adapter` /
//! `income_ledger` 反向通道）已拆除：本模块现在是 Binance 会话的唯一实现点，
//! 原 `adapters/binance.rs` 冻结壳按域拆入本目录（方法体逐行迁移）：
//!
//! - `rest.rs`        REST 请求 / HMAC 签名 / 时钟校准 / 限流归一（`WsSink`/`WsRead` 别名在此）
//! - `config.rs`      `BinanceEndpoints`：品牌端点下沉（fapi/现货基址、user-stream WS 等）
//! - `market.rs`      行情 WSS 监督（重连/退避/ping 保活）+ 解析器 + 订阅 / K 线拉取
//! - `user.rs`        user data stream（listenKey 生命周期、ORDER_TRADE_UPDATE 解析）
//! - `user_events.rs` 用户事件分类：ACCOUNT_UPDATE / MARGIN_CALL → 统一事件
//! - `exec.rs`        下单 / 撤单 / 成交查询 / LOT_SIZE 量化
//! - `account.rs`     资产 / 持仓 / 账户信息 / income 流水
//! - `derivatives.rs` 杠杆 / 保证金模式 / 持仓模式 / 资金费 / OI / 多空比
//! - `domain/`        四域能力 trait 的落地（`ability` 面直调会话方法）
//!
//! connect / disconnect / Drop 编排自冻结壳逐行迁移，仅含 Task 0.9 的中立化
//! 机械适配：时间戳 ms 化、合约域判定改 `endpoints.futures_rest`，共享自由
//! 函数（symbol 归一 / 成交号归一 / decimal 提取 / 合约域守卫）收录于本文件。

pub(crate) mod account;
/// 订单簿增量装配（WS diff 深度 + REST 快照衔接 + 断链自愈）
mod book;
pub(crate) mod config;
/// 衍生数据推流（M5：全市场标记价/资金费，markPriceUpdate 原样透传）
pub(crate) mod deri_stream;
pub(crate) mod derivatives;
mod domain;
pub(crate) mod exec;
pub(crate) mod market;
pub(crate) mod rest;
pub(crate) mod user;
mod user_events;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicI64;

use futures_util::StreamExt;
use parking_lot::Mutex as PkMutex;
use rust_decimal::Decimal;
use tokio::sync::mpsc::{Receiver, Sender};
use tokio::sync::{Mutex, Notify, watch};
use tokio::task::JoinHandle;

use crate::ability::account::AccountQuery;
use crate::ability::derivatives::DerivativesData;
use crate::ability::execution::Execution;
use crate::ability::session::{CapabilitySet, ExchangeSession};
use crate::ability::stream::MarketDataStream;
use crate::ability::types::{ExchangeEvent, Result};
use crate::error::ExchangeError;
use crate::types::{DepthSnapshot, ExchangeConfig, ExchangeId, Symbol, Ticker, WsMessage};

pub(crate) use config::BinanceEndpoints;

/// Binance stage1 能力披露表（原 `CapabilitySet::binance_stage1` 迁入：品牌专属
/// 披露值归位品牌模块，ability 面保持品牌中立）。M2 起披露 amend + 批撤/全撤/
/// 精确查单：amend 走 PUT /fapi/v1/order 原位改单（期货专属，同单改价/改量），
/// 批撤走 DELETE batchOrders（10 单上限分片），全撤走 DELETE /fapi/v1/allOpenOrders，
/// 单查走 /order 双键定位。
pub(crate) const STAGE1_CAPABILITIES: CapabilitySet = CapabilitySet {
    user_events: true,
    amend: true,
    cancel_batch: true,
    cancel_all: true,
    fetch_order: true,
    order_book: true,
    // M5 起披露标记价推流：单品种 <sym>@markPrice@1s 随品种订阅落在行情 WS，事件原样透传
    mark_price_stream: true,
    derivatives_data: true,
    account_view: true,
};

/// Binance 会话（USDⓈ-M 合约 / 现货由 config 路由决定）。
pub struct BinanceSession {
    config: ExchangeConfig,
    /// 构造期推断的品牌端点集（fapi / 现货基址、user-stream WS、持仓路径）
    endpoints: BinanceEndpoints,
    client: reqwest::Client,
    market_tx: Sender<WsMessage>,
    /// 行情帧单次配发（std Mutex：take_market_rx 是 &self 同步方法，
    /// tokio Mutex 的 blocking_lock 在 async ctx 内是 panic 陷阱）
    market_rx: std::sync::Mutex<Option<Receiver<WsMessage>>>,
    /// 深度 / ticker 同步读缓存（std Mutex，临界区内无 await）
    depth_cache: Arc<std::sync::Mutex<HashMap<String, DepthSnapshot>>>,
    ticker_cache: Arc<std::sync::Mutex<HashMap<String, Ticker>>>,
    connected: Arc<Mutex<bool>>,
    subscribed_symbols: Arc<Mutex<Vec<Symbol>>>,
    order_symbols: Mutex<HashMap<String, String>>,
    lot_steps: Mutex<HashMap<String, Decimal>>,
    ws_writer: Arc<Mutex<Option<Arc<Mutex<rest::WsSink>>>>>,
    disconnect_notify: Arc<Notify>,
    shutdown: Arc<Notify>,
    listen_key: Arc<PkMutex<Option<String>>>,
    user_stream_handle: Mutex<Option<JoinHandle<()>>>,
    user_stream_ready: watch::Sender<bool>,
    user_stream_last_error: Arc<PkMutex<Option<String>>>,
    market_stream_handle: Mutex<Option<JoinHandle<()>>>,
    market_stream_ready: watch::Sender<bool>,
    market_stream_last_error: Arc<PkMutex<Option<String>>>,
    time_offset_ms: AtomicI64,
    /// K 线订阅粒度：能力 trait 面在 &self 上设置（domain/market.rs 的
    /// subscribe），监督任务重连重订阅要读到最新值，故走共享锁
    kline_interval: Arc<std::sync::Mutex<String>>,
    /// false = paper 公开行情模式：不启动用户流。默认 true，保持 live 行为。
    user_stream_enabled: bool,
    /// 是否订阅 kline/markPrice；REST 为唯一 K 线来源时关闭，避免重复 bar。
    subscribe_kline_and_derivatives: bool,
    /// 统一事件流生产端（用户事件流桥接在 Task 0.5 接线，此前空转）
    event_tx: Sender<ExchangeEvent>,
    /// take_event_rx 的单次配发（Mutex<Option<_>> 支撑 &self 签名）
    event_rx: Mutex<Option<Receiver<ExchangeEvent>>>,
    /// 订单簿手柄表（symbol → 共享簿）。std Mutex：subscribe_book 临界区内无 await
    books: Arc<std::sync::Mutex<HashMap<String, Arc<tokio::sync::RwLock<axon_book::Book>>>>>,
    /// order book 首次快照同步的就绪超时：生产 15s；单独字段便于测试注入短值
    book_ready_timeout: std::time::Duration,
    /// 订单簿维护任务句柄（disconnect 时统一 abort，避免孤儿任务继续重连）
    book_handles: Mutex<Vec<Arc<JoinHandle<()>>>>,
}

impl BinanceSession {
    pub async fn new(config: ExchangeConfig) -> Result<Self> {
        Self::new_with_market_mode(config, true, true).await
    }

    /// 构造仅公开行情会话：不启动用户数据流，可选择是否订阅 Kline/衍生品。
    /// 专供 paper 行情观察；执行/账户查询在该模式下不可用。
    pub async fn new_public_market(
        config: ExchangeConfig,
        subscribe_kline_and_derivatives: bool,
    ) -> Result<Self> {
        Self::new_with_market_mode(config, false, subscribe_kline_and_derivatives).await
    }

    async fn new_with_market_mode(
        config: ExchangeConfig,
        user_stream_enabled: bool,
        subscribe_kline_and_derivatives: bool,
    ) -> Result<Self> {
        // 事件通道容量与 plan 骨架一致（256）；行情通道沿用冻结壳的 4096。
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(256);
        let (market_tx, market_rx) = tokio::sync::mpsc::channel(4096);
        let client = crate::build_http_client(&config);
        // endpoints 须在 config 被 move 进结构体字面量之前构造（借用顺序）
        let endpoints = BinanceEndpoints::from_config(&config);
        Ok(Self {
            config,
            endpoints,
            client,
            market_tx,
            market_rx: std::sync::Mutex::new(Some(market_rx)),
            depth_cache: Arc::new(std::sync::Mutex::new(HashMap::new())),
            ticker_cache: Arc::new(std::sync::Mutex::new(HashMap::new())),
            connected: Arc::new(Mutex::new(false)),
            subscribed_symbols: Arc::new(Mutex::new(Vec::new())),
            order_symbols: Mutex::new(HashMap::new()),
            lot_steps: Mutex::new(HashMap::new()),
            ws_writer: Arc::new(Mutex::new(None)),
            disconnect_notify: Arc::new(Notify::new()),
            shutdown: Arc::new(Notify::new()),
            listen_key: Arc::new(PkMutex::new(None)),
            user_stream_handle: Mutex::new(None),
            user_stream_ready: watch::Sender::new(false),
            user_stream_last_error: Arc::new(PkMutex::new(None)),
            market_stream_handle: Mutex::new(None),
            market_stream_ready: watch::Sender::new(false),
            market_stream_last_error: Arc::new(PkMutex::new(None)),
            time_offset_ms: AtomicI64::new(0),
            // live 链路须经 set_kline_interval 对齐 KernelConfig.interval，
            // 否则 1h 策略会每分钟收到 1m bar（信号频率放大约 60 倍）
            kline_interval: Arc::new(std::sync::Mutex::new("1m".to_string())),
            user_stream_enabled,
            subscribe_kline_and_derivatives,
            event_tx,
            event_rx: Mutex::new(Some(event_rx)),
            books: Arc::new(std::sync::Mutex::new(HashMap::new())),
            book_ready_timeout: book::BOOK_READY_TIMEOUT,
            book_handles: Mutex::new(Vec::new()),
        })
    }

    /// 会话级 K 线订阅粒度（冻结壳 builder `with_kline_interval` 的运行时形态）。
    ///
    /// 能力 trait 的 subscribe 是 &self 签名，无法再走消费式 builder，因此
    /// 粒度改为会话字段：同样必须在订阅前设置。py 装配（axon-worker）与
    /// E2E 冒烟在订阅前调用，故为公开方法。
    pub fn set_kline_interval(&self, interval: &str) {
        *self.kline_interval.lock().expect("kline interval poisoned") = interval.to_string();
    }

    /// 行情帧接收端单次配发（固有能力位：domain/market.rs 的
    /// `MarketDataStream::take_market_rx` 直呼本方法——固有方法优先于
    /// trait 方法解析，不构成递归）。
    pub(crate) fn take_market_rx(&self) -> Option<Receiver<WsMessage>> {
        self.market_rx.lock().expect("market rx poisoned").take()
    }

    /// 同步读最新深度缓存（py 面 get_depth 的会话内归位点：拆桥前经
    /// frozen_adapter 委托冻结层，现直接读 std Mutex 缓存，无 panic 陷阱）
    ///
    /// 消费者只有 py 绑定（python/binance.rs），纯 Rust 构建下无调用方。
    #[cfg_attr(not(feature = "python"), allow(dead_code))]
    pub(crate) fn sync_read_depth(&self, symbol: &Symbol) -> Option<DepthSnapshot> {
        self.depth_cache
            .lock()
            .expect("depth cache poisoned")
            .get(&symbol.to_string())
            .cloned()
    }

    /// 同步读最新 ticker 缓存（domain/market.rs 的 ticker_snapshot 位）
    pub(crate) fn sync_read_ticker(&self, symbol: &Symbol) -> Option<Ticker> {
        self.ticker_cache
            .lock()
            .expect("ticker cache poisoned")
            .get(&symbol.to_string())
            .cloned()
    }

    /// connect 的用户流阶段；公开行情模式不发起任何 listenKey/WS 请求。
    async fn connect_user_stream_if_enabled(&self) -> Result<()> {
        if !self.is_futures() || !self.user_stream_enabled {
            return Ok(());
        }
        // 先订阅再启动：watch 的当前值会被立刻读到，不会丢通知。
        let mut ready = self.user_stream_ready.subscribe();
        if let Err(err) = self.start_user_stream().await {
            // user stream 起不来就等于拿不到成交回报，不能假装连接成功。
            *self.connected.lock().await = false;
            self.shutdown.notify_waiters();
            if let Some(handle) = self.market_stream_handle.lock().await.take() {
                handle.abort();
            }
            return Err(err);
        }
        // 等回报流真正建立再返回：否则「已连接」之后头几秒的订单回报会静默丢失。
        let established = tokio::time::timeout(user::USER_STREAM_READY_TIMEOUT, async {
            ready.wait_for(|value| *value).await.map(|_| ())
        })
        .await;
        let failure = match established {
            Ok(Ok(())) => None,
            Ok(Err(err)) => Some(format!("user data stream 任务提前退出: {err}")),
            Err(_) => {
                let detail = self
                    .user_stream_last_error
                    .lock()
                    .clone()
                    .map(|e| format!("（最后失败: {e}）"))
                    .unwrap_or_default();
                Some(format!(
                    "user data stream {}s 内未建立{detail}",
                    user::USER_STREAM_READY_TIMEOUT.as_secs()
                ))
            }
        };
        if let Some(reason) = failure {
            *self.connected.lock().await = false;
            self.shutdown.notify_waiters();
            if let Some(handle) = self.market_stream_handle.lock().await.take() {
                handle.abort();
            }
            if let Some(handle) = self.user_stream_handle.lock().await.take() {
                handle.abort();
            }
            return Err(ExchangeError::ConnectionFailed(reason));
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl ExchangeSession for BinanceSession {
    fn exchange(&self) -> ExchangeId {
        self.config.exchange_id
    }

    fn capabilities(&self) -> CapabilitySet {
        STAGE1_CAPABILITIES
    }

    fn take_event_rx(&self) -> Option<Receiver<ExchangeEvent>> {
        // ponytail: mpsc 单订阅者；需要多订阅者时换 broadcast（升级路径：宿主应用
        // 前端直接订阅）。装配期 take 一次，try_lock 争用仅出现在与装配动作并发时。
        self.event_rx.try_lock().ok()?.take()
    }

    fn event_sink(&self) -> Sender<ExchangeEvent> {
        self.event_tx.clone()
    }

    async fn connect(&mut self) -> Result<()> {
        // 验证 REST 连接：合约 ping 公开端点无需签名，现货 /api/v3/ping 同理
        let is_futures = self.is_futures();
        let url = format!("{}{}", self.trading_base_url(), ping_path(is_futures));
        let resp = self.client.get(&url).send().await?;
        if !resp.status().is_success() {
            return Err(ExchangeError::ConnectionFailed(
                "Binance REST ping failed".into(),
            ));
        }

        // 时间校准：签名时间戳带 offsets，降低本机时钟漂移导致的 -1021 拒单
        self.calibrate_time_offset().await;

        // 启动 WebSocket（重连逻辑在内部 tokio 任务中循环）
        // 重入保护：重连场景先停掉上一轮行情监督任务，避免两个任务同抢一条流
        //（与 start_user_stream 的防双任务模式一致）。
        self.market_stream_ready.send_replace(false);
        if let Some(handle) = self.market_stream_handle.lock().await.take() {
            handle.abort();
        }
        // 先订阅再启动：watch 的当前值会被立刻读到，不会丢通知。
        let mut market_ready = self.market_stream_ready.subscribe();
        self.start_ws().await?;
        *self.connected.lock().await = true;

        // 行情流真正建立 connect 才算成功：监督任务连不上时必须 fail-fast，
        // 否则交易循环拿不到任何 bar，worker 状态 running 却永不动单（假活）。
        let market_established =
            tokio::time::timeout(crate::adapters::MARKET_STREAM_READY_TIMEOUT, async {
                market_ready.wait_for(|value| *value).await.map(|_| ())
            })
            .await;
        let market_failure = match market_established {
            Ok(Ok(())) => None,
            Ok(Err(err)) => Some(format!("market data stream 任务提前退出: {err}")),
            Err(_) => {
                // 超时原因从监督任务里带出来：黑洞场景只在监督任务里有线索
                let detail = self
                    .market_stream_last_error
                    .lock()
                    .clone()
                    .map(|e| format!("（最后失败: {e}）"))
                    .unwrap_or_default();
                Some(format!(
                    "market data stream {}s 内未建立{detail}",
                    crate::adapters::MARKET_STREAM_READY_TIMEOUT.as_secs()
                ))
            }
        };
        if let Some(reason) = market_failure {
            *self.connected.lock().await = false;
            self.shutdown.notify_waiters();
            if let Some(handle) = self.market_stream_handle.lock().await.take() {
                handle.abort();
            }
            return Err(ExchangeError::ConnectionFailed(reason));
        }

        // 合约额外接 user data stream；公开行情模式在此直接返回 Ok。
        self.connect_user_stream_if_enabled().await?;

        // 等待连接建立
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        tracing::info!("Binance adapter connected");
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<()> {
        *self.connected.lock().await = false;
        // 通知重连监督任务退出
        self.shutdown.notify_waiters();
        // 停掉行情监督任务（shutdown 只在退避等待时被监听，abort 是确定性收尾）
        self.market_stream_ready.send_replace(false);
        if let Some(handle) = self.market_stream_handle.lock().await.take() {
            handle.abort();
        }
        // 停掉 user data stream 监督任务，避免它在 DELETE 之后又续期旧 key
        self.user_stream_ready.send_replace(false);
        if let Some(handle) = self.user_stream_handle.lock().await.take() {
            handle.abort();
        }
        // 停掉订单簿维护任务并清空手柄表：遗留簿已无增量来源，重连后重新订阅建簿
        let book_tasks: Vec<Arc<JoinHandle<()>>> =
            self.book_handles.lock().await.drain(..).collect();
        for handle in book_tasks {
            handle.abort();
        }
        self.books.lock().expect("books poisoned").clear();
        // 释放 listenKey：服务端在停止续期后仍会保留它一段时间，主动 DELETE 才是干净收尾。
        // listenKey 只走内存，任何分支都不打印它的值。
        if self.user_stream_enabled && self.listen_key.lock().take().is_some() {
            let _ =
                user::delete_listen_key(&self.config, &self.client, &self.endpoints.fapi_base_url)
                    .await;
        }
        tracing::info!("Binance adapter disconnected");
        Ok(())
    }

    fn market_data(&self) -> &dyn MarketDataStream {
        self
    }

    fn execution(&self) -> &dyn Execution {
        self
    }

    fn account(&self) -> &dyn AccountQuery {
        self
    }

    fn derivatives(&self) -> &dyn DerivativesData {
        self
    }
}

impl Drop for BinanceSession {
    fn drop(&mut self) {
        // Drop 是同步的，无法 await：有 tokio 运行时上下文时 fire-and-forget 释放
        // listenKey；没有运行时（纯结构体析构）就跳过 —— 服务端 60 分钟无续期会
        // 让 key 自然失效。listenKey 的值绝不进日志。
        if self.listen_key.lock().take().is_none() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let client = self.client.clone();
        let url = format!("{}/fapi/v1/listenKey", self.endpoints.fapi_base_url);
        let api_key = self.config.api_key.clone();
        handle.spawn(async move {
            let _ = client
                .delete(&url)
                .header("X-MBX-APIKEY", api_key.as_str())
                .send()
                .await;
        });
    }
}

/// Provider 注册项：ability::provider 的 "binance" match arm 指向此处。
pub struct BinanceProvider;

#[async_trait::async_trait]
impl crate::ability::provider::AdapterProvider for BinanceProvider {
    fn name(&self) -> &'static str {
        "binance"
    }

    async fn create_session(&self, config: ExchangeConfig) -> Result<Box<dyn ExchangeSession>> {
        Ok(Box::new(BinanceSession::new(config).await?))
    }
}

/// 建立 WS 连接并 split 成读写两端（market.rs / user.rs 共用入口）
pub(crate) async fn open_ws(
    url: &str,
    proxy_url: Option<&str>,
) -> Result<(rest::WsSink, rest::WsRead)> {
    let (ws_stream, _) = crate::adapters::connect_wss(url, proxy_url)
        .await
        .map_err(|e| ExchangeError::WebSocket(e.to_string()))?;
    Ok(ws_stream.split())
}

/// 主动 Ping 周期（三条 WS 连接共用）：协议层 Ping 由对端 WS 栈按 RFC 6455
/// 自动回 Pong，**与业务订阅无关**——零订阅的连接每周期也必有 Pong 入站，
/// 因此 stall 看门狗不会把空闲连接误判成死流。
pub(crate) const WS_PING_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// 死流判定阈值（三条 WS 连接共用）
///
/// 中间盒静默吞半开连接时：TCP 无 FIN、读循环收不到任何帧、本地写 Ping 落入
/// 内核缓冲即「成功」不报错——唯一的死流特征是入站完全静止。阈值取 3 个
/// ping 周期：容忍偶发拥塞丢一两个 Pong，死流最多 90s 内被看门狗拉起重连。
pub(crate) const WS_STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);

/// WS 死流看门狗（连接层健康检测，M6）
///
/// 用法固定为两行：读写循环每收到一个成功入站帧调 [`StallWatch::on_frame`]，
/// select 里挂一个 `sleep_until(watch.deadline())` 分支——到点仍无入站帧即
/// 判死流，主动断开走各自既有的重连路径（market 退避重连 / user 重建流 /
/// book 整链重建快照）。
pub(crate) struct StallWatch {
    last_inbound: tokio::time::Instant,
    timeout: std::time::Duration,
}

impl StallWatch {
    pub(crate) fn new() -> Self {
        Self {
            last_inbound: tokio::time::Instant::now(),
            timeout: WS_STALL_TIMEOUT,
        }
    }

    /// 收到任何成功入站帧（数据帧 / 服务器 Ping / 本方 Ping 的 Pong）时刷新
    pub(crate) fn on_frame(&mut self) {
        self.last_inbound = tokio::time::Instant::now();
    }

    /// 当前判定周期截止时刻：超过它仍无入站帧 = 死流
    pub(crate) fn deadline(&self) -> tokio::time::Instant {
        self.last_inbound + self.timeout
    }
}

/// Binance REST symbol 归一：`BTC/USDT`、`ETH-USDT`、`btcusdt` → `BTCUSDT`
///
/// REST 参数、缓存 key、回查过滤统一走这里；两边口径不一致会造成订单状态
/// 静默 miss（冻结壳 12.3 崩溃演练根因）。
pub(crate) fn binance_rest_symbol(symbol: &Symbol) -> String {
    let upper = symbol.to_string().to_uppercase();
    upper.replace(['/', '-'], "")
}

/// Binance WS stream 名：连写小写（`btcusdt`）
///
/// stream 名只认小写连写；带分隔符的订阅会被**静默忽略**（SUBSCRIBE 仍返回
/// `{"result":null}`，行情零推送且无任何报错）——12.3 崩溃演练 predict 0 次根因。
pub(crate) fn binance_stream_symbol(symbol: &Symbol) -> String {
    binance_rest_symbol(symbol).to_lowercase()
}

/// Binance 合约成交归一编号：`binfut:{symbol}:{成交号}`
///
/// user data stream 的 `o.t` 与 REST userTrades 的 `id` 是同一个撮合成交号，
/// 两侧必须产出完全相同的字符串，成交对账才能做集合差集——因此 WS 解析与
/// REST 解析共用本函数，格式只此一处。
pub(crate) fn normalized_futures_trade_id(symbol: &str, trade_id: i64) -> String {
    format!("binfut:{symbol}:{trade_id}")
}

/// 从 JSON 字段提取 Decimal（字符串数字；缺失 / 解析失败落 0，由上游语义兜底）
pub(crate) fn decimal_field(value: &serde_json::Value, key: &str) -> Decimal {
    value
        .get(key)
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse().ok())
        .unwrap_or_default()
}

/// 合约域守卫：非合约配置调用合约专属端点时报明确错误，而不是发出请求被
/// 交易所拒绝（现货 /api/v3 无对应路径）。
pub(crate) fn require_futures(is_futures: bool, endpoint: &str) -> Result<()> {
    if is_futures {
        Ok(())
    } else {
        Err(ExchangeError::ApiError {
            code: -1,
            message: format!("{endpoint} only supported for USDⓈ-M futures adapter"),
        })
    }
}

/// REST ping 路径：合约 `/fapi/v1/ping`，现货 `/api/v3/ping`
fn ping_path(is_futures: bool) -> &'static str {
    if is_futures {
        "/fapi/v1/ping"
    } else {
        "/api/v3/ping"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{RateLimitConfig, ReconnectConfig};
    use std::time::Duration;

    /// 无网络副作用的装配参数（与 crate 根测试的 base_config 同口径）。
    pub(super) fn base_config() -> ExchangeConfig {
        ExchangeConfig {
            exchange_id: ExchangeId::Binance,
            api_key: "k".into(),
            api_secret: "s".into(),
            passphrase: None,
            testnet: true,
            rest_base_url: "https://testnet.binancefuture.com".into(),
            ws_url: "wss://example.com/ws".into(),
            rate_limit: RateLimitConfig {
                requests_per_second: 10,
                orders_per_minute: 60,
                ws_messages_per_second: 50,
            },
            reconnect: ReconnectConfig {
                max_retries: 1,
                initial_backoff: Duration::from_millis(100),
                max_backoff: Duration::from_secs(1),
                backoff_multiplier: 2.0,
                circuit_breaker_threshold: 1,
                circuit_breaker_reset: Duration::from_secs(1),
            },
            proxy: None,
        }
    }

    #[tokio::test]
    async fn capabilities_disclose_stage1_contract() {
        let session = BinanceSession::new(base_config()).await.unwrap();
        let caps = session.capabilities();
        assert_eq!(caps, STAGE1_CAPABILITIES);
        // stage1 披露：用户事件 + 推导数据
        assert!(caps.user_events);
        assert!(caps.derivatives_data);
        // M2 披露到位：amend / 批撤 / 全撤 / 精确查单；M5 起标记价推流翻位
        assert!(caps.amend);
        assert!(caps.cancel_batch);
        assert!(caps.cancel_all);
        assert!(caps.fetch_order);
        assert!(caps.order_book);
        assert!(caps.mark_price_stream);
        assert!(caps.account_view);
        // exchange 在 ExchangeSession / AccountQuery 双 trait 同名，显式消歧。
        assert_eq!(
            <BinanceSession as ExchangeSession>::exchange(&session),
            ExchangeId::Binance
        );
    }

    #[test]
    fn public_market_mode_disables_user_stream_and_extra_streams() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut config = base_config();
            config.api_key.clear();
            config.api_secret.clear();
            let session = BinanceSession::new_public_market(config, false)
                .await
                .unwrap();
            assert!(!session.user_stream_enabled);
            assert!(!session.subscribe_kline_and_derivatives);
            assert!(session.listen_key.lock().is_none());

            let default_session = BinanceSession::new(base_config()).await.unwrap();
            assert!(default_session.user_stream_enabled);
            assert!(default_session.subscribe_kline_and_derivatives);
        });
    }

    #[tokio::test]
    async fn public_user_stream_phase_makes_zero_listen_key_requests() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer};

        let server = MockServer::start().await;
        for http_method in ["POST", "PUT", "DELETE"] {
            Mock::given(method(http_method))
                .and(path("/fapi/v1/listenKey"))
                .respond_with(wiremock::ResponseTemplate::new(200))
                .expect(0)
                .mount(&server)
                .await;
        }
        let mut config = base_config();
        config.api_key.clear();
        config.api_secret.clear();
        config.rest_base_url = server.uri();
        let session = BinanceSession::new_public_market(config, false)
            .await
            .unwrap();

        session.connect_user_stream_if_enabled().await.unwrap();
        assert!(session.user_stream_handle.lock().await.is_none());
        assert!(session.listen_key.lock().is_none());
        // wiremock 在 verify 时确认三种 listenKey 方法均为 0 次。
        server.verify().await;
    }

    #[test]
    fn public_stream_subscription_excludes_kline_and_mark_price() {
        let streams = BinanceSession::build_streams(&[Symbol::new("BTCUSDT")], "1m", false, false);
        assert!(streams.iter().any(|s| s.ends_with("@trade")));
        assert!(streams.iter().any(|s| s.ends_with("@depth@100ms")));
        assert!(!streams.iter().any(|s| s.contains("@kline_")));
        assert!(!streams.iter().any(|s| s.contains("@markPrice")));

        let full = BinanceSession::build_streams(&[Symbol::new("BTCUSDT")], "1m", true, true);
        assert!(full.iter().any(|s| s.contains("@kline_1m")));
        assert!(full.iter().any(|s| s.contains("@markPrice")));
    }

    #[tokio::test]
    async fn event_rx_single_dispatch() {
        let session = BinanceSession::new(base_config()).await.unwrap();
        assert!(session.take_event_rx().is_some());
        assert!(session.take_event_rx().is_none());
    }

    #[tokio::test]
    async fn event_sink_clones_a_live_sender() {
        let session = BinanceSession::new(base_config()).await.unwrap();
        let sink = session.event_sink();
        // rx 被 take 前通道未满员，send 应成功（空转链路的活性验证）
        assert!(
            sink.try_send(ExchangeEvent::SessionRebuilt { timestamp_ms: 0 })
                .is_ok()
        );
    }

    /// 会话直读缓存回归（拆桥后 get_depth 不再经冻结层委托）：未连接时空缓存
    /// 返回 None 即同步读通路正常。
    #[test]
    fn depth_sync_read_on_fresh_session_is_none() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let session = rt.block_on(async { BinanceSession::new(base_config()).await.unwrap() });
        let snap = session.sync_read_depth(&Symbol::new("BTCUSDT"));
        assert!(snap.is_none());
    }

    /// K 线粒度覆写：set 后监督任务要读到最新值（live 链路对齐 KernelConfig.interval）
    #[tokio::test]
    async fn kline_interval_override_is_visible_on_session() {
        let session = BinanceSession::new(base_config()).await.unwrap();
        session.set_kline_interval("1h");
        assert_eq!(
            session
                .kline_interval
                .lock()
                .expect("kline interval poisoned")
                .as_str(),
            "1h"
        );
    }

    #[test]
    fn rest_symbol_normalization() {
        assert_eq!(binance_rest_symbol(&Symbol::new("BTC/USDT")), "BTCUSDT");
        assert_eq!(binance_rest_symbol(&Symbol::new("ETH-USDT")), "ETHUSDT");
        assert_eq!(binance_rest_symbol(&Symbol::new("btcusdt")), "BTCUSDT");
        assert_eq!(binance_stream_symbol(&Symbol::new("BTC/USDT")), "btcusdt");
    }

    #[test]
    fn futures_trade_id_format_is_shared() {
        // WS / REST 两侧共用同一格式，对账集合差集才成立
        assert_eq!(
            normalized_futures_trade_id("BTCUSDT", 123),
            "binfut:BTCUSDT:123"
        );
    }

    #[test]
    fn require_futures_guards_spot_configs() {
        assert!(require_futures(true, "get_open_orders").is_ok());
        let err = require_futures(false, "get_open_orders").err().unwrap();
        assert!(matches!(err, ExchangeError::ApiError { code: -1, .. }));
    }

    /// 看门狗语义：常量关系保证阈值覆盖 ≥3 个 ping 周期（连续 2 个 ping 无响应
    /// 仍在容忍窗内）；无入站帧时 deadline 稳定不漂移，on_frame 后向前推一整个
    /// timeout——这是 select 的 sleep_until 分支能走到点触发的全部前提。
    #[test]
    fn stall_watch_refresh_deadline_and_constant_relation() {
        assert!(WS_STALL_TIMEOUT >= WS_PING_INTERVAL * 3);

        let mut watch = StallWatch::new();
        std::thread::sleep(std::time::Duration::from_millis(5));
        let born_deadline = watch.deadline();
        // 无帧：deadline 不随时间流逝漂移
        assert_eq!(watch.deadline(), born_deadline);
        // 收到入站帧：截止时刻向后推一整个 timeout
        watch.on_frame();
        assert!(watch.deadline() > born_deadline);
    }
}
