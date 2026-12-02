//! 行情域：实时流订阅 + 历史拉取。
//! 契约中立：本域只负责"订阅即得 WsMessage 原始流"；行情二次解读（bar 聚合）在消费侧。

use crate::ability::types::{InstrumentRules, Result};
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
}
