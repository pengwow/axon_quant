use std::collections::HashMap;

use async_trait::async_trait;
use tokio::sync::mpsc;

use axon_core::Bar;

use crate::error::ExchangeError;
use crate::types::{
    AccountBalance, AccountInfo, DepthSnapshot, ExchangeId, ExchangeOrder, FundingRate,
    IncomeRecord, LeverageBracket, LongShortRatio, MarginType, OpenInterest, Order, OrderId,
    Position, Symbol, Ticker, UserTrade, WsMessage,
};

#[async_trait]
pub trait ExchangeAdapter: Send + Sync {
    fn exchange_id(&self) -> ExchangeId;
    async fn connect(&mut self) -> Result<(), ExchangeError>;
    async fn disconnect(&mut self) -> Result<(), ExchangeError>;
    async fn subscribe(&mut self, symbols: &[Symbol]) -> Result<(), ExchangeError>;
    async fn send_order(&mut self, order: Order) -> Result<OrderId, ExchangeError>;
    async fn cancel_order(&mut self, order_id: OrderId) -> Result<(), ExchangeError>;
    async fn get_balance(&self) -> Result<HashMap<String, AccountBalance>, ExchangeError>;
    async fn get_positions(&self) -> Result<Vec<Position>, ExchangeError>;
    fn get_depth(&self, symbol: &Symbol) -> Option<DepthSnapshot>;
    fn get_ticker(&self, symbol: &Symbol) -> Option<Ticker>;
    fn market_data_rx(&self) -> mpsc::Receiver<WsMessage>;

    // === 杠杆/合约(Stage 4' D 新增)===
    // 现货交易所对以下方法返回 `ExchangeError::OrderRejected` 或类似语义错误;
    // Binance USDⓈ-M + OKX V5 适配器提供完整实现。

    /// 设置杠杆倍数(合约 1-125x)
    async fn set_leverage(&self, symbol: &str, leverage: u8) -> Result<(), ExchangeError>;

    /// 设置保证金模式(逐仓 / 全仓)
    async fn set_margin_type(
        &self,
        symbol: &str,
        margin_type: MarginType,
    ) -> Result<(), ExchangeError>;

    /// 获取杠杆分层(每个 symbol 的 max_notional 上限)
    async fn get_leverage_brackets(
        &self,
        symbol: &str,
    ) -> Result<Vec<LeverageBracket>, ExchangeError>;

    /// 设置持仓模式(`true`=对冲 hedge,`false`=单向 net)
    async fn set_position_mode(&self, hedge_mode: bool) -> Result<(), ExchangeError>;

    /// 获取资金费率(永续合约 8h 结算)
    async fn get_funding_rate(&self, symbol: &str) -> Result<FundingRate, ExchangeError>;

    /// 获取完整账户信息(余额 + 未实现盈亏 + 保证金占用)
    async fn get_account_info(&self) -> Result<AccountInfo, ExchangeError>;

    /// 获取持仓量(未平仓合约数,市场情绪指标)
    async fn get_open_interest(&self, symbol: &str) -> Result<OpenInterest, ExchangeError>;

    /// 获取多空账户比(主动买入/卖出成交量比,市场情绪指标)
    async fn get_long_short_ratio(&self, symbol: &str) -> Result<LongShortRatio, ExchangeError>;

    /// 获取历史 K 线（实盘启动时填充 KlineBuffer）
    ///
    /// Args:
    /// - `symbol`: 交易对
    /// - `interval`: K 线周期字符串（"1m", "5m", "1h", "4h", "1d"）
    /// - `limit`: 返回根数（交易所上限通常 1000）
    async fn fetch_ohlcv(
        &self,
        symbol: &Symbol,
        interval: &str,
        limit: usize,
    ) -> Result<Vec<Bar>, ExchangeError>;

