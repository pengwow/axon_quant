//! wiremock 集成测试:ExchangeTradingBackend 跨 crate 引用 + HTTP 路径
//!
//! 目的:验证 ExchangeTradingBackend 作为 `pub` API 可被 crate 外访问,以及
//! 它能把 TradingBackend trait 调用正确桥接到 `ExchangeSession`(ability 四域)。
//!
//! 注:本测试**不依赖真实 BinanceSession**(其 connect 启动 WS,wiremock 不支持)。
//! 改为使用轻量 MockSession,聚焦验证 ExchangeTradingBackend 包装层。
//! 真实 HTTP 路径的 E2E 测试见 `trading_exchange_testnet.rs`(testnet @ignore)。

#![cfg(feature = "trading-exchange")]

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use axon_exchange::{
    AccountBalance, ExchangeError, ExchangeId, Position, Symbol,
    ability::{CapabilitySet, ExchangeSession, OrderSpec},
};
use axon_llm::trading::{
    ExchangeTradingBackend, OrderKind, OrderSide, PlaceOrderArgs, SymbolMap, TimeInForce,
    TradingBackend,
};
use rust_decimal::Decimal;
use serde_json::json;
use tokio::sync::Mutex;

/// Mock 内部状态:所有可变字段集中放在此,经 Arc<Mutex<...>> 共享。
///
/// 这样设计的原因:
/// - 测试想跨调用读取状态(`sent_orders`)用于断言,而四域方法均为 `&self`。
/// - 通过把状态放在 `Arc<Mutex<...>>` 内,session 本身只持 `Arc` 共享引用,
///   测试也持同一 Arc 克隆用于断言。
#[derive(Default)]
struct MockState {
    sent_orders: Vec<OrderSpec>,
    balance_response: HashMap<String, AccountBalance>,
}

/// Mock ExchangeSession(简化版,只实现测试需要的最小集)
///
/// 注:lib 单测中也有 MockSession,这里独立定义以避免 pub-test 标记泄露。
struct MockExchangeSession {
    id: ExchangeId,
    state: Arc<Mutex<MockState>>,
}

impl MockExchangeSession {
    fn new(id: ExchangeId) -> (Self, Arc<Mutex<MockState>>) {
        let state = Arc::new(Mutex::new(MockState::default()));
        let session = Self {
            id,
            state: state.clone(),
        };
        (session, state)
    }
}

#[async_trait]
impl ExchangeSession for MockExchangeSession {
    fn exchange(&self) -> ExchangeId {
        self.id
    }
    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet::default()
    }
    fn take_event_rx(
        &self,
    ) -> Option<tokio::sync::mpsc::Receiver<axon_exchange::ability::ExchangeEvent>> {
        None
    }
    fn event_sink(&self) -> tokio::sync::mpsc::Sender<axon_exchange::ability::ExchangeEvent> {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        tx
    }
    async fn connect(&mut self) -> Result<(), ExchangeError> {
        Ok(())
    }
    async fn disconnect(&mut self) -> Result<(), ExchangeError> {
        Ok(())
    }
    fn market_data(&self) -> &dyn axon_exchange::ability::MarketDataStream {
        self
    }
    fn execution(&self) -> &dyn axon_exchange::ability::Execution {
        self
    }
    fn account(&self) -> &dyn axon_exchange::ability::AccountQuery {
        self
    }
    fn derivatives(&self) -> &dyn axon_exchange::ability::DerivativesData {
        self
    }
}

