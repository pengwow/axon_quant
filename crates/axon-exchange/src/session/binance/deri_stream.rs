//! 衍生数据推流（M5）：标记价/资金费消息的识别分流。
//!
//! Binance 合约域没有独立 funding WS 流——markPriceUpdate 事件（单品种
//! `<symbol>@markPrice@1s` 或全市场 `!markPrice@arr@1s`）的 `r`/`T` 字段就是
//! 实时资金费率与下次结算时间。设计决策：
//! - 订阅走**单品种流**（build_streams 按受管品种逐个拼 `{sym}@markPrice@1s`）。
//!   2026-12-02 testnet 实测：全市场数组流每批 42 条长期不含 BTCUSDT，品种
//!   定向订阅才可靠；受管品种个位数，每品种 1 条/秒流量可忽略；
//! - 推送消息**原样透传**为 [`ExchangeEvent::MarkPrice`]（数值解析留给消费方），
//!   不在交易所层拆分/聚合/换算，避免二次条目（数组形态仍兼容识别，兜住重连
//!   hello 及未来切回全市场流的消息形态）；
//! - 同一条消息不产出 FundingRate 事件（信息已含在 payload 内），该变体仅预留；
//! - 复用行情 WS 的同一条连接（订阅名追加），不另开监督任务——
//!   与 market.rs 的「一条连接多路流」装配一致。

use crate::ability::types::ExchangeEvent;
use crate::types::now_ms;

/// 尝试把一条 WS 文本识别为衍生数据推流事件。
///
/// 识别规则：
/// - 顶层 JSON 数组（非空且首项为含 `e` 字段的对象）视为全市场 markPrice 批量
///   推送，payload 原样透传；
/// - 顶层对象且 `e == "markPriceUpdate"` 视为单品种推送，同样原样透传。
///
/// 未命中返回 None，调用方回落到普通行情解析（不吞其他消息）。
pub(crate) fn parse_deri_event(text: &str) -> Option<ExchangeEvent> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let is_mark_price = match &value {
        serde_json::Value::Array(items) => items.first().and_then(|v| v.get("e")).is_some(),
        obj => obj.get("e").and_then(|e| e.as_str()) == Some("markPriceUpdate"),
    };
    if !is_mark_price {
        return None;
    }
    Some(ExchangeEvent::MarkPrice {
        payload: value,
        timestamp_ms: now_ms(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_market_array_maps_to_mark_price_event() {
        // 全市场流实测形态：顶层 JSON 数组，每项一个 markPriceUpdate 条目
        let text = r#"[{"e":"markPriceUpdate","E":1562305380000,"s":"BTCUSDT","p":"11794.15","r":"0.00038167","T":1562306400000},{"e":"markPriceUpdate","E":1562305380000,"s":"ETHUSDT","p":"320.1","r":"0.0001","T":1562306400000}]"#;
        let event = parse_deri_event(text).expect("数组应识别为 MarkPrice 事件");
        match event {
            ExchangeEvent::MarkPrice {
                payload,
                timestamp_ms,
            } => {
                // 原样透传：数组形态保持，元素值不被转换
                assert_eq!(payload.as_array().unwrap().len(), 2);
                assert_eq!(payload[0]["s"], "BTCUSDT");
                assert_eq!(payload[1]["r"], "0.0001");
                assert!(timestamp_ms > 0);
            }
            other => panic!("应为 MarkPrice 事件，实际: {other:?}"),
        }
    }

    #[test]
    fn single_symbol_object_maps_to_mark_price_event() {
        let text = r#"{"e":"markPriceUpdate","E":1562305380000,"s":"BTCUSDT","p":"11794.15","i":"11784.6","r":"0.00038167","T":1562306400000}"#;
        let event = parse_deri_event(text).expect("单品种推送应识别为 MarkPrice 事件");
        match event {
            ExchangeEvent::MarkPrice { payload, .. } => {
                assert_eq!(payload["e"], "markPriceUpdate");
                assert_eq!(payload["r"], "0.00038167");
            }
            other => panic!("应为 MarkPrice 事件，实际: {other:?}"),
        }
    }

    #[test]
    fn non_deri_messages_fall_through() {
        // 普通 kline 报文 / 订阅确认 / 响应错误都不被 deri 分流吞掉
        assert!(parse_deri_event(r#"{"e":"kline","s":"BTCUSDT"}"#).is_none());
        assert!(parse_deri_event(r#"{"result":null,"id":1}"#).is_none());
        assert!(parse_deri_event(r#"{"error":{"code":1}}"#).is_none());
        // 空数组与首项无 e 字段的数组不命中（防止误吞未知数组型消息）
        assert!(parse_deri_event("[]").is_none());
        assert!(parse_deri_event(r#"[{"foo":1}]"#).is_none());
        assert!(parse_deri_event("not json").is_none());
    }
}
