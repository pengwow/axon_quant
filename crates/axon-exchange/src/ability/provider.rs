//! 会话提供方：品牌实现注册表。新交易所接入 = 实现适配层 + 注册 Provider，零核心改动。

use crate::ability::session::ExchangeSession;
use crate::ability::types::Result;
use crate::types::ExchangeConfig;
use async_trait::async_trait;

/// 会话工厂：从中立 config 装配品牌会话。
#[async_trait]
pub trait AdapterProvider: Send + Sync {
    fn name(&self) -> &'static str;
    async fn create_session(&self, config: ExchangeConfig) -> Result<Box<dyn ExchangeSession>>;
}

/// 注册表：静态在案（YAGNI：不运行期注入，新交易所在本文件补一行 match arm）。
pub fn provider_for(exchange: &str) -> Result<&'static dyn AdapterProvider> {
    match exchange {
        // Task 0.3 建 crates/axon-exchange/src/session/ 后按计划原稿补回两个 arm
        //（"binance" => Ok(&crate::session::BinanceProvider ..)、"okx" => Ok(&crate::session::OkxProvider ..)），
        // 该顺序性前向引用无法在本任务内编译，见 commit 说明。
        // ponytail: 静态 match 而非动态注册——当前仅 2 家，第三次接入时再引 AnyMap/运行期注册
        // 计划原稿错误变体为 ExchangeError::Config，error.rs 无该变体且计划 §0.6 禁止改
        // 错误枚举形态，暂用现有 ParseError 承载"未注册交易所"，Task 0.3 接线时统一。
        _ => Err(crate::error::ExchangeError::ParseError(format!(
            "no provider registered for '{exchange}'"
        ))),
    }
}
