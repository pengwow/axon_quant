//! crate 内测试共享的交易所 mock（仅 `#[cfg(test)]` 编译）
//!
//! 两个消费方：`exchange_gateway`（fan-out / 回报转换）与 `live_driver`
//! （崩溃恢复全链路演练）。设计原则是「测试可见的假交易所」：
//!
//! - 所有账本状态集中在 [`MockExchange`]，测试经 [`MockHandle`] 直接读写
//!   （session 被 move 进网关后不再持有具体类型，state Arc 是测试侧的
//!   唯一控制通道，这也顺便验证了网关与 REST 快照共享同一装配物）；
//! - WS 消息由测试经 [`MockHandle::push_message`] 注入，模拟交易所推送；
//! - `submit_order` 只记录不成交——成交必须由测试显式注入 `OrderUpdate`，
//!   时间序完全可预测，方便做崩溃恢复演练。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use rust_decimal::Decimal;
use rust_decimal::prelude::FromPrimitive;
use tokio::sync::mpsc;
use tokio::sync::mpsc::{Receiver, Sender};

use axon_core::Bar;
use axon_exchange::ability::account::AccountQuery;
use axon_exchange::ability::derivatives::DerivativesData;
use axon_exchange::ability::execution::{Execution, SubmitAck};
use axon_exchange::ability::session::{CapabilitySet, ExchangeSession};
use axon_exchange::ability::stream::MarketDataStream;
use axon_exchange::ability::types::{
    AccountView, AmendOrder, CancelReport, ClientOrderId, ExchangeEvent, InstrumentRules, OrderRef,
    OrderSpec,
};
use axon_exchange::error::ExchangeError;
use axon_exchange::types::{
    AccountBalance, AccountInfo, ExchangeId, FundingRate, Kline, LeverageBracket, LongShortRatio,
    MarginType, OpenInterest, Order, OrderStatus, OrderUpdate, Position, PositionMode, Symbol,
    Ticker, TimeInForce, UserTrade, WsMessage,
};

/// mock 的全部账本状态（测试经 [`MockHandle`] 直接读写；Task 0.6 由 MockState 更名，
/// 状态机原样不动）
pub(crate) struct MockExchange {
    /// REST 持仓快照（`get_positions` 返回）
    pub positions: Vec<Position>,
    /// REST 账户快照（`get_account_info` 返回；默认 10000 余额）
    pub account: AccountInfo,
    /// REST 成交流水（`fetch_my_trades` 返回；trade_id 必须与 WS 回报同源）
    pub trades: Vec<UserTrade>,
    /// 已受理订单（`send_order` 记录，供断言）
    pub sent_orders: Vec<Order>,
    /// REST 历史 K 线（`fetch_ohlcv` 返回；缺口补灌演练用）
    pub ohlcv: Vec<Bar>,
    /// `fetch_order` 的每次调用定位参数（ACK 超时兜底用例断言调用次数 / 按 cid 查）
    pub fetch_order_calls: Vec<OrderRef>,
    /// `fetch_order` 的脚本化应答（默认「订单不存在」，与未接线时的失败态一致）
    pub fetch_order_reply: FetchOrderReply,
    /// 下单失败开关：true 时 submit_order 返回连接类错误（演练 place 响应
    /// 失败即「命运未知」场景）
    pub fail_submit: bool,
    /// 簿订阅失败开关：模拟不支持完整簿的交易所，验证上层降级不阻断主流程
    pub fail_book_subscribe: bool,
    /// 测试注入「交易所侧」消息的发送端
    message_tx: mpsc::Sender<WsMessage>,
    /// 测试注入统一事件口（`ExchangeEvent`）的发送端克隆
    event_tx: mpsc::Sender<ExchangeEvent>,
}

/// mock `fetch_order` 的应答脚本
#[derive(Debug, Clone)]
pub(crate) enum FetchOrderReply {
    /// 订单不存在（Binance -2013 原文）
    NotFound,
    /// 查到订单，原样返回测试给定的状态行（client_order_id 须与下单 cid 一致）
    Found(OrderUpdate),
    /// 网络 / 连接类错误（既非查到也非查无此单）
    NetworkError,
}

