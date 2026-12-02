//! 会话抽象：能力域 trait 在单对象上的拼装面。CRITICAL：会话对象是唯一装配物，
//! 任何消费方拿到的都是 `Box<dyn ExchangeSession>` 或引用域 trait，绝不引品牌具体型。

use crate::ability::derivatives::DerivativesData;
use crate::ability::execution::Execution;
use crate::ability::types::{ExchangeEvent, Result};
use crate::types::ExchangeId;
use async_trait::async_trait;
use tokio::sync::mpsc::{Receiver, Sender};

/// 能力披露集：消费方按位降级；serde 供跨进程透出
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct CapabilitySet {
    pub user_events: bool,
    pub amend: bool,
    pub cancel_batch: bool,
    pub cancel_all: bool,
    pub fetch_order: bool,
    pub order_book: bool,
    pub mark_price_stream: bool,
    pub derivatives_data: bool,
    pub account_view: bool,
}

impl CapabilitySet {
    /// Binance 第一阶段披露集（M1 置 user_events 之类按里程碑演进）
    pub const fn binance_stage1() -> Self {
        Self {
            user_events: true,
            amend: false,             // M2 置位
            cancel_batch: false,      // M2 置位
            cancel_all: false,        // M2 置位
            fetch_order: false,       // M2 置位
            order_book: false,        // M3 置位
            mark_price_stream: false, // M5 置位
            derivatives_data: true,
            account_view: false, // M4 置位
        }
    }
}

/// 会话：一个交易所账户进程内全生命周期的门面。
#[async_trait]
pub trait ExchangeSession: Send + Sync {
    fn exchange(&self) -> ExchangeId;
    fn capabilities(&self) -> CapabilitySet;
    /// 统一事件流出队（账户/订单域 + 推流）。装配期调用一次；多次调用返回 None。
    /// M0 的 BinanceSession 内部先偏向"sender 持有 + lifecycle 桥接"，M1 起全量填。
    fn take_event_rx(&self) -> Option<Receiver<ExchangeEvent>>;
    /// 事件回流口（worker/lifecycle 把终态填入；非品牌实现不适用）
    fn event_sink(&self) -> Sender<ExchangeEvent>;

    async fn connect(&mut self) -> Result<()>;
    async fn disconnect(&mut self) -> Result<()>;

    fn market_data(&self) -> &dyn MarketDataStream;
    fn execution(&self) -> &dyn Execution;
    fn account(&self) -> &dyn AccountQuery;
    fn derivatives(&self) -> &dyn DerivativesData;
}

use crate::ability::account::AccountQuery;
use crate::ability::stream::MarketDataStream;