#[async_trait]
impl axon_exchange::ability::MarketDataStream for MockExchangeSession {
    async fn subscribe(&self, _symbol: Symbol, _interval: &str) -> Result<(), ExchangeError> {
        Ok(())
    }
    fn take_market_rx(
        &self,
    ) -> Result<tokio::sync::mpsc::Receiver<axon_exchange::WsMessage>, ExchangeError> {
        // 永不发送消息的 channel
        let (_tx, rx) = tokio::sync::mpsc::channel(1);
        Ok(rx)
    }
    fn ticker_snapshot(&self, _symbol: &Symbol) -> Option<axon_exchange::Ticker> {
        None
    }
    async fn instrument_rules(
        &self,
        _symbol: &Symbol,
    ) -> Result<axon_exchange::ability::InstrumentRules, ExchangeError> {
        Err(ExchangeError::ParseError("not supported".into()))
    }
    async fn fetch_ohlcv(
        &self,
        _symbol: &str,
        _interval: &str,
        _limit: u32,
        _start_ms: Option<i64>,
        _end_ms: Option<i64>,
    ) -> Result<Vec<axon_exchange::Kline>, ExchangeError> {
        Ok(Vec::new())
    }
}

#[async_trait]
impl axon_exchange::ability::Execution for MockExchangeSession {
    async fn submit_order(
        &self,
        spec: OrderSpec,
    ) -> Result<axon_exchange::ability::SubmitAck, ExchangeError> {
        let mut state = self.state.lock().await;
        state.sent_orders.push(spec.clone());
        Ok(axon_exchange::ability::SubmitAck {
            client_order_id: spec.client_order_id,
            venue_order_id: None,
            timestamp_ms: 0,
        })
    }
    async fn cancel_order(
        &self,
        _locate: axon_exchange::ability::OrderRef,
    ) -> Result<axon_exchange::ability::CancelReport, ExchangeError> {
        Err(ExchangeError::ParseError("not supported".into()))
    }
    async fn cancel_batch(
        &self,
        _locates: Vec<axon_exchange::ability::OrderRef>,
    ) -> Result<Vec<axon_exchange::ability::CancelReport>, ExchangeError> {
        Err(ExchangeError::ParseError("not supported".into()))
    }
    async fn cancel_all(&self, _symbol: &str) -> Result<u32, ExchangeError> {
        Err(ExchangeError::ParseError("not supported".into()))
    }
    async fn amend_order(
        &self,
        _amend: axon_exchange::ability::AmendOrder,
    ) -> Result<axon_exchange::ability::SubmitAck, ExchangeError> {
        Err(ExchangeError::ParseError("not supported".into()))
    }
    async fn fetch_order(
        &self,
        _locate: axon_exchange::ability::OrderRef,
    ) -> Result<axon_exchange::OrderUpdate, ExchangeError> {
        Err(ExchangeError::ParseError("not supported".into()))
    }
    async fn open_orders(
        &self,
        _symbol: Option<&str>,
    ) -> Result<Vec<axon_exchange::OrderUpdate>, ExchangeError> {
        Err(ExchangeError::ParseError("not supported".into()))
    }
    async fn my_trades(
        &self,
        _symbol: &str,
        _start_time_ms: Option<i64>,
        _end_time_ms: Option<i64>,
        _limit: u32,
    ) -> Result<Vec<axon_exchange::UserTrade>, ExchangeError> {
        Err(ExchangeError::ParseError("not supported".into()))
    }
    async fn order_history(
        &self,
        _symbol: &str,
        _start_time_ms: Option<i64>,
        _end_time_ms: Option<i64>,
        _limit: u32,
    ) -> Result<Vec<axon_exchange::OrderUpdate>, ExchangeError> {
        Err(ExchangeError::ParseError("not supported".into()))
    }
    fn latest_order_status(
        &self,
        _client_order_id: &axon_exchange::ability::ClientOrderId,
    ) -> Option<axon_exchange::OrderStatus> {
        None
    }
}

