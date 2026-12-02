//! Binance 账户域：直调会话账户方法（Task 0.9 拆桥后）。

use std::collections::HashMap;

use crate::ability::account::AccountQuery;
use crate::ability::types::{AccountView, Result, SymbolMarginView};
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
        // 三源合一：余额面（/fapi/v2/account）+ 逐品种保证金占用（positionRisk）。
        // WS 增量状态（Balance/Position 事件）归属 worker 侧缓存（live_driver
        // AccountEventCache），本方法只出最新一次 REST 聚合快照，不把 WS 状态
        // 塞进 exchange crate。
        let info = self.get_account_info().await?;
        // 现货域 get_positions 内部兜底返回空 vec，symbol_margins 随之为空
        let positions = self.get_positions().await?;
        let symbol_margins = positions
            .into_iter()
            .map(|p| {
                // notional = |qty × mark_price|（quantity 已是绝对值，方向由 side 表达）；
                // mark_price 缺失（旧版终端未回报）时按 0 兜底，字段本身不设 None，
                // 与 positionRisk notional 的绝对值口径一致
                let notional = p.quantity * p.mark_price.unwrap_or_default();
                // positionRisk 不逐品种披露保证金占用比率，恒 None=未披露
                SymbolMarginView {
                    symbol: p.symbol,
                    notional,
                    initial_margin: p.initial_margin,
                    margin_ratio: None,
                }
            })
            .collect();
        Ok(AccountView {
            info,
            symbol_margins,
        })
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
