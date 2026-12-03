//! 能力域契约类型：全部交易所中立，禁止品牌命名/品牌字段。
//! 时间统一 i64 毫秒（UTC epoch，见计划 §0.5）。

use crate::types::{
    OrderId, OrderStatus, OrderType, OrderUpdate, Position, Side, Symbol, TimeInForce,
};
// AccountInfo 需对下游可命名（AccountView.info 字段类型），pub use 而非私有导入
pub use crate::types::AccountInfo;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

pub type Result<T> = std::result::Result<T, crate::error::ExchangeError>;

/// 交易所原生订单号（字符串透传，不做数值化假设）
pub type VenueOrderId = String;

/// 客户端订单号：沿用内部 UUID 型 OrderId，提交时上送
pub type ClientOrderId = OrderId;

/// 市场类别（能力披露用）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MarketKind {
    Spot,
    /// USDT 本位（Binance USDⓈ-M 一类）
    LinearPerp,
}

/// 下单意图（提交前的本地事实源；不携带交易所侧回执字段）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderSpec {
    pub client_order_id: ClientOrderId,
    pub symbol: Symbol,
    pub side: Side,
    pub order_type: OrderType,
    pub quantity: Decimal,
    pub price: Option<Decimal>,
    pub time_in_force: Option<TimeInForce>,
    /// 只减仓
    pub reduce_only: bool,
    /// 只做 maker（Binance GTX）
    pub post_only: bool,
    /// 触发价（STOP_MARKET 类触发单必带；serde default 向后兼容旧 JSON）
    #[serde(default)]
    pub stop_price: Option<Decimal>,
    /// 追踪回调率，万分比 0.1~10.0（仅 TRAILING_STOP_MARKET；serde default 向后兼容）
    #[serde(default)]
    pub callback_rate: Option<Decimal>,
    /// 触发价基准（触发类订单语义；serde default 向后兼容）
    #[serde(default)]
    pub working_type: Option<WorkingType>,
}

/// 触发价基准：标记价或最新成交价（交易所中立表达）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkingType {
    MarkPrice,
    ContractPrice,
}

/// 撤单/查单定位：原生号与客户端号至少给一个
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderRef {
    pub symbol: Symbol,
    pub venue_order_id: Option<VenueOrderId>,
    pub client_order_id: Option<ClientOrderId>,
}

impl OrderRef {
    pub fn by_client(symbol: Symbol, id: ClientOrderId) -> Self {
        Self {
            symbol,
            venue_order_id: None,
            client_order_id: Some(id),
        }
    }
    pub fn by_venue(symbol: Symbol, venue_id: VenueOrderId) -> Self {
        Self {
            symbol,
            venue_order_id: Some(venue_id),
            client_order_id: None,
        }
    }
}

/// 改单意图：在**同一笔订单**上修改价格/数量（订单保持原 order/venue id）
///
/// 各平台语义由适配器收口：Binance 期货走 `PUT /fapi/v1/order`（原位改单，
/// 仅 LIMIT，quantity 与 price 必须同时提供）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AmendOrder {
    pub locate: OrderRef,
    pub side: Side,
    pub order_type: OrderType,
    pub quantity: Decimal,
    pub price: Option<Decimal>,
    pub time_in_force: Option<TimeInForce>,
}

/// 批量撤单逐单回执
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CancelReport {
    pub locate: OrderRef,
    pub ok: bool,
    /// ok=false 时的失败原因（交易所 code+message 原文）
    pub error: Option<String>,
    /// ok=true 时尽量带回撤后状态（可能未知）
    pub status: Option<OrderStatus>,
}

/// 持仓增量事件原因（源自交易所推送 reason 字段的中立化）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PositionEventReason {
    Order,
    Funding,
    Transfer,
    Liquidation,
    Other,
}

/// 持仓增量事件（一对一镜像交易所回报，不做本地合成）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PositionUpdate {
    pub symbol: Symbol,
    pub side: Side,
    pub quantity: Decimal,
    pub unrealized_pnl: Decimal,
    pub mark_price: Option<Decimal>,
    pub liquidation_price: Option<Decimal>,
    pub break_even_price: Option<Decimal>,
    pub reason: PositionEventReason,
    pub timestamp_ms: i64,
}

/// 余额增量事件（钱包变动推送）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BalanceUpdate {
    pub asset: String,
    /// 事件后的钱包余额
    pub wallet: Decimal,
    /// 本次变动量（正入负出）
    pub change: Decimal,
    pub timestamp_ms: i64,
}

/// 保证金不足预警
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarginCallAlert {
    pub positions: Vec<Position>,
    pub timestamp_ms: i64,
}

/// 逐品种保证金占用明细（品种级保证金视图，解决"只看全账户"的品种盲区）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SymbolMarginView {
    /// 合约品种
    pub symbol: Symbol,
    /// 该品种名义价值 = |qty × mark_price|（positionRisk 报文同为绝对口径）
    pub notional: Decimal,
    /// 该品种初始保证金（Binance positionRisk initialMargin；未披露为 None）
    pub initial_margin: Option<Decimal>,
    /// 交易所披露的该品种保证金占用比率（0~1）；未披露为 None
    /// （positionRisk 不逐品种回报比率，消费方可自行用 initial_margin/notional 估算）
    pub margin_ratio: Option<Decimal>,
}

/// 账户富集视图：REST 三源合一快照（全账户余额面 + 持仓保证金占用 + 品种明细）。
///
/// `info` 语义与 AccountInfo 完全一致（total_balance 含未实现盈亏）；
/// `symbol_margins` 逐品种保证金占用（合约域来自 positionRisk，现货域为空）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountView {
    /// 全账户信息
    pub info: AccountInfo,
    /// 逐品种保证金占用明细（仅合约域非空）
    pub symbol_margins: Vec<SymbolMarginView>,
}

