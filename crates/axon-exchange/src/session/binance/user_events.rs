//! Binance 用户数据流 → 统一事件分类器。
//! 输入：listenKey WSS 的 JSON 裸事件；输出：ExchangeEvent。
//! 铁律：ORDER_TRADE_UPDATE 的订单域状态由 OrderLifecycleManager 消费后才发
//! 到 event 口（顺序保证：manager 先改状态，然后 sender.send）。账户域事件
//! （ACCOUNT_UPDATE / MARGIN_CALL）只在订单事件处理完后按到达序发出；
//! 本监督循环单线程顺序处理，上方两条由消息循环的分支顺序保证。

use crate::ability::types::{
    BalanceUpdate, ExchangeEvent, MarginCallAlert, PositionEventReason, PositionUpdate,
};
use crate::types::{OrderUpdate, Side};
use rust_decimal::Decimal;
use serde_json::Value;

/// 事件入口分派（返回 None 表示非账户域事件，行情心跳等直接忽略）
pub(crate) fn classify_user_event(v: &Value) -> Option<UserEvent> {
    match v.get("e")?.as_str()? {
        // 订单回报的解析/归因（Uuid 校验、状态映射）沿用 user.rs 原路径
        "ORDER_TRADE_UPDATE" => Some(UserEvent::Order(super::user::order_update_from_raw(v)?)),
        "ACCOUNT_UPDATE" => {
            let update: BinanceAccountUpdate = match serde_json::from_value(v.clone()) {
                Ok(update) => update,
                Err(err) => {
                    // 账户事件解析失败静默丢会埋坑，至少留一条日志
                    tracing::warn!(error = %err, "Binance user stream: ACCOUNT_UPDATE 解析失败，忽略");
                    return None;
                }
            };
            Some(UserEvent::Account(update))
        }
        "MARGIN_CALL" => Some(UserEvent::MarginCall(v.clone())),
        "listenKeyExpired" => Some(UserEvent::ListenKeyExpired),
        _ => None,
    }
}

pub(crate) enum UserEvent {
    Order(OrderUpdate),
    Account(BinanceAccountUpdate),
    MarginCall(Value),
    ListenKeyExpired,
}

/// ACCOUNT_UPDATE 裸事件（E 顶层，reason m 在 a 内——与官方文档一致）
#[derive(serde::Deserialize)]
pub(crate) struct BinanceAccountUpdate {
    #[serde(rename = "a")]
    pub a: AccountPayload,
    /// 事件时间（毫秒）
    #[serde(rename = "E")]
    pub event_time_ms: i64,
}

#[derive(serde::Deserialize)]
pub(crate) struct AccountPayload {
    /// 账户更新原因（ORDER / FUNDING_FEE / TRANSFER / ...）
    #[serde(rename = "m")]
    pub reason: String,
    #[serde(rename = "B")]
    pub balances: Vec<BinanceBalanceDelta>,
    #[serde(rename = "P")]
    pub positions: Vec<BinancePositionDelta>,
}

#[derive(serde::Deserialize)]
pub(crate) struct BinanceBalanceDelta {
    /// 资产
    #[serde(rename = "a")]
    pub asset: String,
    /// 事件后钱包余额
    #[serde(rename = "wb")]
    pub wallet_balance: String,
    /// 全仓钱包余额（官方 schema 字段，本映射暂不消费，保留以对照文档）
    #[serde(rename = "cw")]
    #[allow(dead_code)]
    pub cross_wallet: String,
    /// 本次变动量（正入负出）
    #[serde(rename = "bc")]
    pub balance_change: String,
}

#[derive(serde::Deserialize)]
pub(crate) struct BinancePositionDelta {
    #[serde(rename = "s")]
    pub symbol: String,
    /// 事件后持仓量（带方向符号）
    #[serde(rename = "pa")]
    pub position_amount: String,
    #[serde(rename = "up")]
    pub unrealized_pnl: String,
    /// 逐仓/全仓标记（官方 schema 字段，本映射暂不消费）
    #[serde(rename = "mt")]
    #[allow(dead_code)]
    pub margin_type: String,
    // ACCOUNT_UPDATE 的 P[] 中 mp 官方标注 ignore，testnet 实测不回填；
    // serde 必填会让整条事件解析失败、账户事件流静默中断，故必须可选
    #[serde(rename = "mp")]
    pub mark_price: Option<String>,
    /// 开仓均价（ACCOUNT_UPDATE 是增量事件，PositionUpdate 不携带入场价，暂不消费）
    #[serde(rename = "ep")]
    #[allow(dead_code)]
    pub entry_price: String,
    /// 官方文档标注 ignore 的字段；不是强平价，禁止映射 liquidation_price
    #[serde(rename = "cr")]
    #[allow(dead_code)]
    pub realized_acc: Option<String>,
    /// 盈亏平衡价（含资金费的开仓均价）
    #[serde(rename = "bep")]
    pub break_even_price: String,
}

