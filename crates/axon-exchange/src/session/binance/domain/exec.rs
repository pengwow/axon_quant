//! Binance 执行域：直调会话执行方法（Task 0.9 拆桥后）。
//!
//! 共享契约转换器（OrderSpec→Order、SubmitAck、CancelReport）在 session/mod.rs；
//! 本文件只留 Binance 专属转换（交易所原词→OrderUpdate），单测直测。

use crate::ability::execution::Execution;
use crate::ability::execution::SubmitAck;
use crate::ability::types::{AmendOrder, CancelReport, ClientOrderId, OrderRef, OrderSpec, Result};
use crate::error::ExchangeError;
use crate::session::binance::exec::TriggerParams;
use crate::session::binance::{
    BinanceSession, binance_rest_symbol, exec::amend_to_binance_params, exec::order_path,
    exec::quantize_to_step, require_futures,
};
use crate::session::{cancel_report_from, order_from_spec, submit_ack_from};
use crate::types::{OrderId, OrderStatus, OrderUpdate, Symbol, UserTrade};
use async_trait::async_trait;
use rust_decimal::Decimal;

#[async_trait]
impl Execution for BinanceSession {
    async fn submit_order(&self, spec: OrderSpec) -> Result<SubmitAck> {
        // 契约差异转换收敛在共享纯函数（缺省字段补默认；hedge 标志显式拒绝）。
        // 触发类参数（stopPrice/callbackRate/workingType）在 spec→Order 转换前
        // 摘出：Order 桥接形态不携带这些字段，随 send_order 直达参数构造层。
        let trigger = TriggerParams::from_spec(&spec);
        let order = order_from_spec(spec)?;
        let client_order_id = self.send_order(order, trigger).await?;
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

    async fn cancel_batch(&self, locates: Vec<OrderRef>) -> Result<Vec<CancelReport>> {
        // 逐单回执与分片逻辑收敛在固有层 cancel_batch_orders（单测可直测）
        self.cancel_batch_orders(&locates).await
    }

    async fn cancel_all(&self, symbol: &str) -> Result<u32> {
        // 计数来源：撤前 openOrders 行数；DELETE /fapi/v1/allOpenOrders
        self.cancel_all_open_orders(symbol).await
    }

    async fn amend_order(&self, amend: AmendOrder) -> Result<SubmitAck> {
        if !*self.connected.lock().await {
            return Err(ExchangeError::ConnectionFailed("not connected".into()));
        }
        // 改单仅 USDⓈ-M 合约端点支持（PUT /fapi/v1/order；现货 /api/v3 无此端点），
        // 本地拒绝省一次注定 404 的签名往返。
        require_futures(self.is_futures(), "amend_order")?;
        // 双键定位（同 cancel_order 口径）：缺省本地拒绝，不裸发
        if amend.locate.client_order_id.is_none() && amend.locate.venue_order_id.is_none() {
            return Err(ExchangeError::OrderRejected {
                reason: "amend locate carries neither client nor venue order id".into(),
            });
        }
        // 官方 Modify Order 要求 quantity 与 price 必须同时提供（缺一 -1106）；
        // price 缺省在本地拒绝，不发注定失败的请求。
        if amend.price.is_none() {
            return Err(ExchangeError::OrderRejected {
                reason: "futures amend requires price (both quantity and price must be sent)"
                    .into(),
            });
        }
        // 数量沿用 send 路径的 LOT_SIZE 量化防线：长尾数量直发必被 -1111 拒，
        // 拉不到 stepSize 时本地拒绝（见 send_order 内注释）
        let symbol_key = binance_rest_symbol(&amend.locate.symbol);
        let quantity = match self.lot_step_for(&symbol_key).await {
            Some(step) => quantize_to_step(amend.quantity, step).ok_or_else(|| {
                ExchangeError::OrderRejected {
                    reason: format!(
                        "{symbol_key} quantity {} floor to stepSize {step} is zero (insufficient notional)",
                        amend.quantity
                    ),
                }
            })?,
            None => {
                return Err(ExchangeError::OrderRejected {
                    reason: format!(
                        "{symbol_key} LOT_SIZE stepSize unavailable (exchangeInfo fetch failed or symbol unknown), \
                         amend NOT sent to venue"
                    ),
                });
            }
        };
        // 原位改单：订单保持同一 orderId / clientOrderId（官方语义，改后重新
        // 入撮合队列），lifecycle 侧是一次「同单属性更新」，不是 cancel+submit。
        let params = amend_to_binance_params(&amend, quantity);
        let resp = self
            .rest_put(order_path(self.is_futures()), &params)
            .await?;
        let venue_order_id = resp["orderId"].as_i64().map(|v| v.to_string());
        // 原位改单不换标识：优先沿用原定位 cid；仅当按 venue id 定位时才从
        // 回执 clientOrderId 还原（Modify Order 响应模型带该字段），两者恒等。
        let client_order_id = match amend.locate.client_order_id {
            Some(cid) => cid,
            None => {
                let raw = resp["clientOrderId"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ExchangeError::ParseError(
                            "amend response missing clientOrderId (locate by venue id)".into(),
                        )
                    })?;
                let uuid = uuid::Uuid::parse_str(raw).map_err(|e| {
                    ExchangeError::ParseError(format!(
                        "amend response clientOrderId {raw:?} is not a uuid: {e}"
                    ))
                })?;
                OrderId(uuid)
            }
        };

        // 簿记：symbol 映射仍挂在同一个 cid 上（原位语义不换键）；按 venue id
        // 定位的改单把回执 cid 补进映射，后续 WS 回报即可按 cid 关联。
        {
            let mut symbols = self.order_symbols.lock().await;
            symbols.insert(client_order_id.to_string(), symbol_key.to_string());
        }
        tracing::info!(
            "Order amended in place: cid={}, exchange_id={:?}, symbol={}, qty={}, price={:?}",
            client_order_id,
            venue_order_id,
            symbol_key,
            quantity,
            amend.price
        );
        Ok(SubmitAck {
            client_order_id,
            venue_order_id,
            timestamp_ms: crate::types::now_ms(),
        })
    }

    async fn fetch_order(&self, locate: OrderRef) -> Result<OrderUpdate> {
        // 状态行解析复用 parse_binance_order + order_update_from（固有层收口）
        self.fetch_order_detail(&locate).await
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
/// 状态串分支对齐 user.rs order_update_from_raw 的映射口径。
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
