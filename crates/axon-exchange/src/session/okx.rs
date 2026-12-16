//! OKX 会话装配（Task 0.9 后状态：traits 统一壳已拆，能力 trait 直调
//! `adapters/okx.rs` 固有方法；`inner` 包装到第二批完整归位时消失）。
//!
//! M0 只落装配面：字段与 BinanceSession 同形（event 通道空转，用户事件流由
//! 第二批补齐），域方法委托 OkxAdapter 既有实现；执行域的成交/挂单/历史订单
//! 已接 OKX v5 私有端点（成交编号口径 `okx:{instId}:{tradeId}`，与 QuantCell
//! 应用层一致）；原生撤单 / 双余额池 / 改单等缺口返回现有错误变体待后续批次。
//! 品牌词允许范围：本文件与 adapters/okx.rs。

use crate::ability::account::AccountQuery;
use crate::ability::derivatives::DerivativesData;
use crate::ability::execution::Execution;
use crate::ability::execution::SubmitAck;
use crate::ability::session::{CapabilitySet, ExchangeSession};
use crate::ability::stream::MarketDataStream;
use crate::ability::types::{
    AmendOrder, CancelReport, ClientOrderId, ExchangeEvent, InstrumentRules, OrderRef, OrderSpec,
    Result,
};
use crate::adapters::okx::OkxAdapter;
use crate::error::ExchangeError;
use crate::session::{
    cancel_report_from, capability_closed, klines_from_bars, order_from_spec, submit_ack_from,
};
use crate::types::{
    ExchangeConfig, ExchangeId, Kline, OrderStatus, Symbol, Ticker, UserTrade, WsMessage,
};
use async_trait::async_trait;
use tokio::sync::mpsc;

/// OKX 会话（现货与合约共享 rest_base_url，由 config 决定域）。
pub struct OkxSession {
    config: ExchangeConfig,
    /// 包装锁：第二批完整归位后消失（能力方法已改为直调固有实现）。
    inner: tokio::sync::Mutex<OkxAdapter>,
    event_tx: tokio::sync::mpsc::Sender<ExchangeEvent>,
    event_rx: tokio::sync::Mutex<Option<tokio::sync::mpsc::Receiver<ExchangeEvent>>>,
}

impl OkxSession {
    pub async fn new(config: ExchangeConfig) -> Result<Self> {
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(256);
        let adapter = OkxAdapter::new(config.clone());
        Ok(Self {
            config,
            inner: tokio::sync::Mutex::new(adapter),
            event_tx,
            event_rx: tokio::sync::Mutex::new(Some(event_rx)),
        })
    }

    /// 设置 K 线订阅粒度（内核 interval 串，如 `"1m"` / `"1h"`）
    ///
    /// `subscribe` 也会用它的 `interval` 参数覆盖同一字段；两者等价，
    /// 提供本方法是为了与 `BinanceSession::set_kline_interval` 同形，
    /// 宿主可按同一套装配代码处理两家交易所。
    pub async fn set_kline_interval(&self, interval: &str) {
        self.inner.lock().await.set_kline_interval(interval);
    }
}

#[async_trait]
impl ExchangeSession for OkxSession {
    fn exchange(&self) -> ExchangeId {
        self.config.exchange_id
    }

    fn capabilities(&self) -> CapabilitySet {
        // 第二批补齐前不披露任何能力位：消费方按位降级，不会误调缺口方法。
        CapabilitySet::default()
    }

    fn take_event_rx(&self) -> Option<tokio::sync::mpsc::Receiver<ExchangeEvent>> {
        // 与 BinanceSession 同口径的单次配发。
        self.event_rx.try_lock().ok()?.take()
    }

    fn event_sink(&self) -> tokio::sync::mpsc::Sender<ExchangeEvent> {
        self.event_tx.clone()
    }

    async fn connect(&mut self) -> Result<()> {
        self.inner.lock().await.connect().await
    }