/// 交易对合约规则（tickSize/stepSize/minNotional 的中立表达）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstrumentRules {
    pub symbol: Symbol,
    pub price_step: Decimal,
    pub qty_step: Decimal,
    pub min_qty: Option<Decimal>,
    pub min_notional: Option<Decimal>,
    pub max_leverage: Option<u32>,
}

/// 统一事件流载荷（event 单出队口的元素）。
/// 只编列 M0~M5 实际会产生的事件；新增变体向后兼容（serde tag 区分）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ExchangeEvent {
    /// 订单生命周期变更（终态/中间态，含交易所侧订单号）
    Order(OrderUpdate),
    /// 持仓增量
    Position(PositionUpdate),
    /// 余额增量
    Balance(BalanceUpdate),
    /// 保证金预警
    MarginCall(MarginCallAlert),
    /// 用户数据流重连完成，推送序重置——订阅方必须立刻做 REST 快照对账
    SessionRebuilt { timestamp_ms: i64 },
    /// 订单簿增量断链（U/u/pu 校验失败），需退回 REST 快照重建
    DepthDepleted { symbol: Symbol, reason: String },
    /// 标记价推流原样载荷（Binance markPriceUpdate：单品种流 `<sym>@markPrice@1s`
    /// 的 payload 为对象、全市场流 !markPrice@arr@1s 为数组——订阅走单品种，
    /// 数组形态仅兜底识别）。r 字段即实时资金费率、T 为下次
    /// 结算时间（ms）——数值解析留给消费方，交易所层不拆不聚合避免二次条目。
    /// FundingRate 信息同源于本事件，不另行拆分推送。
    MarkPrice {
        payload: serde_json::Value,
        timestamp_ms: i64,
    },
    /// 资金费事件（预留变体）：当前无独立 WS 流，与 MarkPrice 同源不产出；
    /// 供未来交易所提供独立 funding 流或消费方按类别分流时使用
    FundingRate {
        payload: serde_json::Value,
        timestamp_ms: i64,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_ref_helpers_set_exactly_one_id() {
        let c = OrderRef::by_client(Symbol::new("BTCUSDT"), OrderId::new());
        assert!(c.client_order_id.is_some() && c.venue_order_id.is_none());
        let v = OrderRef::by_venue(Symbol::new("BTCUSDT"), "123".into());
        assert!(v.venue_order_id.is_some() && v.client_order_id.is_none());
    }

    #[test]
    fn exchange_event_roundtrips_with_tag() {
        let e = ExchangeEvent::SessionRebuilt {
            timestamp_ms: 1_700_000_000_000,
        };
        let s = serde_json::to_string(&e).unwrap();
        assert!(s.contains(r#""type":"session_rebuilt""#));
        let back: ExchangeEvent = serde_json::from_str(&s).unwrap();
        assert!(matches!(
            back,
            ExchangeEvent::SessionRebuilt {
                timestamp_ms: 1_700_000_000_000
            }
        ));
        // M5 变体：serde tag 命名 + payload 原样透传 roundtrip
        let mp = ExchangeEvent::MarkPrice {
            payload: serde_json::json!({ "e": "markPriceUpdate", "s": "BTCUSDT", "r": "0.0001" }),
            timestamp_ms: 1_700_000_000_001,
        };
        let s = serde_json::to_string(&mp).unwrap();
        assert!(s.contains(r#""type":"mark_price""#));
        assert!(s.contains(r#""e":"markPriceUpdate""#));
        let fr = ExchangeEvent::FundingRate {
            payload: serde_json::json!({ "r": "0.0001" }),
            timestamp_ms: 1_700_000_000_002,
        };
        assert!(
            serde_json::to_string(&fr)
                .unwrap()
                .contains(r#""type":"funding_rate""#)
        );
    }

    #[test]
    fn order_spec_serializes_decimal_as_string_friendly() {
        let spec = OrderSpec {
            client_order_id: OrderId::new(),
            symbol: Symbol::new("BTCUSDT"),
            side: Side::Buy,
            order_type: OrderType::Limit,
            quantity: Decimal::from_str_exact("0.01").unwrap(),
            price: Some(Decimal::from_str_exact("50000").unwrap()),
            time_in_force: Some(TimeInForce::Gtc),
            reduce_only: false,
            post_only: false,
            stop_price: None,
            callback_rate: None,
            working_type: None,
        };
        assert!(serde_json::to_string(&spec).is_ok());
    }

    #[test]
    fn order_spec_json_without_trigger_fields_is_backward_compatible() {
        // 旧面 JSON（无触发字段）反序列化必须成立：新字段全 Option + serde default
        let legacy = r#"{
            "client_order_id": "018f0000-0000-7000-8000-000000000000",
            "symbol": "BTCUSDT",
            "side": "buy",
            "order_type": "limit",
            "quantity": "0.01",
            "price": "50000",
            "time_in_force": "gtc",
            "reduce_only": false,
            "post_only": false
        }"#;
        let spec: OrderSpec = serde_json::from_str(legacy).unwrap();
        assert_eq!(spec.order_type, OrderType::Limit);
        assert!(spec.stop_price.is_none());
        assert!(spec.callback_rate.is_none());
        assert!(spec.working_type.is_none());
        // working_type snake_case roundtrip
        let wt = serde_json::to_string(&WorkingType::MarkPrice).unwrap();
        assert_eq!(wt, r#""mark_price""#);
    }
}