/// 载荷 → 统一事件（余额/持仓逐条化）
pub(crate) fn map_account_update(u: &BinanceAccountUpdate) -> Vec<ExchangeEvent> {
    let reason = match u.a.reason.as_str() {
        "ORDER" => PositionEventReason::Order,
        "FUNDING_FEE" => PositionEventReason::Funding,
        "TRANSFER" | "DEPOSIT" | "WITHDRAW" => PositionEventReason::Transfer,
        "LIQUIDATION" | "ISOLATED_MARGIN" => PositionEventReason::Liquidation,
        _ => PositionEventReason::Other,
    };
    let mut events = Vec::new();
    // Decimal 解析失败的条目静默跳过：脏数据不阻塞同批其他条目
    for b in &u.a.balances {
        if let (Ok(wallet), Ok(change)) = (
            b.wallet_balance.parse::<Decimal>(),
            b.balance_change.parse::<Decimal>(),
        ) {
            events.push(ExchangeEvent::Balance(BalanceUpdate {
                asset: b.asset.clone(),
                wallet,
                change,
                timestamp_ms: u.event_time_ms,
            }));
        }
    }
    for p in &u.a.positions {
        if let (Ok(qty), Ok(upl)) = (
            p.position_amount.parse::<Decimal>(),
            p.unrealized_pnl.parse::<Decimal>(),
        ) {
            let side = if qty >= Decimal::ZERO {
                Side::Buy
            } else {
                Side::Sell
            };
            events.push(ExchangeEvent::Position(PositionUpdate {
                symbol: crate::types::Symbol::new(&p.symbol),
                side,
                quantity: qty.abs(),
                unrealized_pnl: upl,
                // mp 缺失/解析失败均置 None，标记价需要时走 /premiumIndex 补齐
                mark_price: p.mark_price.as_deref().and_then(|mp| mp.parse().ok()),
                // ACCOUNT_UPDATE 的 P 数组不携带强平价——需要时走 /positionRisk 查询
                liquidation_price: None,
                break_even_price: p.break_even_price.parse().ok(),
                reason,
                timestamp_ms: u.event_time_ms,
            }));
        }
    }
    events
}

/// MARGIN_CALL 的 p[] 元素（字段名对齐官方 MARGIN_CALL 载荷）
#[derive(serde::Deserialize)]
#[allow(dead_code)] // mt/iw 为官方 schema 完整保留，本映射不消费
struct BinanceMarginCallPosition {
    #[serde(rename = "s")]
    pub symbol: String,
    /// 持仓量（带方向符号）
    #[serde(rename = "pa")]
    pub position_amount: String,
    #[serde(rename = "mt")]
    pub margin_type: String,
    #[serde(rename = "iw")]
    pub isolated_wallet: String,
    #[serde(rename = "mp")]
    pub mark_price: String,
    /// 入场价（预警的锚定价，解析失败整条跳过——对齐 parse_positions_from_json 口径）
    #[serde(rename = "ep")]
    pub entry_price: String,
}

/// MARGIN_CALL → 统一预警事件。字段口径对齐 parse_positions_from_json：
/// 方向由数量符号推断、数量取绝对值、0 量条目跳过；MARGIN_CALL 的 p[]
/// 不带未实现盈亏（up），按 0 上报。
pub(crate) fn map_margin_call(v: &Value) -> Option<ExchangeEvent> {
    let positions: Vec<crate::types::Position> = v
        .get("p")?
        .as_array()?
        .iter()
        .filter_map(|p| {
            let row: BinanceMarginCallPosition = serde_json::from_value(p.clone()).ok()?;
            let qty: Decimal = row.position_amount.parse().ok()?;
            if qty.is_zero() {
                return None;
            }
            let entry: Decimal = row.entry_price.parse().ok()?;
            Some(crate::types::Position {
                symbol: crate::types::Symbol::new(&row.symbol),
                side: if qty >= Decimal::ZERO {
                    Side::Buy
                } else {
                    Side::Sell
                },
                quantity: qty.abs(),
                avg_entry_price: entry,
                // MARGIN_CALL 载荷不携带未实现盈亏，按 0 上报（富化字段同样缺失）
                unrealized_pnl: Decimal::ZERO,
                leverage: None,
                mark_price: row.mark_price.parse().ok(),
                liquidation_price: None,
                break_even_price: None,
                initial_margin: None,
            })
        })
        .collect();
    Some(ExchangeEvent::MarginCall(MarginCallAlert {
        positions,
        // E 缺失落当前时间，保证预警时间戳不为 0（对齐 user.rs 订单路径口径）
        timestamp_ms: v
            .get("E")
            .and_then(|e| e.as_i64())
            .unwrap_or_else(crate::types::now_ms),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn account_update_maps_balances_and_positions() {
        let raw = json!({
            "e":"ACCOUNT_UPDATE","E":1760000000000_i64,"T":0,"a":{
                "m":"FUNDING_FEE",
                "B":[{"a":"USDT","wb":"100.5","cw":"100.5","bc":"-0.1"}],
                "P":[{"s":"BTCUSDT","pa":"0.100","up":"12.3","mt":"cross",
                      "iw":"0","mp":"60000","ep":"58000","cr":"47000",
                      "bep":"58000"}]
            }
        });
        let ev = classify_user_event(&raw).unwrap();
        let UserEvent::Account(u) = ev else { panic!() };
        let mapped = map_account_update(&u);
        assert_eq!(mapped.len(), 2);
        assert!(matches!(&mapped[0], ExchangeEvent::Balance(b)
            if b.asset=="USDT" && b.change == Decimal::from_str_exact("-0.1").unwrap()));
        assert!(matches!(&mapped[1], ExchangeEvent::Position(p)
            if p.reason == PositionEventReason::Funding
               && p.quantity == Decimal::from_str_exact("0.1").unwrap()));
    }

    #[test]
    fn listen_key_expired_maps_to_session_rebuilt_signal() {
        let ev = classify_user_event(&json!({"e":"listenKeyExpired"})).unwrap();
        assert!(matches!(ev, UserEvent::ListenKeyExpired));
    }

    #[test]
    fn unknown_event_is_none() {
        assert!(classify_user_event(&json!({"e":"TRADE_LITE"})).is_none());
    }
}
