//! 推导域：资金费/未平仓量/多空比等派生数据（REST 面）。
//! M5 的 markPrice/funding 推流走 exchange events，不在本 trait。

use crate::ability::types::Result;
use crate::types::{FundingRate, LongShortRatio, OpenInterest};
use async_trait::async_trait;

#[async_trait]
pub trait DerivativesData: Send + Sync {
    async fn funding_rate(&self, symbol: &str) -> Result<FundingRate>;
    async fn open_interest(&self, symbol: &str) -> Result<OpenInterest>;
    async fn long_short_ratio(&self, symbol: &str) -> Result<LongShortRatio>;
}
