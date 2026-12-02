//! Binance 执行域（过桥）：委托冻结层订单方法段。
//!
//! 共享契约转换器（OrderSpec→Order、SubmitAck、CancelReport）在 session/mod.rs；
//! 本文件只留 Binance 专属转换（REST symbol 归一、交易所原词→OrderUpdate），
//! 单测直测；拆桥（Task 0.9）时随方法体搬迁收编。

use crate::ability::execution::Execution;
use crate::ability::execution::SubmitAck;
use crate::ability::types::{AmendOrder, CancelReport, ClientOrderId, OrderRef, OrderSpec, Result};
use crate::error::ExchangeError;
use crate::session::binance::BinanceSession;
use crate::session::{cancel_report_from, capability_closed, order_from_spec, submit_ack_from};
use crate::traits::ExchangeAdapter;
use crate::types::{ExchangeId, OrderStatus, OrderUpdate, Symbol, UserTrade};
use async_trait::async_trait;
use rust_decimal::Decimal;

#[async_trait]
impl Execution for BinanceSession {
    async fn submit_order(&self, spec: OrderSpec) -> Result<SubmitAck> {
        // 契约差异转换收敛在共享纯函数（缺省字段补默认；hedge 标志显式拒绝）。
        let order = order_from_spec(spec, ExchangeId::Binance)?;
        let client_order_id = self.inner.lock().await.send_order(order).await?;
        Ok(submit_ack_from(client_order_id))
    }

    async fn cancel_order(&self, locate: OrderRef) -> Result<CancelReport> {
        let mut guard = self.inner.lock().await;
        // 双键派发：client id 走冻结层本地 client→symbol 映射通道（现货/合约通用）；
        // 纯 venue id 走 USDⓈ-M 原生撤单端点（冻结层限定合约会话可用）。
        let result = match (&locate.venue_order_id, locate.client_order_id) {
            (_, Some(cid)) => guard.cancel_order(cid).await,
            (Some(vid), None) => {
                guard
                    .cancel_exchange_order(&rest_symbol(&locate.symbol), Some(vid), None)
                    .await
            }
            (None, None) => {
                return Err(ExchangeError::OrderRejected {
                    reason: "cancel locate carries neither client nor venue order id".into(),
                });
            }
        };
        // 撤单请求被受理即 ok=true；撤后终态以事件流为准（桥接期 status 恒 None）。
        // 单撤失败原样上抛（错误契约收敛交易所原文），不折叠进回执。
        let report = cancel_report_from(locate, &result);
        result.map(|_| report)
    }

    async fn cancel_batch(&self, _locates: Vec<OrderRef>) -> Result<Vec<CancelReport>> {
        Err(capability_closed("cancel_batch"))
    }

    async fn cancel_all(&self, _symbol: &str) -> Result<u32> {
        Err(capability_closed("cancel_all"))
    }

    async fn amend_order(&self, _amend: AmendOrder) -> Result<SubmitAck> {
        Err(capability_closed("amend_order"))
    }

    async fn fetch_order(&self, _locate: OrderRef) -> Result<OrderUpdate> {
        // stage1 未披露单查（REST 单查对账面 M2 接入）
        Err(capability_closed("fetch_order"))
    }

    async fn open_orders(&self, symbol: Option<&str>) -> Result<Vec<OrderUpdate>> {
        // 冻结层返回交易所原词状态行（ExchangeOrder），转契约 OrderUpdate 走纯函数。
        let rows = self.inner.lock().await.get_open_orders(symbol).await?;
        Ok(rows.iter().map(order_update_from).collect())
    }

    async fn my_trades(
        &self,
        symbol: &str,
        start_time_ms: Option<i64>,
        end_time_ms: Option<i64>,
        limit: u32,
    ) -> Result<Vec<UserTrade>> {
        // since 可直接映射；区间上界冻结层未透出，携带即拒绝（不静默截断窗口）。
        if end_time_ms.is_some() {
            return Err(ExchangeError::ApiError {
                code: -1,
                message: "my_trades end filter not supported by the M0 bridge".into(),
            });
        }
        self.inner
            .lock()
            .await
            .fetch_my_trades(&Symbol::new(symbol), start_time_ms, limit)
            .await
    }

    async fn order_history(
        &self,
        symbol: &str,
        start_time_ms: Option<i64>,
        end_time_ms: Option<i64>,
        limit: u32,
    ) -> Result<Vec<OrderUpdate>> {
        // 冻结层 allOrders 查询不支持时间过滤；历史段能力 M2 补齐。
        if start_time_ms.is_some() || end_time_ms.is_some() {
            return Err(ExchangeError::ApiError {
                code: -1,
                message: "order_history time filters not supported by the M0 bridge".into(),
            });
        }
        let rows = self
            .inner
            .lock()
            .await
            .fetch_order_history(symbol, limit)
            .await?;
        Ok(rows.iter().map(order_update_from).collect())
    }

