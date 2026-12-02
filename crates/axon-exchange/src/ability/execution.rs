//! 执行域：订单生命周期动作。CRITICAL：所有动作必须先走本地 OrderLifecycleManager
//! （沿用各品牌 session 的订单执行路径），保证幂等与状态机一致。

use crate::ability::types::{
    AmendOrder, CancelReport, ClientOrderId, OrderRef, OrderSpec, Result, VenueOrderId,
};
use crate::types::{OrderStatus, OrderUpdate, UserTrade};
use async_trait::async_trait;

/// 下单同步回执：已知订单号信息（venue 号可能滞后，None 允许）
#[derive(Debug, Clone)]
pub struct SubmitAck {
    pub client_order_id: ClientOrderId,
    pub venue_order_id: Option<VenueOrderId>,
    pub timestamp_ms: i64,
}

/// 一次连接内复用的执行域。
#[async_trait]
pub trait Execution: Send + Sync {
    /// 提交订单。错误契约：失败收敛为 ApiError { code, message } 交易所原文。
    async fn submit_order(&self, spec: OrderSpec) -> Result<SubmitAck>;
    /// 精确撤单
    async fn cancel_order(&self, locate: OrderRef) -> Result<CancelReport>;
    /// 批量撤单（逐单回执；部分失败不回滚）
    async fn cancel_batch(&self, locates: Vec<OrderRef>) -> Result<Vec<CancelReport>>;
    /// 撤该品种全部未结订单
    async fn cancel_all(&self, symbol: &str) -> Result<u32>;
    /// 改单（原位修改价格/数量，订单标识不变；各平台语义差异由适配器收口，
    /// 不支持改单的平台返回 Unsupported）
    async fn amend_order(&self, amend: AmendOrder) -> Result<SubmitAck>;
    /// 精确查单（撤单/对账用）
    async fn fetch_order(&self, locate: OrderRef) -> Result<OrderUpdate>;
    /// 未结订单列表
    async fn open_orders(&self, symbol: Option<&str>) -> Result<Vec<OrderUpdate>>;
    /// 成交回执（我的成交）
    async fn my_trades(
        &self,
        symbol: &str,
        start_time_ms: Option<i64>,
        end_time_ms: Option<i64>,
        limit: u32,
    ) -> Result<Vec<UserTrade>>;
    /// 历史订单查询（含已撤/已成交全生命周期）
    async fn order_history(
        &self,
        symbol: &str,
        start_time_ms: Option<i64>,
        end_time_ms: Option<i64>,
        limit: u32,
    ) -> Result<Vec<OrderUpdate>>;
    /// 订单状态观测的最近渠道值（不发起网络请求，读本地 lifecycle）
    fn latest_order_status(&self, client_order_id: &ClientOrderId) -> Option<OrderStatus>;
}
