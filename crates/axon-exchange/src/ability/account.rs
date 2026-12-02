//! 账户域：余额/持仓/保证金元信息。读面，不产生订单动作。

use crate::ability::types::{AccountView, Result};
use crate::types::{AccountBalance, ExchangeId, LeverageBracket, MarginType, Position};
use async_trait::async_trait;

#[async_trait]
pub trait AccountQuery: Send + Sync {
    fn exchange(&self) -> ExchangeId;
    /// 保证金账户余额表（asset → balance）
    async fn balances(&self) -> Result<std::collections::HashMap<String, AccountBalance>>;
    /// 现货伞型余额（无现货域的恒空 map）
    async fn spot_balances(&self) -> Result<std::collections::HashMap<String, AccountBalance>> {
        Ok(std::collections::HashMap::new())
    }
    /// 保证金账户余额（细列）
    async fn futures_balances(&self) -> Result<std::collections::HashMap<String, AccountBalance>>;
    /// 当前持仓（单向/双向对冲模式语义在本方法内归一为 side+quantity）
    async fn positions(&self) -> Result<Vec<Position>>;
    /// 账户总览快照（M4 前等价 account_info）
    async fn account_view(&self) -> Result<AccountView>;
    /// 逐仓/全仓设置
    async fn set_margin_type(&self, symbol: &str, margin_type: MarginType) -> Result<()>;
    async fn set_leverage(&self, symbol: &str, leverage: u8) -> Result<()>;
    async fn set_position_mode(&self, hedge_mode: bool) -> Result<()>;
    async fn leverage_brackets(&self, symbol: Option<&str>) -> Result<Vec<LeverageBracket>>;
}
