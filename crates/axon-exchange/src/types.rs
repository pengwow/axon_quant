use std::collections::HashMap;
use std::fmt;
use std::time::Duration;

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExchangeId {
    Binance,
    Okx,
}

impl fmt::Display for ExchangeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExchangeId::Binance => write!(f, "binance"),
            ExchangeId::Okx => write!(f, "okx"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Symbol(pub String);

impl Symbol {
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }
}

impl fmt::Display for Symbol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OrderId(pub Uuid);

impl OrderId {
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }
}

impl Default for OrderId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for OrderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Buy,
    Sell,
}

/// 方向转换：core（canonical，serde "Buy"/"Sell"）→ 执行侧 wire。
///
/// 保留独立定义的原因：交易所 REST/WS 的 wire 契约是小写 "buy"/"sell"
///（`rename_all = "lowercase"`），与 core 的 serde 值不同，不能直接
/// re-export；From 互转防止边界处漏译。
impl From<axon_core::Side> for Side {
    fn from(s: axon_core::Side) -> Self {
        match s {
            axon_core::Side::Buy => Side::Buy,
            axon_core::Side::Sell => Side::Sell,
        }
    }
}

impl From<Side> for axon_core::Side {
    fn from(s: Side) -> Self {
        match s {
            Side::Buy => axon_core::Side::Buy,
            Side::Sell => axon_core::Side::Sell,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderType {
    Limit,
    Market,
    StopLoss,
    StopLimit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeInForce {
    Gtc,
    Ioc,
    Fok,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Order {
    pub client_order_id: OrderId,
    pub symbol: Symbol,
    pub side: Side,
    pub order_type: OrderType,
    pub price: Option<Decimal>,
    pub quantity: Decimal,
    pub time_in_force: TimeInForce,
    pub exchange: ExchangeId,
    pub meta: HashMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderStatus {
    Pending,
    Sent,
    Acknowledged,
    PartiallyFilled {
        filled_qty: Decimal,
        avg_price: Decimal,
    },
    Filled {
        filled_qty: Decimal,
        avg_price: Decimal,
    },
    Cancelled {
        filled_qty: Decimal,
    },
    Rejected {
        reason: String,
    },
}

impl OrderStatus {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            OrderStatus::Filled { .. }
                | OrderStatus::Cancelled { .. }
                | OrderStatus::Rejected { .. }
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ticker {
    pub symbol: Symbol,
    pub bid: Decimal,
    pub ask: Decimal,
    pub last: Decimal,
    pub volume_24h: Decimal,
    pub timestamp: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Kline {
    pub symbol: Symbol,
    pub interval: String,
    pub open: Decimal,
    pub high: Decimal,
    pub low: Decimal,
    pub close: Decimal,
    pub volume: Decimal,
    pub timestamp: DateTime<Utc>,
    pub is_closed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Trade {
    pub symbol: Symbol,
    pub price: Decimal,
    pub quantity: Decimal,
    pub side: Side,
    pub timestamp: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DepthSnapshot {
    pub symbol: Symbol,
    pub bids: Vec<(Decimal, Decimal)>,
    pub asks: Vec<(Decimal, Decimal)>,
    pub timestamp: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderUpdate {
    pub order_id: String,
    pub client_order_id: OrderId,
    pub status: OrderStatus,
    pub filled_qty: Decimal,
    pub avg_price: Option<Decimal>,
    /// 本次成交手续费（计价币、正数；回报里没有该字段时为 `0`）
    ///
    /// 合约 `ORDER_TRADE_UPDATE` 的 `n` 就是本笔增量成交的手续费，可据此做钱包
    /// 口径的现金对账。
    #[serde(default)]
    pub fee: Decimal,
    /// 交易所原生成交编号（已归一，如 `binfut:BTCUSDT:373270969`）
    ///
    /// 归一格式同时是 REST `fetch_my_trades` 侧的 `UserTrade.trade_id` 格式，
    /// 两侧产出同一字符串才能做成交集合对账。回报不带成交号的交易所为
    /// `None`，由 exchange gateway 按旧格式（订单号:纳秒:增量）合成。
    #[serde(default)]
    pub trade_id: Option<String>,
    pub timestamp: DateTime<Utc>,
}

/// 交易所成交明细（`fetch_my_trades` 返回，REST 独立数据源）
///
/// `trade_id` 与 user data stream 回报里 `OrderUpdate.trade_id` 的归一格式
/// 完全一致：同一笔成交在 WS 与 REST 两侧得到相同的 id，可直接做集合差集。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserTrade {
    pub trade_id: String,
    pub symbol: String,
    /// 交易所内部订单号（数值型备查，如 Binance 合约 `orderId`）
    pub order_id: String,
    pub side: Side,
    pub price: Decimal,
    /// 本笔成交量：REST 逐笔返回，本身就是增量，无需差分
    pub qty: Decimal,
    pub quote_qty: Decimal,
    pub commission: Decimal,
    pub commission_asset: String,
    pub realized_pnl: Decimal,
    /// 下单方 client order id（Binance newClientOrderId）；回报缺失时为空串
    #[serde(default)]
    pub client_order_id: String,
    /// 持仓方向（Binance positionSide：BOTH/LONG/SHORT）；缺失为 None
    #[serde(default)]
    pub position_side: Option<String>,
    /// 原生订单类型（Binance orderType：MARKET/LIMIT/...）；缺失为 None
    #[serde(default)]
    pub order_type: Option<String>,
    /// 成交时间（毫秒时间戳）
    pub time_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "data")]
pub enum WsMessage {
    Ticker(Ticker),
    Kline(Kline),
    Trade(Trade),
    Depth(DepthSnapshot),
    OrderUpdate(OrderUpdate),
    Ping,
    Pong,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ExchangeConfig {
    pub exchange_id: ExchangeId,
    pub api_key: String,
    pub api_secret: String,
    pub passphrase: Option<String>,
    pub testnet: bool,
    pub rest_base_url: String,
    pub ws_url: String,
    pub rate_limit: RateLimitConfig,
    pub reconnect: ReconnectConfig,
    /// 代理地址，None 时使用系统环境变量（https_proxy / http_proxy）
    #[serde(default)]
    pub proxy: Option<String>,
    /// 持仓查询 REST 端点。
    /// - Binance 合约：`/fapi/v2/positionRisk`（默认）
    /// - OKX：`/api/v5/account/positions`
    /// - Binance 现货（不支持期货时）：留空则回退为空 Vec
    #[serde(default = "default_position_endpoint")]
    pub position_endpoint: String,
    /// 合约 REST API 基础 URL（Binance USDⓈ-M 专用）。
    /// - 默认：`https://fapi.binance.com`（生产）或 `https://testnet.binancefuture.com`（测试网，根据 `testnet` 推断）
    /// - OKX 忽略此字段（OKX 合约与现货共享 `rest_base_url`）
    #[serde(default)]
    pub fapi_base_url: Option<String>,
    /// 现货 REST API 基础 URL（Binance 专用）。
    /// - None → `https://api.binance.com`（生产）或 `https://testnet.binance.vision`（测试网，根据 `testnet` 推断）
    /// - OKX 忽略此字段（OKX 现货与合约共享 `rest_base_url`）
    #[serde(default)]
    pub spot_base_url: Option<String>,
}

impl ExchangeConfig {
    /// 现货 REST 基址解析：显式配置 > rest_base_url（非合约域时）> 按 testnet 推断。
    /// 现货签名端点（/api/v3）必须与合约基址（/fapi）分离，走本方法取值。
    /// 优先回落 rest_base_url 是为了让代理/备用域名场景下现货与 get_balance 同主机：
    /// 仅当 rest_base_url 本身是合约交易域（fapi/binancefuture）时才按 testnet 推断。
    pub fn spot_base_url_or_default(&self) -> &str {
        match self.spot_base_url.as_deref() {
            Some(url) => url,
            None if self.rest_base_url.contains("fapi")
                || self.rest_base_url.contains("binancefuture") =>
            {
                if self.testnet {
                    "https://testnet.binance.vision"
                } else {
                    "https://api.binance.com"
                }
            }
            None => &self.rest_base_url,
        }
    }
}

// 手写 Debug 而非 derive：api_key / api_secret / passphrase 是明文凭证，
// derive 会原样打进日志和错误信息，泄露面不可控。
impl fmt::Debug for ExchangeConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // 只保留首 4 位做区分，其余打码；空值显示 <empty>
        let mask = |s: &str| -> String {
            if s.is_empty() {
                return "<empty>".into();
            }
            // 防非 ASCII 字符裁在 UTF-8 边界中间 panic
            let mut end = s.len().min(4);
            while !s.is_char_boundary(end) {
                end -= 1;
            }
            format!("{}***", &s[..end])
        };
        f.debug_struct("ExchangeConfig")
            .field("exchange_id", &self.exchange_id)
            .field("api_key", &mask(&self.api_key))
            .field("api_secret", &mask(&self.api_secret))
            .field("passphrase", &self.passphrase.as_ref().map(|p| mask(p)))
            .field("testnet", &self.testnet)
            .field("rest_base_url", &self.rest_base_url)
            .field("ws_url", &self.ws_url)
            .field("rate_limit", &self.rate_limit)
            .field("reconnect", &self.reconnect)
            .field("proxy", &self.proxy)
            .field("position_endpoint", &self.position_endpoint)
            .field("fapi_base_url", &self.fapi_base_url)
            .field("spot_base_url", &self.spot_base_url)
            .finish()
    }
}

fn default_position_endpoint() -> String {
    "/fapi/v2/positionRisk".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RateLimitConfig {
    pub requests_per_second: u32,
    pub orders_per_minute: u32,
    pub ws_messages_per_second: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReconnectConfig {
    pub max_retries: u32,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    pub backoff_multiplier: f64,
    pub circuit_breaker_threshold: u32,
    pub circuit_breaker_reset: Duration,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountBalance {
    pub currency: String,
    pub available: Decimal,
    pub locked: Decimal,
}

/// 交易所侧订单查询结果（openOrders / allOrders 通用，字段集一致）。
/// 与本地派单用的 [Order] 不同：这是交易所记录的视角，id 为交易所原生编号。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExchangeOrder {
    pub symbol: String,
    /// 交易所原生订单号（如 Binance `orderId`）
    pub order_id: String,
    pub client_order_id: String,
    pub side: Side,
    /// 原生订单类型（MARKET/LIMIT/STOP/...，保留交易所原词）
    pub order_type: String,
    /// 原始委托价（市价单为 0）
    pub price: Decimal,
    pub quantity: Decimal,
    /// 已成交数量
    pub filled_qty: Decimal,
    /// 原生状态（NEW/PARTIALLY_FILLED/FILLED/CANCELED/...，保留交易所原词）
    pub status: String,
    /// 持仓方向（Binance positionSide）；缺失为 None
    #[serde(default)]
    pub position_side: Option<String>,
    pub time_ms: i64,
}

/// 资金流水（Binance /fapi/v1/income，目前仅用于 FUNDING_FEE 对账）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IncomeRecord {
    /// 流水关联 symbol（账户级流水为 None）
    pub symbol: Option<String>,
    /// 流水类型（原词：REALIZED_PNL/FUNDING_FEE/COMMISSION/...）
    pub income_type: String,
    /// 流水金额（正为收入、负为支出）
    pub income: Decimal,
    pub asset: String,
    /// 流水时间（毫秒时间戳）
    pub time_ms: i64,
    /// 流水唯一编号（幂等去重锚）
    pub tran_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Position {
    pub symbol: Symbol,
    pub side: Side,
    pub quantity: Decimal,
    pub avg_entry_price: Decimal,
    pub unrealized_pnl: Decimal,
    // 以下为富化字段：现货或部分交易所回报不带，None 表示该来源未提供
    #[serde(default)]
    pub leverage: Option<Decimal>,
    #[serde(default)]
    pub mark_price: Option<Decimal>,
    #[serde(default)]
    pub liquidation_price: Option<Decimal>,
    /// 开仓均价（Binance breakEvenPrice，含资金费），与 avg_entry_price 不同
    #[serde(default)]
    pub break_even_price: Option<Decimal>,
    #[serde(default)]
    pub initial_margin: Option<Decimal>,
}

// ============================================================================
// 杠杆 / 合约相关类型(Stage 4' D 新增,生产就绪)
// ============================================================================

/// 保证金模式(合约专用)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MarginType {
    /// 逐仓:单 symbol 独立保证金
    Isolated,
    /// 全仓:共享账户余额
    Cross,
}

/// 持仓模式(对冲 vs 单向)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PositionMode {
    /// 单向模式(一个 symbol 一个净持仓)
    Net,
    /// 对冲模式(多空分别持仓)
    Hedge,
}

/// 杠杆分层上限(每个 symbol 的最大名义价值)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeverageBracket {
    /// 层级编号(从 1 开始)
    pub bracket: u32,
    /// 该层最小杠杆(固定 1)
    pub min_leverage: u8,
    /// 该层最大杠杆
    pub max_leverage: u8,
    /// 该层最大名义价值(USD)
    pub max_notional: Decimal,
    /// 该层最低保证金率
    pub maint_margin_ratio: Decimal,
}

/// 资金费率(永续合约 8h 结算)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FundingRate {
    /// 合约 symbol
    pub symbol: String,
    /// 资金费率(0.0001 = 0.01%)
    pub rate: Decimal,
    /// 下次结算毫秒时间戳
    pub next_funding_ms: i64,
    /// 标记价格
    pub mark_price: Decimal,
    /// 指数价格
    pub index_price: Decimal,
}

/// 全账户信息(余额 + 盈亏 + 保证金)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountInfo {
    /// 总余额(含未实现盈亏)
    pub total_balance: Decimal,
    /// 可用余额
    pub available_balance: Decimal,
    /// 未实现盈亏
    pub unrealized_pnl: Decimal,
    /// 已占用保证金
    pub margin_used: Decimal,
    /// 初始保证金
    pub initial_margin: Decimal,
    /// 维持保证金
    pub maintenance_margin: Decimal,
    /// 持仓模式
    pub position_mode: PositionMode,
    /// 快照毫秒时间戳
    pub as_of_ms: i64,
}

/// 未平仓合约数(市场情绪指标)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenInterest {
    pub symbol: String,
    /// 未平仓合约张数
    pub contracts: u64,
    /// 美元名义价值
    pub notional: Decimal,
    pub timestamp_ms: i64,
}

/// 多空账户比(主动买入/卖出成交量比,市场情绪指标)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LongShortRatio {
    pub symbol: String,
    /// 多仓账户占比 0.0~1.0
    pub long_ratio: f64,
    /// 空仓账户占比 0.0~1.0
    pub short_ratio: f64,
    /// 多/空 比值
    pub long_short_ratio: f64,
    pub timestamp_ms: i64,
}
