//! Binance 推导域：直调会话 funding/OI/lsr 方法（Task 0.9 拆桥后）。

use crate::ability::derivatives::DerivativesData;
use crate::ability::types::Result;
use crate::session::binance::BinanceSession;
use crate::types::{FundingRate, LongShortRatio, OpenInterest};
use async_trait::async_trait;

#[async_trait]
impl DerivativesData for BinanceSession {
    async fn funding_rate(&self, symbol: &str) -> Result<FundingRate> {
        self.get_funding_rate(symbol).await
    }

    async fn open_interest(&self, symbol: &str) -> Result<OpenInterest> {
        self.get_open_interest(symbol).await
    }

    async fn long_short_ratio(&self, symbol: &str) -> Result<LongShortRatio> {
        self.get_long_short_ratio(symbol).await
    }
}
