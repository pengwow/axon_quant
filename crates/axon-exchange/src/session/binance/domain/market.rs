//! Binance 行情域（过桥）：一行委托冻结层行情方法段。
//! 拆桥（Task 0.9）后改为直接持有 WSS 句柄与 fanout。

use crate::ability::stream::MarketDataStream;
use crate::ability::types::{InstrumentRules, Result};
use crate::error::ExchangeError;
use crate::session::binance::BinanceSession;
use crate::session::klines_from_bars;
use crate::traits::ExchangeAdapter;
use crate::types::{Kline, Symbol, Ticker, WsMessage};
use async_trait::async_trait;
use tokio::sync::mpsc;

#[async_trait]
impl MarketDataStream for BinanceSession {
    async fn subscribe(&self, symbol: Symbol, interval: &str) -> Result<()> {
        // K 线周期在冻结层构造期固定（with_kline_interval 属构建器），桥接面
        // 不透传 interval；冻结层内部按 subscribed_symbols 去重，幂等契约成立。
        let _ = interval;
        self.inner.lock().await.subscribe(&[symbol]).await
    }

    fn take_market_rx(&self) -> Result<mpsc::Receiver<WsMessage>> {
        // 冻结层 market_data_rx 本就是阻塞锁取 Option 的单派发语义；trait 契约
        // 限定装配期由 pump 同步调用一次，与旧行为完全同态（异步上下文误用会
        // panic，与冻结层一致）。
        Ok(self.inner.blocking_lock().market_data_rx())
    }

    fn ticker_snapshot(&self, symbol: &Symbol) -> Option<Ticker> {
        // ponytail: try_lock 争用时退化为"无快照"——读面非关键路径；
        // 争用仅出现在连接编排进行中的窗口。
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
        // 冻结层 REST 面未暴露 startTime/endTime；携带区间即拒绝——静默丢条件
        // 会拿到错误的 K 线窗口，比报错危险得多。区间能力随拆桥接入。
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
        // 冻结层 lot/exchangeInfo 解析私有（lot_step_for 只有 stepSize、无 tickSize），
        // 规格化规则面 M2 随 Execution 规格化一并接入；此前消费方不应调用。
        Err(ExchangeError::ApiError {
            code: -1,
            message: "instrument_rules not available before M2 (frozen-adapter bridge)".into(),
        })
    }
}
