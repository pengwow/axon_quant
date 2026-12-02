//! Binance 账户域：直调会话账户方法（Task 0.9 拆桥后）。

use std::collections::HashMap;

use crate::ability::account::AccountQuery;
use crate::ability::types::{AccountView, Result};
use crate::error::ExchangeError;
use crate::session::binance::BinanceSession;
use crate::types::{AccountBalance, ExchangeId, LeverageBracket, MarginType, Position};
use async_trait::async_trait;

#[async_trait]
impl AccountQuery for BinanceSession {
    fn exchange(&self) -> ExchangeId {
        ExchangeId::Binance
    }

    /// 三个余额口各自直调会话同名方法，保留其既有路由语义（现货配置打现货
    /// 账户、合约域打合约账户）；不在此改道，避免双倍计费/错域暴露。
    async fn balances(&self) -> Result<HashMap<String, AccountBalance>> {
        self.get_balance().await
    }

    async fn spot_balances(&self) -> Result<HashMap<String, AccountBalance>> {
        self.get_spot_balance().await
    }

    async fn futures_balances(&self) -> Result<HashMap<String, AccountBalance>> {
        self.get_futures_balance().await
    }

    async fn positions(&self) -> Result<Vec<Position>> {
        self.get_positions().await
    }

    async fn account_view(&self) -> Result<AccountView> {
        // M4 前等价会话 get_account_info 读面；capability 账户视图置位随之演进。
        self.get_account_info().await
    }

    async fn set_margin_type(&self, symbol: &str, margin_type: MarginType) -> Result<()> {
        self.set_margin_type(symbol, margin_type).await
    }

    async fn set_leverage(&self, symbol: &str, leverage: u8) -> Result<()> {
        self.set_leverage(symbol, leverage).await
    }

    async fn set_position_mode(&self, hedge_mode: bool) -> Result<()> {
        self.set_position_mode(hedge_mode).await
    }

    async fn leverage_brackets(&self, symbol: Option<&str>) -> Result<Vec<LeverageBracket>> {
        // 会话按单品种查询；全市场聚合面未透出，None 即拒绝。
        let Some(symbol) = symbol else {
            return Err(ExchangeError::ApiError {
                code: -1,
                message: "leverage_brackets requires a symbol (session delegates per-symbol query)"
                    .into(),
            });
        };
        self.get_leverage_brackets(symbol).await
    }
}