    fn latest_order_status(&self, _client_order_id: &ClientOrderId) -> Option<OrderStatus> {
        None // 事件流桥接在 Task 0.5 接入
    }
}

/// Binance REST symbol 归一：连写大写。与冻结层私有 binance_rest_symbol 同规则
///（adapters 内 fn 无法引用，拆桥时删除本副本）。
pub(crate) fn rest_symbol(symbol: &Symbol) -> String {
    symbol.to_string().to_uppercase().replace(['/', '-'], "")
}

/// ExchangeOrder（交易所原词状态）→ 契约 OrderUpdate。REST 行不含均价/手续费/
/// 成交号字段：均价以事件流（Task 0.5 桥接）为准，fee 恒 0、trade_id None。
/// 状态串分支对齐冻结层 parse_user_stream_event 的映射口径。
pub(crate) fn order_update_from(row: &crate::types::ExchangeOrder) -> OrderUpdate {
    let filled_qty = row.filled_qty;
    let avg_price = Decimal::ZERO;
    let status = match row.status.as_str() {
        "NEW" => OrderStatus::Acknowledged,
        "PARTIALLY_FILLED" => OrderStatus::PartiallyFilled {
            filled_qty,
            avg_price,
        },
        "FILLED" => OrderStatus::Filled {
            filled_qty,
            avg_price,
        },
        "CANCELED" | "CANCELLED" | "EXPIRED" => OrderStatus::Cancelled { filled_qty },
        "REJECTED" => OrderStatus::Rejected {
            reason: "rejected".into(),
        },
        _ => OrderStatus::Pending, // PENDING_CANCEL 等中间态按未定口径上报
    };
    OrderUpdate {
        order_id: row.order_id.clone(),
        // 非本服务派单的外部 client id（非 UUID）退 nil，由对账路径识别
        client_order_id: crate::types::OrderId(
            uuid::Uuid::parse_str(&row.client_order_id).unwrap_or_else(|_| uuid::Uuid::nil()),
        ),
        status,
        filled_qty,
        avg_price: (avg_price > Decimal::ZERO).then_some(avg_price),
        fee: Decimal::ZERO,
        trade_id: None,
        timestamp: chrono::DateTime::from_timestamp_millis(row.time_ms)
            .unwrap_or_else(chrono::Utc::now),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::OrderId;
    use std::str::FromStr;
    use uuid::Uuid;

    fn exchange_order(status: &str) -> crate::types::ExchangeOrder {
        crate::types::ExchangeOrder {
            symbol: "BTCUSDT".into(),
            order_id: "123".into(),
            client_order_id: "not-a-uuid".into(),
            side: crate::types::Side::Buy,
            order_type: "LIMIT".into(),
            price: Decimal::from_str("50000").unwrap(),
            quantity: Decimal::from_str("0.01").unwrap(),
            filled_qty: Decimal::ZERO,
            status: status.into(),
            position_side: None,
            time_ms: 1_700_000_000_000,
        }
    }

    #[test]
    fn rest_symbol_joins_and_uppercases() {
        assert_eq!(rest_symbol(&Symbol::new("BTC/USDT")), "BTCUSDT");
        assert_eq!(rest_symbol(&Symbol::new("ETH-USDT")), "ETHUSDT");
        assert_eq!(rest_symbol(&Symbol::new("btcusdt")), "BTCUSDT");
    }

    #[test]
    fn order_update_maps_statuses_and_external_client_ids() {
        let ack = order_update_from(&exchange_order("NEW"));
        assert!(matches!(ack.status, OrderStatus::Acknowledged));
        assert_eq!(ack.order_id, "123");
        assert!(ack.avg_price.is_none());
        // 外部派单的 client id 非 UUID → nil，交由对账路径识别
        assert_eq!(ack.client_order_id, OrderId(Uuid::nil()));
        assert_eq!(ack.timestamp.timestamp_millis(), 1_700_000_000_000);

        let filled = order_update_from(&exchange_order("FILLED"));
        assert!(matches!(filled.status, OrderStatus::Filled { .. }));

        let cancelled = order_update_from(&exchange_order("CANCELED"));
        assert!(matches!(cancelled.status, OrderStatus::Cancelled { .. }));

        let pending = order_update_from(&exchange_order("PENDING_CANCEL"));
        assert!(matches!(pending.status, OrderStatus::Pending));
    }
}