/// 测试侧对 mock 账本的操作句柄
pub(crate) struct MockHandle(Arc<Mutex<MockExchange>>);

impl MockHandle {
    /// 加锁拿全部状态（直接改字段 / 读字段）
    pub(crate) fn state(&self) -> std::sync::MutexGuard<'_, MockExchange> {
        self.0.lock().unwrap()
    }

    /// 注入一条「交易所推送」消息
    ///
    /// 通道 256 容量远大于测试注入量；塞满 panic 属于测试自身 bug。
    pub(crate) fn push_message(&self, message: WsMessage) {
        self.state()
            .message_tx
            .try_send(message)
            .expect("mock 消息通道不应塞满");
    }

    /// 注入一条统一事件口的会话事件（账户域事件 / SessionRebuilt 等），
    /// 与会话的 `event_sink()` 同一发送端，语义一致
    pub(crate) fn push_event(&self, event: ExchangeEvent) {
        self.state()
            .event_tx
            .try_send(event)
            .expect("mock 事件通道不应塞满");
    }
}

// === MockSession：ExchangeSession 装配面（Task 0.6）===

/// Bar → 契约 Kline 的本地转换：与 axon-exchange/session 的 `klines_from_bars`
/// 同语义（毫秒截断、统一按已收盘标记）。该转换器在 axon-exchange 内是
/// pub(crate)，跨 crate 不可见，mock 需要一份同语义小镜像。
fn klines_from_bars(symbol: &Symbol, interval: &str, bars: Vec<Bar>) -> Vec<Kline> {
    bars.into_iter()
        .map(|bar| Kline {
            symbol: symbol.clone(),
            interval: interval.to_string(),
            // 内核 Bar 时间为纳秒；K 线来源本身是毫秒精度，截到毫秒不丢信息
            timestamp_ms: bar.timestamp.nanos / 1_000_000,
            open: Decimal::from_f64(bar.open.as_f64()).unwrap_or_default(),
            high: Decimal::from_f64(bar.high.as_f64()).unwrap_or_default(),
            low: Decimal::from_f64(bar.low.as_f64()).unwrap_or_default(),
            close: Decimal::from_f64(bar.close.as_f64()).unwrap_or_default(),
            volume: Decimal::from_f64(bar.volume.as_f64()).unwrap_or_default(),
            is_closed: true,
        })
        .collect()
}

/// OrderSpec → 契约 Order 的本地转换：与会话侧 `order_from_spec` 同语义
///（hedge 标志显式拒绝防语义静默漂移、TIF 缺省 Gtc、
/// meta 空——client id 回填映射由上报方自持）。
fn order_from_spec(spec: OrderSpec) -> Result<Order, ExchangeError> {
    if spec.reduce_only || spec.post_only {
        return Err(ExchangeError::ApiError {
            code: -1,
            message: "reduce_only/post_only unsupported by the mock session".into(),
        });
    }
    Ok(Order {
        client_order_id: spec.client_order_id,
        symbol: spec.symbol,
        side: spec.side,
        order_type: spec.order_type,
        price: spec.price,
        quantity: spec.quantity,
        time_in_force: spec.time_in_force.unwrap_or(TimeInForce::Gtc),
        meta: HashMap::new(),
    })
}

/// 测试用会话：把原有账本状态机（[`MockExchange`]）装进 [`ExchangeSession`]
/// 装配面。与旧 adapter 链路的差异只在装配形式——账本行为、通道注入语义与
/// 旧 mock 完全一致；四域 trait 逐方法委托 inner，事件/行情读端为单次配发
/// （与 BinanceSession 同模式）。
struct MockSession {
    exchange: ExchangeId,
    /// 原堆存储：状态机原样保留（即旧 MockState，本轮仅更名）
    inner: Arc<Mutex<MockExchange>>,
    /// 事件回流口：测试可经 event_sink() 注入 ExchangeEvent，演练事件消费方
    event_tx: Sender<ExchangeEvent>,
    /// 统一事件读端（单配发；&self 下 try_lock take，重复取返回 None）
    event_rx: tokio::sync::Mutex<Option<Receiver<ExchangeEvent>>>,
    /// 行情/回报原始流读端（单配发，对齐旧 market_data_rx 语义）
    market_data_rx: tokio::sync::Mutex<Option<Receiver<WsMessage>>>,
}