#[async_trait]
impl axon_exchange::ability::AccountQuery for MockExchangeSession {
    fn exchange(&self) -> ExchangeId {
        self.id
    }
    async fn balances(&self) -> Result<HashMap<String, AccountBalance>, ExchangeError> {
        let state = self.state.lock().await;
        Ok(state.balance_response.clone())
    }
    async fn futures_balances(&self) -> Result<HashMap<String, AccountBalance>, ExchangeError> {
        let state = self.state.lock().await;
        Ok(state.balance_response.clone())
    }
    async fn positions(&self) -> Result<Vec<Position>, ExchangeError> {
        Ok(Vec::new())
    }
    async fn account_view(&self) -> Result<axon_exchange::ability::AccountView, ExchangeError> {
        Err(ExchangeError::ParseError("not supported".into()))
    }
    async fn set_margin_type(
        &self,
        _symbol: &str,
        _margin_type: axon_exchange::MarginType,
    ) -> Result<(), ExchangeError> {
        Ok(())
    }
    async fn set_leverage(&self, _symbol: &str, _leverage: u8) -> Result<(), ExchangeError> {
        Ok(())
    }
    async fn set_position_mode(&self, _hedge: bool) -> Result<(), ExchangeError> {
        Ok(())
    }
    async fn leverage_brackets(
        &self,
        _symbol: Option<&str>,
    ) -> Result<Vec<axon_exchange::LeverageBracket>, ExchangeError> {
        Ok(Vec::new())
    }
}

#[async_trait]
impl axon_exchange::ability::DerivativesData for MockExchangeSession {
    async fn funding_rate(
        &self,
        _symbol: &str,
    ) -> Result<axon_exchange::FundingRate, ExchangeError> {
        Err(ExchangeError::ParseError("not supported".into()))
    }
    async fn open_interest(
        &self,
        _symbol: &str,
    ) -> Result<axon_exchange::OpenInterest, ExchangeError> {
        Err(ExchangeError::ParseError("not supported".into()))
    }
    async fn long_short_ratio(
        &self,
        _symbol: &str,
    ) -> Result<axon_exchange::LongShortRatio, ExchangeError> {
        Err(ExchangeError::ParseError("not supported".into()))
    }
}

fn make_buy_args(symbol: &str, qty: f64, price: f64) -> PlaceOrderArgs {
    PlaceOrderArgs {
        symbol: symbol.into(),
        side: OrderSide::Buy,
        quantity: qty,
        order_type: OrderKind::Limit,
        price: Some(price),
        stop_loss: None,
        take_profit: None,
        time_in_force: TimeInForce::GTC,
        extras: json!({}),
    }
}

#[tokio::test]
async fn place_order_translates_high_level_to_low_level_order() {
    // 验证:ExchangeTradingBackend.place_order 正确桥接 LLM 工具语义到四域 execution
    let (session, state) = MockExchangeSession::new(ExchangeId::Binance);
    let mut map = SymbolMap::new();
    map.register("BTC-USDT", "BTCUSDT");
    let backend = ExchangeTradingBackend::new(Box::new(session), map);
    let args = make_buy_args("BTC-USDT", 0.001, 50000.0);
    let ack = backend.place_order(&args).await.expect("place_order");
    // OrderAck 字段透传
    assert_eq!(ack.symbol, "BTC-USDT");
    assert_eq!(ack.side, OrderSide::Buy);
    assert!((ack.quantity - 0.001).abs() < 1e-9);
    assert!(!ack.order_id.is_empty());

    // 验证:Mock 收到 1 个 OrderSpec,symbol 已标准化为 "BTCUSDT"
    let state = state.lock().await;
    assert_eq!(state.sent_orders.len(), 1);
    assert_eq!(state.sent_orders[0].symbol.0, "BTCUSDT");
}

