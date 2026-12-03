//! Binance 行情域：直调会话行情方法（Task 0.9 拆桥后）。

use crate::ability::stream::MarketDataStream;
use crate::ability::types::{InstrumentRules, Result};
use crate::error::ExchangeError;
use crate::session::binance::BinanceSession;
use crate::session::klines_from_bars;
use crate::types::{Kline, Symbol, Ticker, WsMessage};
use async_trait::async_trait;
use tokio::sync::mpsc;

#[async_trait]
impl MarketDataStream for BinanceSession {
    async fn subscribe(&self, symbol: Symbol, interval: &str) -> Result<()> {
        // K 线周期是会话自身字段（拆桥前为 with_kline_interval 构建器入参）：
        // 订阅即采纳本次粒度，重连重订阅沿用该值（market.rs::build_streams 消费）。
        // 冻结层内部按 subscribed_symbols 去重，幂等契约成立。
        self.set_kline_interval(interval);
        self.subscribe(&[symbol]).await
    }

    fn take_market_rx(&self) -> Result<mpsc::Receiver<WsMessage>> {
        // 会话 take_market_rx 同步取 Option 的单派发语义；trait 契约限定装配期
        // 由 pump 同步调用一次。
        self.take_market_rx()
            .ok_or_else(|| ExchangeError::ConnectionFailed("market rx already taken".into()))
    }

    fn ticker_snapshot(&self, symbol: &Symbol) -> Option<Ticker> {
        self.sync_read_ticker(symbol)
    }

    async fn fetch_ohlcv(
        &self,
        symbol: &str,
        interval: &str,
        limit: u32,
        start_time_ms: Option<i64>,
        end_time_ms: Option<i64>,
    ) -> Result<Vec<Kline>> {
        // REST 面未暴露 startTime/endTime；携带区间即拒绝——静默丢条件
        // 会拿到错误的 K 线窗口，比报错危险得多。区间能力 M2 接入。
        if start_time_ms.is_some() || end_time_ms.is_some() {
            return Err(ExchangeError::ApiError {
                code: -1,
                message: "fetch_ohlcv time range filter not supported in M0".into(),
            });
        }
        let bars = self
            .fetch_ohlcv(&Symbol::new(symbol), interval, limit as usize)
            .await?;
        Ok(klines_from_bars(&Symbol::new(symbol), interval, bars))
    }

    async fn instrument_rules(&self, _symbol: &Symbol) -> Result<InstrumentRules> {
        // 会话 lot/exchangeInfo 解析只有 stepSize、无 tickSize，规格化规则面
        // M2 随 Execution 规格化一并接入；此前消费方不应调用。
        Err(ExchangeError::ApiError {
            code: -1,
            message: "instrument_rules not available before M2".into(),
        })
    }

    async fn subscribe_book(
        &self,
        symbol: Symbol,
    ) -> Result<std::sync::Arc<tokio::sync::RwLock<axon_book::Book>>> {
        // 固有方法优先于 trait 方法解析，与 take_market_rx 同型，不构成递归
        self.subscribe_book(symbol).await
    }
}
