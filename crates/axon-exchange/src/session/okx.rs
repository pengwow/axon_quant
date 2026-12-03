//! OKX 会话装配（Task 0.9 后状态：traits 统一壳已拆，能力 trait 直调
//! `adapters/okx.rs` 固有方法；`inner` 包装到第二批完整归位时消失）。
//!
//! M0 只落装配面：字段与 BinanceSession 同形（event 通道空转，用户事件流由
//! 第二批补齐），域方法委托 OkxAdapter 既有实现；冻结期缺口
//! （原生撤单 / my_trades / open_orders / order_history / 双余额池）返回现有
//! 错误变体并待第二批接入。品牌词允许范围：本文件与 adapters/okx.rs。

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
        // 与 BinanceSession 同口径：订阅周期由冻结层构造期配置决定，桥接面不透传。
        let _ = interval;
        self.inner.lock().await.subscribe(&[symbol]).await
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

    async fn open_orders(&self, _symbol: Option<&str>) -> Result<Vec<crate::types::OrderUpdate>> {
        // 冻结层无实现（默认实现即错误）；对账面第二批补齐。
        Err(ExchangeError::ApiError {
            code: -1,
            message: "okx open_orders not implemented (second batch)".into(),
        })
    }

    async fn my_trades(
        &self,
        _symbol: &str,
        _start_time_ms: Option<i64>,
        _end_time_ms: Option<i64>,
        _limit: u32,
    ) -> Result<Vec<UserTrade>> {
        Err(ExchangeError::ApiError {
            code: -1,
            message: "okx my_trades not implemented (second batch)".into(),
        })
    }

    async fn order_history(
        &self,
        _symbol: &str,
        _start_time_ms: Option<i64>,
        _end_time_ms: Option<i64>,
        _limit: u32,
    ) -> Result<Vec<crate::types::OrderUpdate>> {
        Err(ExchangeError::ApiError {
            code: -1,
            message: "okx order_history not implemented (second batch)".into(),
        })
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
}