#[async_trait]
impl ExchangeSession for MockSession {
    fn exchange(&self) -> ExchangeId {
        self.exchange
    }

    fn capabilities(&self) -> CapabilitySet {
        // 披露面 = mock 真实提供的行为面（执行域动作 + 事件注入 + 账户快照读）。
        // 0.28.0 审查 #13：amend_order 报「不支持」却披露 true、account_view
        // 可用却披露 false 的错位已翻正，与真实 STAGE1_CAPABILITIES 同口径。
        CapabilitySet {
            user_events: true,
            // amend_order 未实现，按实现如实披露
            amend: false,
            cancel_batch: true,
            cancel_all: true,
            fetch_order: true,
            order_book: false,
            mark_price_stream: false,
            derivatives_data: false,
            account_view: true,
        }
    }

    fn take_event_rx(&self) -> Option<Receiver<ExchangeEvent>> {
        self.event_rx.try_lock().ok()?.take()
    }

    fn event_sink(&self) -> Sender<ExchangeEvent> {
        self.event_tx.clone()
    }

    async fn connect(&mut self) -> Result<(), ExchangeError> {
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<(), ExchangeError> {
        Ok(())
    }

    // 四域访问器：域 trait 全部由 MockSession 自身实现，返回自身即可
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
impl MarketDataStream for MockSession {
    async fn subscribe(&self, _symbol: Symbol, _interval: &str) -> Result<(), ExchangeError> {
        // mock 无连接编排，订阅即成功（对齐旧 MockAdapter::subscribe 空操作）
        Ok(())
    }

    fn take_market_rx(&self) -> Result<Receiver<WsMessage>, ExchangeError> {
        // 单配发；重复取属于消费方装配 bug，显式失败而非静默 None
        self.market_data_rx
            .try_lock()
            .ok()
            .and_then(|mut rx| rx.take())
            .ok_or_else(|| ExchangeError::ApiError {
                code: -1,
                message: "mock market_data_rx already taken (single dispatch)".into(),
            })
    }

    fn ticker_snapshot(&self, _symbol: &Symbol) -> Option<Ticker> {
        None
    }

    async fn fetch_ohlcv(
        &self,
        symbol: &str,
        interval: &str,
        _limit: u32,
        start_time_ms: Option<i64>,
        end_time_ms: Option<i64>,
    ) -> Result<Vec<Kline>, ExchangeError> {
        // 与 BinanceSession 桥接同语义：携带区间即拒绝——静默拿到错误的 K 线
        // 窗口比报错危险得多
        if start_time_ms.is_some() || end_time_ms.is_some() {
            return Err(ExchangeError::ApiError {
                code: -1,
                message: "fetch_ohlcv time range filter not supported by the mock session".into(),
            });
        }
        let bars = self.inner.lock().unwrap().ohlcv.clone();
        Ok(klines_from_bars(&Symbol::new(symbol), interval, bars))
    }

    async fn instrument_rules(&self, _symbol: &Symbol) -> Result<InstrumentRules, ExchangeError> {
        Err(ExchangeError::ApiError {
            code: -1,
            message: "mock session does not implement instrument_rules".into(),
        })
    }

    async fn subscribe_book(
        &self,
        _symbol: Symbol,
    ) -> Result<Arc<tokio::sync::RwLock<axon_book::Book>>, ExchangeError> {
        if self.inner.lock().unwrap().fail_book_subscribe {
            return Err(ExchangeError::ApiError {
                code: -1,
                message: "mock exchange has no full order book".into(),
            });
        }
        Ok(Arc::new(tokio::sync::RwLock::new(axon_book::Book {
            symbol: _symbol.to_string(),
            bids: axon_book::BookSide { levels: Vec::new() },
            asks: axon_book::BookSide { levels: Vec::new() },
            last_update_id: 0,
            first_usable_update_id: 0,
        })))
    }
}

#[async_trait]
impl Execution for MockSession {
    async fn submit_order(&self, spec: OrderSpec) -> Result<SubmitAck, ExchangeError> {
        // 连接类错误（非业务拒绝）：place 响应失败语义在场
        if self.inner.lock().unwrap().fail_submit {
            return Err(ExchangeError::ConnectionFailed(
                "mock submit_order failure (response loss)".into(),
            ));
        }
        // 对齐旧 send_order：只记录不成交，回执透传 client id（venue 号恒 None）
        let order = order_from_spec(spec)?;
        let client_order_id: ClientOrderId = order.client_order_id;
        self.inner.lock().unwrap().sent_orders.push(order);
        Ok(SubmitAck {
            client_order_id,
            venue_order_id: None,
            timestamp_ms: chrono::Utc::now().timestamp_millis(),
        })
    }

    async fn cancel_order(&self, locate: OrderRef) -> Result<CancelReport, ExchangeError> {
        // 对齐旧 cancel_order 空操作：恒受理；撤后终态以事件流为准（status None）
        Ok(CancelReport {
            locate,
            ok: true,
            error: None,
            status: None,
        })
    }

    async fn cancel_batch(
        &self,
        locates: Vec<OrderRef>,
    ) -> Result<Vec<CancelReport>, ExchangeError> {
        // 能力披露 true，行为面逐单调 cancel_order（部分失败不回滚的契约一致）
        let mut reports = Vec::with_capacity(locates.len());
        for locate in locates {
            reports.push(self.cancel_order(locate).await?);
        }
        Ok(reports)
    }

    async fn cancel_all(&self, _symbol: &str) -> Result<u32, ExchangeError> {
        // mock 无未结订单台账，撤 0 单即为真
        Ok(0)
    }

    async fn amend_order(&self, _amend: AmendOrder) -> Result<SubmitAck, ExchangeError> {
        // 能力披露 true 但无成交/挂单状态机，剧情无法推进时显式失败
        Err(ExchangeError::ApiError {
            code: -1,
            message: "mock session does not implement amend_order".into(),
        })
    }

    async fn fetch_order(&self, locate: OrderRef) -> Result<OrderUpdate, ExchangeError> {
        // mock 没有订单台账：按测试脚本应答，并记录定位参数供断言
        let reply = {
            let mut state = self.inner.lock().unwrap();
            state.fetch_order_calls.push(locate);
            state.fetch_order_reply.clone()
        };
        match reply {
            FetchOrderReply::NotFound => Err(ExchangeError::ApiError {
                code: -2013,
                message: "Order does not exist.".into(),
            }),
            FetchOrderReply::Found(update) => Ok(update),
            FetchOrderReply::NetworkError => Err(ExchangeError::ConnectionFailed(
                "mock fetch_order network error".into(),
            )),
        }
    }

    async fn open_orders(&self, _symbol: Option<&str>) -> Result<Vec<OrderUpdate>, ExchangeError> {
        // mock 的回报由测试注入 WsMessage 驱动，无 REST 未结订单台账
        Ok(Vec::new())
    }

    async fn my_trades(
        &self,
        _symbol: &str,
        _start_time_ms: Option<i64>,
        _end_time_ms: Option<i64>,
        _limit: u32,
    ) -> Result<Vec<UserTrade>, ExchangeError> {
        // 对齐旧 fetch_my_trades：REST 逐笔成交全量返回
        Ok(self.inner.lock().unwrap().trades.clone())
    }

    async fn order_history(
        &self,
        _symbol: &str,
        _start_time_ms: Option<i64>,
        _end_time_ms: Option<i64>,
        _limit: u32,
    ) -> Result<Vec<OrderUpdate>, ExchangeError> {
        Err(ExchangeError::ApiError {
            code: -1,
            message: "mock session does not implement order_history".into(),
        })
    }

    fn latest_order_status(&self, _client_order_id: &ClientOrderId) -> Option<OrderStatus> {
        None
    }
}

#[async_trait]
impl AccountQuery for MockSession {
    fn exchange(&self) -> ExchangeId {
        self.exchange
    }

    async fn balances(
        &self,
    ) -> Result<std::collections::HashMap<String, AccountBalance>, ExchangeError> {
        // 对齐旧 get_balance：空表
        Ok(std::collections::HashMap::new())
    }

    async fn futures_balances(
        &self,
    ) -> Result<std::collections::HashMap<String, AccountBalance>, ExchangeError> {
        Ok(std::collections::HashMap::new())
    }

    async fn positions(&self) -> Result<Vec<Position>, ExchangeError> {
        Ok(self.inner.lock().unwrap().positions.clone())
    }

    async fn account_view(&self) -> Result<AccountView, ExchangeError> {
        Ok(AccountView {
            info: self.inner.lock().unwrap().account.clone(),
            symbol_margins: Vec::new(),
        })
    }

    async fn set_margin_type(
        &self,
        _symbol: &str,
        _margin_type: MarginType,
    ) -> Result<(), ExchangeError> {
        Err(ExchangeError::ApiError {
            code: -1,
            message: "mock session does not support margin type".into(),
        })
    }

    async fn set_leverage(&self, _symbol: &str, _leverage: u8) -> Result<(), ExchangeError> {
        Err(ExchangeError::ApiError {
            code: -1,
            message: "mock session does not support leverage".into(),
        })
    }

    async fn set_position_mode(&self, _hedge_mode: bool) -> Result<(), ExchangeError> {
        Err(ExchangeError::ApiError {
            code: -1,
            message: "mock session does not support position mode".into(),
        })
    }

    async fn leverage_brackets(
        &self,
        _symbol: Option<&str>,
    ) -> Result<Vec<LeverageBracket>, ExchangeError> {
        Err(ExchangeError::ApiError {
            code: -1,
            message: "mock session does not support leverage brackets".into(),
        })
    }
}

#[async_trait]
impl DerivativesData for MockSession {
    async fn funding_rate(&self, _symbol: &str) -> Result<FundingRate, ExchangeError> {
        Err(ExchangeError::ApiError {
            code: -1,
            message: "mock session does not support funding rate".into(),
        })
    }

    async fn open_interest(&self, _symbol: &str) -> Result<OpenInterest, ExchangeError> {
        Err(ExchangeError::ApiError {
            code: -1,
            message: "mock session does not support open interest".into(),
        })
    }

    async fn long_short_ratio(&self, _symbol: &str) -> Result<LongShortRatio, ExchangeError> {
        Err(ExchangeError::ApiError {
            code: -1,
            message: "mock session does not support long short ratio".into(),
        })
    }
}

/// 造一个「session Arc + 测试句柄」对（ExchangeSession 装配面）。
///
/// session 交给消费方（事件流 + 执行域动作同源），handle 留在测试里模拟
/// 交易所侧行为——两者看到的是同一份账本状态。
pub(crate) fn mock_session(
    exchange_id: ExchangeId,
) -> (
    Arc<tokio::sync::Mutex<Box<dyn ExchangeSession>>>,
    MockHandle,
) {
    let (message_tx, message_rx) = mpsc::channel(256);
    let (event_tx, event_rx) = mpsc::channel(256);
    let state = Arc::new(Mutex::new(MockExchange {
        positions: Vec::new(),
        account: AccountInfo {
            total_balance: Decimal::from(10_000),
            available_balance: Decimal::from(10_000),
            unrealized_pnl: Decimal::ZERO,
            margin_used: Decimal::ZERO,
            initial_margin: Decimal::ZERO,
            maintenance_margin: Decimal::ZERO,
            position_mode: PositionMode::Net,
            as_of_ms: 0,
        },
        trades: Vec::new(),
        sent_orders: Vec::new(),
        ohlcv: Vec::new(),
        fetch_order_calls: Vec::new(),
        fetch_order_reply: FetchOrderReply::NotFound,
        fail_submit: false,
        fail_book_subscribe: false,
        message_tx,
        // 句柄侧的注入端与会话侧 event_sink() 同源同通道
        event_tx: event_tx.clone(),
    }));
    let session = MockSession {
        exchange: exchange_id,
        inner: Arc::clone(&state),
        event_tx,
        event_rx: tokio::sync::Mutex::new(Some(event_rx)),
        market_data_rx: tokio::sync::Mutex::new(Some(message_rx)),
    };
    (
        Arc::new(tokio::sync::Mutex::new(Box::new(session))),
        MockHandle(state),
    )
}
