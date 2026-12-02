//! Binance 推导域（过桥）：一行委托冻结层 funding/OI/lsr 方法段。

use crate::ability::derivatives::DerivativesData;
use crate::ability::types::Result;
use crate::session::binance::BinanceSession;
use crate::traits::ExchangeAdapter;
use crate::types::{FundingRate, LongShortRatio, OpenInterest};
use async_trait::async_trait;

#[async_trait]
impl DerivativesData for BinanceSession {
    async fn funding_rate(&self, symbol: &str) -> Result<FundingRate> {
        self.inner.lock().await.get_funding_rate(symbol).await
    }

    async fn open_interest(&self, symbol: &str) -> Result<OpenInterest> {
        self.inner.lock().await.get_open_interest(symbol).await
    }

    async fn long_short_ratio(&self, symbol: &str) -> Result<LongShortRatio> {
        self.inner.lock().await.get_long_short_ratio(symbol).await
    }
}
