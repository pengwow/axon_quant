//! Binance 执行域：直调会话执行方法（Task 0.9 拆桥后）。
//!
//! 共享契约转换器（OrderSpec→Order、SubmitAck、CancelReport）在 session/mod.rs；
//! 本文件只留 Binance 专属转换（交易所原词→OrderUpdate），单测直测。

use crate::ability::execution::Execution;
use crate::ability::execution::SubmitAck;
use crate::ability::types::{AmendOrder, CancelReport, ClientOrderId, OrderRef, OrderSpec, Result};
use crate::error::ExchangeError;
use crate::session::binance::{BinanceSession, binance_rest_symbol};
use crate::session::{cancel_report_from, capability_closed, order_from_spec, submit_ack_from};
use crate::types::{OrderStatus, OrderUpdate, Symbol, UserTrade};
use async_trait::async_trait;
use rust_decimal::Decimal;

#[async_trait]
impl Execution for BinanceSession {
    async fn submit_order(&self, spec: OrderSpec) -> Result<SubmitAck> {
        // 契约差异转换收敛在共享纯函数（缺省字段补默认；hedge 标志显式拒绝）。
        let order = order_from_spec(spec)?;
        let client_order_id = self.send_order(order).await?;
        Ok(submit_ack_from(client_order_id))
    }

    async fn cancel_order(&self, locate: OrderRef) -> Result<CancelReport> {
        // 双键派发：client id 走会话本地 client→symbol 映射通道（现货/合约通用）；
        // 纯 venue id 走 USDⓈ-M 原生撤单端点（会话限定合约可用）。
        let result = match (&locate.venue_order_id, locate.client_order_id) {
            (_, Some(cid)) => self.cancel_order(cid).await,
            (Some(vid), None) => {
                self.cancel_exchange_order(&binance_rest_symbol(&locate.symbol), Some(vid), None)
                    .await
            }
            (None, None) => {
                return Err(ExchangeError::OrderRejected {
                    reason: "cancel locate carries neither client nor venue order id".into(),
                });
            }
        };
        // 撤单请求被受理即 ok=true；撤后终态以事件流为准（M0 阶段 status 恒 None）。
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
        // 会话返回交易所原词状态行（ExchangeOrder），转契约 OrderUpdate 走纯函数。
        let rows = self.get_open_orders(symbol).await?;
        Ok(rows.iter().map(order_update_from).collect())
    }

    async fn my_trades(
        &self,
        symbol: &str,
        start_time_ms: Option<i64>,
        end_time_ms: Option<i64>,
        limit: u32,
    ) -> Result<Vec<UserTrade>> {
        // since 可直接映射；区间上界会话未透出，携带即拒绝（不静默截断窗口）。
        if end_time_ms.is_some() {
            return Err(ExchangeError::ApiError {
                code: -1,
                message: "my_trades end filter not supported in M0".into(),
            });
        }
        self.fetch_my_trades(&Symbol::new(symbol), start_time_ms, limit)
            .await
    }

    async fn order_history(
        &self,
        symbol: &str,
        start_time_ms: Option<i64>,
        end_time_ms: Option<i64>,
        limit: u32,
    ) -> Result<Vec<OrderUpdate>> {
        // allOrders 查询不支持时间过滤；历史段能力 M2 补齐。
        if start_time_ms.is_some() || end_time_ms.is_some() {
            return Err(ExchangeError::ApiError {
                code: -1,
                message: "order_history time filters not supported in M0".into(),
            });
        }
        let rows = self.fetch_order_history(symbol, limit).await?;
        Ok(rows.iter().map(order_update_from).collect())
    }

    fn latest_order_status(&self, _client_order_id: &ClientOrderId) -> Option<OrderStatus> {
        None // 事件流桥接在 Task 0.5 接入
    }
}

/// ExchangeOrder（交易所原词状态）→ 契约 OrderUpdate。REST 行不含均价/手续费/
/// 成交号字段：均价以事件流（Task 0.5 桥接）为准，fee 恒 0、trade_id None。
/// 状态串分支对齐 user.rs parse_user_stream_event 的映射口径。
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
        // 中立化后时间一律毫秒（types.rs 契约；py 面在场外转回展示形态）
        timestamp_ms: row.time_ms,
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
        // 归一规则收敛到 session/binance 共享 binance_rest_symbol（拆桥前为
        // domain 内私有副本 rest_symbol），这里守卫其对外契约不回归。
        assert_eq!(binance_rest_symbol(&Symbol::new("BTC/USDT")), "BTCUSDT");
        assert_eq!(binance_rest_symbol(&Symbol::new("ETH-USDT")), "ETHUSDT");
        assert_eq!(binance_rest_symbol(&Symbol::new("btcusdt")), "BTCUSDT");
    }

    #[test]
    fn order_update_maps_statuses_and_external_client_ids() {
        let ack = order_update_from(&exchange_order("NEW"));
        assert!(matches!(ack.status, OrderStatus::Acknowledged));
        assert_eq!(ack.order_id, "123");
        assert!(ack.avg_price.is_none());
        // 外部派单的 client id 非 UUID → nil，交由对账路径识别
        assert_eq!(ack.client_order_id, OrderId(Uuid::nil()));
        assert_eq!(ack.timestamp_ms, 1_700_000_000_000);

        let filled = order_update_from(&exchange_order("FILLED"));
        assert!(matches!(filled.status, OrderStatus::Filled { .. }));

        let cancelled = order_update_from(&exchange_order("CANCELED"));
        assert!(matches!(cancelled.status, OrderStatus::Cancelled { .. }));

        let pending = order_update_from(&exchange_order("PENDING_CANCEL"));
        assert!(matches!(pending.status, OrderStatus::Pending));
    }
}