    async fn disconnect(&mut self) -> Result<()> {
        self.inner.lock().await.disconnect().await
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

#[async_trait]
impl MarketDataStream for OkxSession {
    async fn subscribe(&self, symbol: Symbol, interval: &str) -> Result<()> {
        // 内核 interval 串直接决定 candle 频道（`1h` → `candle1H`）：不设置
        // 就永远收不到 K 线，LiveDriver 的 bar 只有这一条来路。
        let mut inner = self.inner.lock().await;
        if !interval.is_empty() {
            inner.set_kline_interval(interval);
        }
        inner.subscribe(&[symbol]).await
    }

    fn take_market_rx(&self) -> Result<mpsc::Receiver<WsMessage>> {
        // 单派发语义与冻结层一致（见 BinanceSession 同名方法注释）。
        // inner 是 tokio Mutex，不能用 blocking_lock——本方法由同步 trait
        // 直调，可落在 async 运行时线程上，blocking_lock 会直接 panic。
        // adapter 被异步任务短暂持有时按明确错误交还调用方重试。
        self.inner
            .try_lock()
            .map_err(|_| ExchangeError::ApiError {
                code: -1,
                message: "market rx 暂不可取：adapter 正被其它任务持有，请稍后重试".into(),
            })
            .map(|guard| guard.market_data_rx())
    }

    fn ticker_snapshot(&self, symbol: &Symbol) -> Option<Ticker> {
        self.inner
            .try_lock()
            .ok()
            .and_then(|g| g.get_ticker(symbol))
    }

    async fn fetch_ohlcv(
        &self,
        symbol: &str,
        interval: &str,
        limit: u32,
        start_time_ms: Option<i64>,
        end_time_ms: Option<i64>,
    ) -> Result<Vec<Kline>> {
        if start_time_ms.is_some() || end_time_ms.is_some() {
            return Err(ExchangeError::ApiError {
                code: -1,
                message: "fetch_ohlcv time range filter not supported by the M0 bridge".into(),
            });
        }
        let bars = self
            .inner
            .lock()
            .await
            .fetch_ohlcv(&Symbol::new(symbol), interval, limit as usize)
            .await?;
        Ok(klines_from_bars(&Symbol::new(symbol), interval, bars))
    }

    async fn instrument_rules(&self, _symbol: &Symbol) -> Result<InstrumentRules> {
        Err(ExchangeError::ApiError {
            code: -1,
            message: "instrument_rules not available before M2 (frozen-adapter bridge)".into(),
        })
    }
}

#[async_trait]
impl Execution for OkxSession {
    async fn submit_order(&self, spec: OrderSpec) -> Result<SubmitAck> {
        // 转换器与 BinanceSession 共用（OrderSpec→Order 为中性形态）。
        let order = order_from_spec(spec)?;
        let client_order_id = self.inner.lock().await.send_order(order).await?;
        Ok(submit_ack_from(client_order_id))
    }

    async fn cancel_order(&self, locate: OrderRef) -> Result<CancelReport> {
        // 冻结层仅提供按 client id 的撤单（依赖派单时记录的 instId 映射）；
        // 纯 venue id 撤单随第二批原生面接入。回执形态与 BinanceSession 同口径。
        match (&locate.venue_order_id, locate.client_order_id) {
            (_, Some(cid)) => {
                let result = self.inner.lock().await.cancel_order(cid).await;
                let report = cancel_report_from(locate, &result);
                result.map(|_| report)
            }
            (Some(_), None) => Err(ExchangeError::ApiError {
                code: -1,
                message: "okx cancel by venue order id requires second-batch support".into(),
            }),
            (None, None) => Err(ExchangeError::OrderRejected {
                reason: "cancel locate carries neither client nor venue order id".into(),
            }),
        }
    }

    async fn cancel_batch(&self, _locates: Vec<OrderRef>) -> Result<Vec<CancelReport>> {
        Err(capability_closed("cancel_batch"))
    }

    async fn cancel_all(&self, _symbol: &str) -> Result<u32> {
        Err(capability_closed("cancel_all"))
    }

    async fn amend_order(&self, _amend: AmendOrder) -> Result<SubmitAck> {
        Err(capability_closed("amend_order"))
    }

    async fn fetch_order(&self, _locate: OrderRef) -> Result<crate::types::OrderUpdate> {
        Err(capability_closed("fetch_order"))
    }

    async fn open_orders(&self, symbol: Option<&str>) -> Result<Vec<crate::types::OrderUpdate>> {
        // 带 symbol 走单品种；不带按 SWAP 域全量（引擎实盘只跑永续）。
        self.inner.lock().await.fetch_open_orders(symbol).await
    }

    async fn my_trades(
        &self,
        symbol: &str,
        start_time_ms: Option<i64>,
        end_time_ms: Option<i64>,
        limit: u32,
    ) -> Result<Vec<UserTrade>> {
        // OKX v5 fills 原生支持 begin/end 时间窗，这里原样透传（与 BinanceSession
        // 的「end 不支持即拒绝」不同：那是 Binance userTrades 的参数限制）。
        // 成交编号由 adapter 归一为 `okx:{instId}:{tradeId}`，与宿主应用层同口径。
        self.inner
            .lock()
            .await
            .fetch_my_trades(&Symbol::new(symbol), start_time_ms, end_time_ms, limit)
            .await
    }

    async fn order_history(
        &self,
        symbol: &str,
        start_time_ms: Option<i64>,
        end_time_ms: Option<i64>,
        limit: u32,
    ) -> Result<Vec<crate::types::OrderUpdate>> {
        self.inner
            .lock()
            .await
            .fetch_order_history(&Symbol::new(symbol), start_time_ms, end_time_ms, limit)
            .await
    }

    fn latest_order_status(&self, _client_order_id: &ClientOrderId) -> Option<OrderStatus> {
        None // 用户事件流第二批接入
    }
}

#[async_trait]
impl AccountQuery for OkxSession {
    fn exchange(&self) -> ExchangeId {
        ExchangeId::Okx
    }

    async fn balances(
        &self,
    ) -> Result<std::collections::HashMap<String, crate::types::AccountBalance>> {
        self.inner.lock().await.get_balance().await
    }

    async fn spot_balances(
        &self,
    ) -> Result<std::collections::HashMap<String, crate::types::AccountBalance>> {
        // OKX 账户伞型不分现货/合约双池：沿用原冻结 trait 默认实现的既有错误口径。
        Err(ExchangeError::ApiError {
            code: -1,
            message: "get_spot_balance not implemented for this adapter".into(),
        })
    }

    async fn futures_balances(
        &self,
    ) -> Result<std::collections::HashMap<String, crate::types::AccountBalance>> {
        Err(ExchangeError::ApiError {
            code: -1,
            message: "get_futures_balance not implemented for this adapter".into(),
        })
    }

    async fn positions(&self) -> Result<Vec<crate::types::Position>> {
        self.inner.lock().await.get_positions().await
    }

    async fn account_view(&self) -> Result<crate::ability::types::AccountView> {
        // OKX 品种级保证金聚合待补（M4 仅 Binance 落地），symbol_margins 恒空
        let info = self.inner.lock().await.get_account_info().await?;
        Ok(crate::ability::types::AccountView {
            info,
            symbol_margins: Vec::new(),
        })
    }

    async fn set_margin_type(
        &self,
        symbol: &str,
        margin_type: crate::types::MarginType,
    ) -> Result<()> {
        self.inner
            .lock()
            .await
            .set_margin_type(symbol, margin_type)
            .await
    }

    async fn set_leverage(&self, symbol: &str, leverage: u8) -> Result<()> {
        self.inner.lock().await.set_leverage(symbol, leverage).await
    }

    async fn set_position_mode(&self, hedge_mode: bool) -> Result<()> {
        self.inner.lock().await.set_position_mode(hedge_mode).await
    }

    async fn leverage_brackets(
        &self,
        symbol: Option<&str>,
    ) -> Result<Vec<crate::types::LeverageBracket>> {
        // 冻结层按单品种查询（SWAP 域）；全市场聚合面未透出，None 即拒绝。
        let Some(symbol) = symbol else {
            return Err(ExchangeError::ApiError {
                code: -1,
                message: "leverage_brackets requires a symbol (bridge delegates per-symbol query)"
                    .into(),
            });
        };
        self.inner.lock().await.get_leverage_brackets(symbol).await
    }
}

#[async_trait]
impl DerivativesData for OkxSession {
    async fn funding_rate(&self, symbol: &str) -> Result<crate::types::FundingRate> {
        self.inner.lock().await.get_funding_rate(symbol).await
    }

    async fn open_interest(&self, symbol: &str) -> Result<crate::types::OpenInterest> {
        self.inner.lock().await.get_open_interest(symbol).await
    }

    async fn long_short_ratio(&self, symbol: &str) -> Result<crate::types::LongShortRatio> {
        self.inner.lock().await.get_long_short_ratio(symbol).await
    }
}

/// Provider 注册项：ability::provider 的 "okx" match arm 指向此处。
pub struct OkxProvider;

#[async_trait::async_trait]
impl crate::ability::provider::AdapterProvider for OkxProvider {
    fn name(&self) -> &'static str {
        "okx"
    }

    async fn create_session(&self, config: ExchangeConfig) -> Result<Box<dyn ExchangeSession>> {
        Ok(Box::new(OkxSession::new(config).await?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{RateLimitConfig, ReconnectConfig};
    use std::time::Duration;

    fn base_config() -> ExchangeConfig {
        ExchangeConfig {
            exchange_id: ExchangeId::Okx,
            api_key: "k".into(),
            api_secret: "s".into(),
            passphrase: None,
            testnet: true,
            rest_base_url: "https://www.okx.com".into(),
            ws_url: "wss://ws.okx.com:8443/ws/v5/public".into(),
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
    async fn okx_discloses_no_capabilities_before_second_batch() {
        let session = OkxSession::new(base_config()).await.unwrap();
        let caps = session.capabilities();
        assert_eq!(caps, CapabilitySet::default());
        // exchange 在 ExchangeSession / AccountQuery 双 trait 同名，显式消歧。
        assert_eq!(
            <OkxSession as ExchangeSession>::exchange(&session),
            ExchangeId::Okx
        );
    }

    /// 指向 wiremock 的配置（Demo 口径：testnet=true，端点由 mock 承接）
    fn mock_config(server_uri: &str) -> ExchangeConfig {
        ExchangeConfig {
            api_key: "test_key".into(),
            api_secret: "test_secret".into(),
            passphrase: Some("test_pass".into()),
            rest_base_url: server_uri.to_string(),
            ..base_config()
        }
    }

    fn okx_ok(data: serde_json::Value) -> serde_json::Value {
        serde_json::json!({ "code": "0", "msg": "", "data": data })
    }

    /// `my_trades` 走 v5 fills：时间窗透传 begin/end，成交编号归一为
    /// `okx:{instId}:{tradeId}`（与 QuantCell 应用层同口径，成交对账才能差集）
    #[tokio::test]
    async fn okx_session_my_trades_reads_fills_with_window() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v5/trade/fills"))
            .and(query_param("instType", "SWAP"))
            .and(query_param("instId", "BTC-USDT-SWAP"))
            .and(query_param("begin", "1700000000000"))
            .and(query_param("end", "1700003600000"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(okx_ok(serde_json::json!([
                    {
                        "instId": "BTC-USDT-SWAP",
                        "tradeId": "999",
                        "ordId": "312269865356374016",
                        "clOrdId": "0f8fad5b-d9cb-469f-a165-70867728950e",
                        "side": "buy",
                        "fillPx": "50000",
                        "fillSz": "0.01",
                        "fee": "-0.5",
                        "feeCcy": "USDT",
                        "ts": "1700000100000"
                    }
                ]))),
            )
            .expect(1)
            .mount(&server)
            .await;

        let session = OkxSession::new(mock_config(&server.uri())).await.unwrap();
        let trades = session
            .execution()
            .my_trades(
                "BTC-USDT-SWAP",
                Some(1_700_000_000_000),
                Some(1_700_003_600_000),
                100,
            )
            .await
            .expect("my_trades");
        assert_eq!(trades.len(), 1);
        assert_eq!(trades[0].trade_id, "okx:BTC-USDT-SWAP:999");
        assert_eq!(trades[0].commission, "0.5".parse().unwrap());
    }

    /// `open_orders` 不带 symbol 时按 SWAP 域全量（引擎实盘只跑永续）
    #[tokio::test]
    async fn okx_session_open_orders_defaults_to_swap_domain() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v5/trade/orders-pending"))
            .and(query_param("instType", "SWAP"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(okx_ok(serde_json::json!([
                    {
                        "ordId": "111",
                        "clOrdId": uuid::Uuid::nil().to_string(),
                        "state": "live",
                        "accFillSz": "0",
                        "avgPx": "0",
                        "uTime": "1700000000000"
                    }
                ]))),
            )
            .expect(1)
            .mount(&server)
            .await;

        let session = OkxSession::new(mock_config(&server.uri())).await.unwrap();
        let orders = session
            .execution()
            .open_orders(None)
            .await
            .expect("open_orders");
        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].status, OrderStatus::Acknowledged);
        assert_eq!(orders[0].order_id, "111");
    }
}
