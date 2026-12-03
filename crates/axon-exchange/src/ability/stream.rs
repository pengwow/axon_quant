//! 行情域：实时流订阅 + 历史拉取。
//! 契约中立：本域只负责"订阅即得 WsMessage 原始流"；行情二次解读（bar 聚合）在消费侧。

use crate::ability::types::{InstrumentRules, Result};
use crate::error::ExchangeError;
use crate::types::{Kline, Symbol, Ticker, WsMessage};
use async_trait::async_trait;
use tokio::sync::mpsc;

/// 一次连接内复用的行情域。方法全部 `&self`，内部实现用无锁/通道自持可变性。
#[async_trait]
pub trait MarketDataStream: Send + Sync {
    /// 订阅指定品种的 bar 流。CRITICAL：重复订阅同一品种必须幂等（去重）。
    async fn subscribe(&self, symbol: Symbol, interval: &str) -> Result<()>;
    /// 取行情原始流接收端；仅允许调用一次（连接装配时由 pump 持有）
    fn take_market_rx(&self) -> Result<mpsc::Receiver<WsMessage>>;
    /// 交易所连接后最后一次 ticker 快照（无则 None）
    fn ticker_snapshot(&self, symbol: &Symbol) -> Option<Ticker>;
    /// K 线历史拉取（含交易所限速语义）
    async fn fetch_ohlcv(
        &self,
        symbol: &str,
        interval: &str,
        limit: u32,
        start_time_ms: Option<i64>,
        end_time_ms: Option<i64>,
    ) -> Result<Vec<Kline>>;
    /// 交易对规则（M2 起被 Execution 用于规格化，读者自查）
    async fn instrument_rules(&self, symbol: &Symbol) -> Result<InstrumentRules>;

    /// 订阅某品种的订单簿增量流并启动维护器（REST 快照 + WS 增量 + 断链自愈）。
    ///
    /// 返回已有的同步手柄：`read()` 读当前盘口视图。断链重建期间保留上一份
    /// 有效视图，同时通过事件口发 `ExchangeEvent::DepthDepleted`（消费侧据此
    /// 感知「视图可能滞后」）。首次同步完成前返回占位空簿。
    ///
    /// 默认实现返回不支持：仅具备订单簿能力的会话覆写。
    async fn subscribe_book(
        &self,
        _symbol: Symbol,
    ) -> Result<std::sync::Arc<tokio::sync::RwLock<axon_book::Book>>> {
        Err(ExchangeError::ApiError {
            code: -1,
            message: "order book subscription not supported".into(),
        })
    }
}