    /// 拉取账户成交明细（REST 独立数据源，用于成交对账 / 断线补齐）
    ///
    /// 默认实现返回错误：adapter 不带成交通道（如 axon-llm 的 mock），
    /// 用到成交对账的消费方必须自行实现或显式不支持。
    ///
    /// Args:
    /// - `symbol`: 交易对
    /// - `since_ms`: 起始时间（毫秒，含）；不传则返回最近 `limit` 笔
    /// - `limit`: 返回条数上限（交易所通常 1000）
    async fn fetch_my_trades(
        &self,
        symbol: &Symbol,
        since_ms: Option<i64>,
        limit: u32,
    ) -> Result<Vec<UserTrade>, ExchangeError> {
        let _ = (symbol, since_ms, limit);
        Err(ExchangeError::ApiError {
            code: -1,
            message: "fetch_my_trades not implemented for this adapter".into(),
        })
    }

    // === 账户查询 / 挂单 / 流水（对账与账户快照用）===
    // 以下均为签名端点；不支持该能力的适配器（现货 mock / axon-llm mock）
    // 走默认实现返回不支持错误。

    /// 查询交易所挂单（openOrders）。`symbol=None` 查全部品种。
    async fn get_open_orders(
        &self,
        symbol: Option<&str>,
    ) -> Result<Vec<ExchangeOrder>, ExchangeError> {
        let _ = symbol;
        Err(ExchangeError::ApiError {
            code: -1,
            message: "get_open_orders not implemented for this adapter".into(),
        })
    }

    /// 查询订单历史（allOrders，含已成交/已撤销），最近 `limit` 条
    async fn fetch_order_history(
        &self,
        symbol: &str,
        limit: u32,
    ) -> Result<Vec<ExchangeOrder>, ExchangeError> {
        let _ = (symbol, limit);
        Err(ExchangeError::ApiError {
            code: -1,
            message: "fetch_order_history not implemented for this adapter".into(),
        })
    }

    /// 按交易所原生编号撤单（allOrders / openOrders 里拿到的 orderId 直接撤，
    /// 不要求走本地派单的 client_order_id 映射）
    async fn cancel_exchange_order(
        &self,
        symbol: &str,
        order_id: Option<&str>,
        orig_client_order_id: Option<&str>,
    ) -> Result<(), ExchangeError> {
        let _ = (symbol, order_id, orig_client_order_id);
        Err(ExchangeError::ApiError {
            code: -1,
            message: "cancel_exchange_order not implemented for this adapter".into(),
        })
    }

    /// 查询资金流水（如 FUNDING_FEE 资金费对账）。参数均可选，limit 上限 1000。
    async fn get_income(
        &self,
        symbol: Option<&str>,
        income_type: Option<&str>,
        start_ms: Option<i64>,
        end_ms: Option<i64>,
        limit: u32,
    ) -> Result<Vec<IncomeRecord>, ExchangeError> {
        let _ = (symbol, income_type, start_ms, end_ms, limit);
        Err(ExchangeError::ApiError {
            code: -1,
            message: "get_income not implemented for this adapter".into(),
        })
    }

    /// 查询现货账户余额（显式走现货域 /api/v3/account）。
    ///
    /// 币安三个余额读数的分工：[`Self::get_balance`] 经交易域路由打
    /// /api/v3/account（现货账户端点——合约 base URL 不服务 /api/v3/*，
    /// 合约 adapter 请勿调用）；本方法固定打现货 base URL，持有同一 API
    /// key 时两侧账户页分别查；合约余额请用 [`Self::get_futures_balance`]。
    async fn get_spot_balance(&self) -> Result<HashMap<String, AccountBalance>, ExchangeError> {
        Err(ExchangeError::ApiError {
            code: -1,
            message: "get_spot_balance not implemented for this adapter".into(),
        })
    }

    /// 查询合约（USDⓈ-M）账户余额（/fapi/v2/balance）。
    ///
    /// 返回结构与 [`Self::get_balance`] 同构；locked 由 balance -
    /// availableBalance 推出。现货/旧版本 adapter 返回 Unsupported 语基线错误。
    async fn get_futures_balance(&self) -> Result<HashMap<String, AccountBalance>, ExchangeError> {
        Err(ExchangeError::ApiError {
            code: -1,
            message: "get_futures_balance not implemented for this adapter".into(),
        })
    }
}
