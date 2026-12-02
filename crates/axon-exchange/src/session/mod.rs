//! 会话装配层：品牌 Session + Provider 注册项 + 会话间共享的契约转换器。
//!
//! 新交易所接入规范：adapters/ 里写裸实现 → 本目录按交易所装配四域能力 trait →
//! ability/provider.rs 的 provider_for 补一行 match arm → PyO3 python/<名>.rs 出绑定。
//! 全局禁止：在 adapters/ 与 session/<交易所>/ 之外出现品牌词私人类型（审计见 Task 0.8）。

pub mod binance;
pub mod okx;

pub use binance::BinanceProvider;
pub use okx::OkxProvider;

use axon_core::Bar;
use rust_decimal::Decimal;
use rust_decimal::prelude::FromPrimitive;
use std::collections::HashMap;

use crate::ability::execution::SubmitAck;
use crate::ability::types::{CancelReport, ClientOrderId, OrderRef, OrderSpec, Result};
use crate::error::ExchangeError;
use crate::types::{ExchangeId, Kline, Order, Symbol, TimeInForce};

/// 能力集关闭时动作的统一拒答形态。
///
/// 消费方契约要求先查 CapabilitySet 再调用；这里兜底防误用。错误形态复用
/// ApiError（code=-1 表示本地拒绝、非交易所原文），不新增 error.rs 枚举变体。
pub(crate) fn capability_closed(operation: &str) -> ExchangeError {
    ExchangeError::ApiError {
        code: -1,
        message: format!(
            "{operation} not disclosed by session capabilities(); check CapabilitySet before call"
        ),
    }
}

/// 冻结层 fetch_ohlcv 返回内核 Bar（f64 刻度、无收盘标志）；Bars → 契约 Kline 的统一装配转换。
///
/// REST K 线序列最后一根可能未收盘（交易所行为），冻结层面不携带该信息；桥接期统一按
/// 已收盘标记（与现状一致：预热消费方本就不区分，收口在拆桥时处理）。价格/数量经
/// f64 → Decimal 就近转换，仅用于行情读面，不回写执行域。
pub(crate) fn klines_from_bars(symbol: &Symbol, interval: &str, bars: Vec<Bar>) -> Vec<Kline> {
    bars.into_iter()
        .map(|bar| Kline {
            symbol: symbol.clone(),
            interval: interval.to_string(),
            // 内核 Bar 时间为纳秒；K 线来源本身是毫秒精度，截到毫秒不丢信息
            timestamp: chrono::DateTime::from_timestamp_millis(bar.timestamp.nanos / 1_000_000)
                .unwrap_or_else(chrono::Utc::now),
            open: Decimal::from_f64(bar.open.as_f64()).unwrap_or_default(),
            high: Decimal::from_f64(bar.high.as_f64()).unwrap_or_default(),
            low: Decimal::from_f64(bar.low.as_f64()).unwrap_or_default(),
            close: Decimal::from_f64(bar.close.as_f64()).unwrap_or_default(),
            volume: Decimal::from_f64(bar.volume.as_f64()).unwrap_or_default(),
            is_closed: true,
        })
        .collect()
}

/// OrderSpec → 冻结层 Order：缺省字段补默认值（TIF 缺省 Gtc）。
///
/// reduce_only / post_only 冻结层参数构造器均不透传（静默丢弃会改变成交语义，
/// 各交易所同此约束——拆桥重写参数层前先显式拒绝）。meta 由冻结层自行存活
/// （client id 回填映射），桥接期不预置。
///
/// ponytail: 该函数是对完全受限面的守门检查（hedge 标志）+ 默认值填充，不裁剪校验——
/// 拆桥归位发货路径后由真实下单校验收编。
pub(crate) fn order_from_spec(spec: OrderSpec, exchange: ExchangeId) -> Result<Order> {
    if spec.reduce_only || spec.post_only {
        return Err(ExchangeError::ApiError {
            code: -1,
            message: "reduce_only/post_only unsupported in the M0 bridge (frozen send-side)".into(),
        });
    }
    Ok(Order {
        client_order_id: spec.client_order_id,
        symbol: spec.symbol,
        side: spec.side,
        order_type: spec.order_type,
        price: spec.price,
        quantity: spec.quantity,
        time_in_force: spec.time_in_force.unwrap_or(TimeInForce::Gtc),
        exchange,
        meta: HashMap::new(),
    })
}

/// 下单回执 → SubmitAck：冻结层 send_order 仅回传 client id（venue 号只进日志），
/// 桥接期 venue_order_id 恒 None，落库口径与旧行为一致。
pub(crate) fn submit_ack_from(client_order_id: ClientOrderId) -> SubmitAck {
    SubmitAck {
        client_order_id,
        venue_order_id: None,
        timestamp_ms: chrono::Utc::now().timestamp_millis(),
    }
}