#[tokio::test]
async fn get_balance_parses_account_balance_to_currency_balance() {
    // 验证:HashMap<asset, AccountBalance> → BalanceSnapshot 正确转换
    let (session, state) = MockExchangeSession::new(ExchangeId::Binance);
    {
        let mut state = state.lock().await;
        state.balance_response.insert(
            "USDT".to_string(),
            AccountBalance {
                currency: "USDT".into(),
                available: Decimal::new(10050, 2), // 100.50
                locked: Decimal::new(5000, 2),     // 50.00
            },
        );
    }
    let backend = ExchangeTradingBackend::new(Box::new(session), SymbolMap::new());

    let snap = backend.get_balance().await.expect("get_balance");
    assert_eq!(snap.currencies.len(), 1);
    let usdt = &snap.currencies[0];
    assert_eq!(usdt.currency, "USDT");
    assert!((usdt.free - 100.50).abs() < 1e-9);
    assert!((usdt.locked - 50.00).abs() < 1e-9);
    assert!(snap.as_of_ms > 0);
}

#[tokio::test]
async fn get_balance_empty_account_returns_zero_currencies() {
    // 验证:空账户 → BalanceSnapshot.currencies 为空
    let (session, _state) = MockExchangeSession::new(ExchangeId::Binance);
    let backend = ExchangeTradingBackend::new(Box::new(session), SymbolMap::new());

    let snap = backend.get_balance().await.expect("get_balance");
    assert!(snap.currencies.is_empty());
    assert!(snap.as_of_ms > 0);
}

#[tokio::test]
async fn place_order_unknown_symbol_returns_invalid_arguments() {
    // 验证:未注册的 symbol 返回 TradingError::InvalidArguments(不下单)
    let (session, state) = MockExchangeSession::new(ExchangeId::Binance);
    let backend = ExchangeTradingBackend::new(Box::new(session), SymbolMap::new());
    let args = make_buy_args("UNKNOWN", 0.001, 50000.0);
    let result = backend.place_order(&args).await;
    assert!(matches!(
        result,
        Err(axon_llm::trading::TradingError::InvalidArguments(_))
    ));
    // 验证:Mock 收到 0 个订单
    let state = state.lock().await;
    assert_eq!(state.sent_orders.len(), 0);
}

#[tokio::test]
async fn place_order_reduce_only_from_extras() {
    // 验证:extras.reduce_only("true") 透传到 OrderSpec.reduce_only;
    // 其余上下文键(leverage/margin_type/stop_loss/take_profit)在 OrderSpec
    // 无承载位,静默丢弃(升级路径见 args_to_order_spec 的 ponytail 注释)
    let (session, state) = MockExchangeSession::new(ExchangeId::Binance);
    let mut map = SymbolMap::new();
    map.register("BTC-USDT", "BTCUSDT");
    let backend = ExchangeTradingBackend::new(Box::new(session), map);
    let mut args = make_buy_args("BTC-USDT", 0.001, 50000.0);
    args.extras = json!({
        "reduce_only": "true",
        "leverage": "10",
        "margin_type": "isolated",
        "stop_loss": "49000",
        "take_profit": "51000",
        "ignored_key": "should_not_appear"
    });
    backend.place_order(&args).await.expect("place_order");
    let state = state.lock().await;
    assert_eq!(state.sent_orders.len(), 1);
    let spec = &state.sent_orders[0];
    assert!(spec.reduce_only);
    assert!(!spec.post_only);
}

#[tokio::test]
async fn get_positions_handles_empty_response() {
    // 验证:get_positions 空列表 → Vec<PositionSnapshot> 为空
    let (session, _state) = MockExchangeSession::new(ExchangeId::Binance);
    let backend = ExchangeTradingBackend::new(Box::new(session), SymbolMap::new());

    let positions = backend.get_positions().await.expect("get_positions");
    assert!(positions.is_empty());
}

#[tokio::test]
async fn session_accessor_returns_shared_lock() {
    // 验证:session() 返回的 Arc<RwLock<...>> 多次调用共享同一 RwLock
    let (session, _state) = MockExchangeSession::new(ExchangeId::Binance);
    let backend = ExchangeTradingBackend::new(Box::new(session), SymbolMap::new());
    let s1 = backend.session();
    let s2 = backend.session();
    assert!(Arc::ptr_eq(&s1, &s2));
}