/// 撤单结果 → 精确撤单回执：ok 标志只反映"请求是否被受理"；撤后订单终态以
/// 事件流为准（桥接期 status 恒 None）。单撤失败路径由调用方原样上抛
/// ExchangeError（错误契约收敛交易所原文）；ok=false 形态供批撤能力开放时
/// 折叠为逐单回执复用。
pub(crate) fn cancel_report_from(locate: OrderRef, result: &Result<()>) -> CancelReport {
    CancelReport {
        locate,
        ok: result.is_ok(),
        error: result.as_ref().err().map(|e| e.to_string()),
        status: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{OrderId, OrderType, Side};
    use rust_decimal::Decimal;
    use std::str::FromStr;
    use uuid::Uuid;

    fn spec() -> OrderSpec {
        OrderSpec {
            client_order_id: OrderId(Uuid::new_v4()),
            symbol: Symbol::new("BTC/USDT"),
            side: Side::Buy,
            order_type: OrderType::Limit,
            quantity: Decimal::from_str("0.01").unwrap(),
            price: Some(Decimal::from_str("50000").unwrap()),
            time_in_force: None,
            reduce_only: false,
            post_only: false,
        }
    }

    #[test]
    fn kline_bars_map_values_and_closed_flag() {
        let symbol = Symbol::new("BTCUSDT");
        let bars = vec![
            Bar {
                timestamp: axon_core::Timestamp {
                    nanos: 1_700_000_000_000_000_000,
                },
                open: axon_core::Price::from_f64(100.0),
                high: axon_core::Price::from_f64(110.0),
                low: axon_core::Price::from_f64(95.0),
                close: axon_core::Price::from_f64(105.0),
                volume: axon_core::Quantity::from_f64(12.5),
            },
            Bar {
                timestamp: axon_core::Timestamp {
                    nanos: 1_700_000_060_000_000_000,
                },
                open: axon_core::Price::from_f64(105.0),
                high: axon_core::Price::from_f64(106.0),
                low: axon_core::Price::from_f64(104.0),
                close: axon_core::Price::from_f64(105.5),
                volume: axon_core::Quantity::from_f64(3.25),
            },
        ];
        let klines = klines_from_bars(&symbol, "1m", bars);
        assert_eq!(klines.len(), 2);
        assert_eq!(klines[0].symbol, symbol);
        assert_eq!(klines[0].interval, "1m");
        assert!(klines.iter().all(|k| k.is_closed));
        assert_eq!(klines[0].open, Decimal::from(100));
        assert_eq!(klines[1].volume, Decimal::new(325, 2));
        assert_eq!(klines[0].timestamp.timestamp_millis(), 1_700_000_000_000);
    }

    #[test]
    fn order_spec_defaults_fill_tif_and_exchange() {
        let order = order_from_spec(spec(), ExchangeId::Binance).unwrap();
        assert_eq!(order.time_in_force, TimeInForce::Gtc);
        assert_eq!(order.exchange, ExchangeId::Binance);
        assert_eq!(order.symbol, Symbol::new("BTC/USDT"));
        assert!(order.meta.is_empty());
        assert_eq!(order.price, spec().price);
    }

    #[test]
    fn order_spec_hedge_flags_are_rejected_not_silently_dropped() {
        let mut s = spec();
        s.reduce_only = true;
        assert!(order_from_spec(s, ExchangeId::Binance).is_err());
        let mut s = spec();
        s.post_only = true;
        assert!(order_from_spec(s, ExchangeId::Binance).is_err());
    }

    #[test]
    fn submit_ack_carries_client_id_only() {
        let cid = OrderId(Uuid::new_v4());
        let ack = submit_ack_from(cid);
        assert_eq!(ack.client_order_id, cid);
        assert!(ack.venue_order_id.is_none());
        assert!(ack.timestamp_ms > 0);
    }

    #[test]
    fn cancel_report_mirrors_result_shape() {
        let locate = OrderRef {
            symbol: Symbol::new("BTCUSDT"),
            venue_order_id: None,
            client_order_id: Some(OrderId(Uuid::new_v4())),
        };
        let ok_report = cancel_report_from(locate.clone(), &Ok(()));
        assert!(ok_report.ok && ok_report.error.is_none() && ok_report.status.is_none());
        let err = ExchangeError::ApiError {
            code: -2011,
            message: "Unknown order sent.".into(),
        };
        let err_report = cancel_report_from(locate, &Err(err));
        assert!(!err_report.ok);
        assert!(err_report.error.is_some());
    }
}
