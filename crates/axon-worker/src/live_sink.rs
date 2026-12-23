//! Live 执行出口：策略意图 → 同步网关 → 交易所回报
//!
//! `axon-kernel` 中 `ExecutionSink` 的方法是**同步**的，而
//! `axon_exchange` 的能力会话（`ExchangeSession` 域接口）是
//! async 的。内核不允许反过来依赖 exchange / tokio，所以这里只定义一个**最小
//! 同步网关** [`LiveOrderGateway`]：真实交易所接线（把 async 会话桥成同步
//! gateway、WS 回报转 [`VenueUpdate`]）由 [`crate::exchange_gateway`] 承担。
//!
//! # 当前只到 gateway 抽象 + mock 验证
//!
//! 本模块**没有**接真实交易所：
//!
//! - 没有 `ExchangeSession → LiveOrderGateway` 的桥接实现（async → sync 需要
//!   独立线程或 `block_on`，与内核主回路的时序还没定）；
//! - 没有 WS `OrderUpdate` → [`VenueUpdate`] 的转换（`KernelPump` 目前把
//!   `OrderUpdate` 原样转成系统事件）；
//! - 没有真实余额 / 持仓对账，也没有崩溃恢复后的持仓校验。
//!
//! 因此下面的账务一律称「影子账本」：`OrderManager` 的订单状态机 + 成交流水是
//! 真的，资金与持仓只是按回报累计的近似值。
//!
//! # 三条与回测不同的硬约束
//!
//! 1. **绝不回流 `Event::Order(Submitted)`**：内核把 `Submitted` 交给
//!    `BacktestEngine::handle_submit`，会走合成撮合产生 fill。live 的真实成交
//!    由交易所回报驱动，再合成一次就是重复记账。这里只在撤单 / 拒单时发
//!    `Event::Order`（引擎只计数，不改持仓），成交统一走 `Event::Fill`。
//! 2. **目标调仓只下差额**：`SetTarget` 先按 `BacktestSink` 同一公式换算绝对
//!    数量（`ratio × equity / price`），再减去当前持仓，只把差额发给交易所。
//! 3. **同一 `trade_id` 只记账一次**：重复回报直接丢弃；缺 `trade_id` 的成交
//!    回报拒绝记账（无法去重时宁可漏记也不重复记账）。
//!
//! ponytail: 持仓取自 OMS 影子账本（`Portfolio`），不是交易所真实持仓；
//! `core.equity()` 仍是内核自己的账面权益，未与交易所对账。升级路径是 M5
//! testnet 阶段在 `poll` 里接余额 / 持仓快照并回灌 `KernelCore`，而不是在这里
//! 猜。

use std::collections::{HashMap, HashSet};
use std::str::FromStr;

use axon_core::event::FillEvent;
use axon_core::types::{Price, Quantity};
use axon_core::{Event, Instrument, MarketDataPayload, OrderAction, OrderEvent, Timestamp, Trade};
use axon_kernel::{ExecutionSink, HostCtx, KernelCore, KernelError, OrderId, OrderIntent};
use axon_oms::{
    AccountingMode, Fill, Order as OmsOrder, OrderId as OmsOrderId, OrderManager,
    OrderStatus as OmsOrderStatus, OrderType as OmsOrderType, Position as OmsPosition,
    Side as OmsSide,
};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};

/// 下单失败后的最大尝试次数（含首次）
///
/// 交易所超时不代表没收到单，所以重试必须复用同一个幂等键；次数封顶是防止
/// 网关持续故障时在主回路里无限重试。
const PLACE_ATTEMPTS: usize = 2;

/// 差额小于该阈值视为无需调仓（数量单位，不是名义额）
const MIN_ORDER_QUANTITY: f64 = 1e-9;

/// 交易所确认
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayAck {
    /// 交易所侧订单号（写进 OMS `order.meta`，供对账 / 排查）
    pub venue_order_id: String,
    /// 交易所受理后的初始状态（通常是 `Acknowledged`）
    pub status: OmsOrderStatus,
}

/// 交易所回报（gateway → sink 的最小统一形状）
///
/// 成交类回报用 `fill_quantity` 表达**本次增量**成交量；非成交类回报把它留成
/// `0`，只更新订单状态。真实交易所适配器的职责就是把 `OrderUpdate` 归一化成
/// 这个形状。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VenueUpdate {
    /// OMS 订单号（下单时由 sink 分配，gateway 原样回传）
    pub order_id: OmsOrderId,
    /// 回报后订单应处于的状态
    pub status: OmsOrderStatus,
    /// 本次增量成交量（正数）；`0` 表示非成交类回报
    pub fill_quantity: Decimal,
    /// 本次成交价（`fill_quantity > 0` 时有意义）
    pub fill_price: Decimal,
    /// 手续费（计价币，正数）
    pub fee: Decimal,
    /// 交易所成交编号；成交类回报必须提供，重复 `trade_id` 会被丢弃
    pub trade_id: Option<String>,
    /// 回报时间（纳秒）
    pub timestamp: Timestamp,
}

impl VenueUpdate {
    /// 编码为 journal 状态行（重演时由 [`Self::from_journal_state`] 还原）
    ///
    /// Decimal 一律编码成字符串：JSON 数字只有 f64 / u64，会丢精度，数量与
    /// 价格必须保住交易所口径的精确值。`status` 编码成 `{tag, detail}`——
    /// `OmsOrderStatus` 各变体载荷形状不同。
    pub fn to_journal_state(&self) -> serde_json::Value {
        let (tag, detail) = match &self.status {
            OmsOrderStatus::New => ("New", serde_json::json!({})),
            OmsOrderStatus::Submitted => ("Submitted", serde_json::json!({})),
            OmsOrderStatus::Acknowledged => ("Acknowledged", serde_json::json!({})),
            OmsOrderStatus::PartiallyFilled {
                filled_qty,
                avg_price,
            } => (
                "PartiallyFilled",
                serde_json::json!({
                    "filled_qty": filled_qty.to_string(),
                    "avg_price": avg_price.to_string(),
                }),
            ),
            OmsOrderStatus::Filled {
                filled_qty,
                avg_price,
            } => (
                "Filled",
                serde_json::json!({
                    "filled_qty": filled_qty.to_string(),
                    "avg_price": avg_price.to_string(),
                }),
            ),
            OmsOrderStatus::Cancelled { filled_qty } => (
                "Cancelled",
                serde_json::json!({ "filled_qty": filled_qty.to_string() }),
            ),
            OmsOrderStatus::Rejected { reason } => {
                ("Rejected", serde_json::json!({ "reason": reason }))
            }
        };
        serde_json::json!({
            "order_id": self.order_id.to_string(),
            "status": { "tag": tag, "detail": detail },
            "fill_quantity": self.fill_quantity.to_string(),
            "fill_price": self.fill_price.to_string(),
            "fee": self.fee.to_string(),
            "trade_id": self.trade_id,
            "timestamp": self.timestamp.nanos,
        })
    }

    /// [`Self::to_journal_state`] 的逆操作
    ///
    /// 字段缺失 / 订单号非法一律报错：重演宁可恢复失败，也不能静默错记账目。
    pub fn from_journal_state(state: &serde_json::Value) -> Result<Self, String> {
        let get_str = |key: &str| -> Result<String, String> {
            state
                .get(key)
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .ok_or_else(|| format!("回报状态缺字段 {key}"))
        };
        let get_dec = |key: &str| -> Result<Decimal, String> {
            get_str(key)?
                .parse::<Decimal>()
                .map_err(|e| format!("{key} 不是合法 Decimal: {e}"))
        };
        let order_id = OmsOrderId::from_str(&get_str("order_id")?)
            .map_err(|e| format!("订单号不是合法 UUID: {e}"))?;
        let status_obj = state
            .get("status")
            .ok_or_else(|| "回报状态缺字段 status".to_string())?;
        let tag = status_obj
            .get("tag")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "status 缺 tag".to_string())?;
        let detail = status_obj
            .get("detail")
            .cloned()
            .unwrap_or(serde_json::json!({}));
        let detail_dec = |key: &str| -> Result<Decimal, String> {
            detail
                .get(key)
                .and_then(|v| v.as_str())
                .ok_or_else(|| format!("status.detail 缺字段 {key}"))
                .and_then(|s| {
                    s.parse::<Decimal>()
                        .map_err(|e| format!("{key} 不是合法 Decimal: {e}"))
                })
        };
        let status = match tag {
            "New" => OmsOrderStatus::New,
            "Submitted" => OmsOrderStatus::Submitted,
            "Acknowledged" => OmsOrderStatus::Acknowledged,
            "PartiallyFilled" => OmsOrderStatus::PartiallyFilled {
                filled_qty: detail_dec("filled_qty")?,
                avg_price: detail_dec("avg_price")?,
            },
            "Filled" => OmsOrderStatus::Filled {
                filled_qty: detail_dec("filled_qty")?,
                avg_price: detail_dec("avg_price")?,
            },
            "Cancelled" => OmsOrderStatus::Cancelled {
                filled_qty: detail_dec("filled_qty")?,
            },
            "Rejected" => OmsOrderStatus::Rejected {
                reason: detail
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "status.detail 缺字段 reason".to_string())?
                    .to_string(),
            },
            other => return Err(format!("未知状态 tag: {other}")),
        };
        let trade_id = match state.get("trade_id") {
            Some(v) if !v.is_null() => Some(
                v.as_str()
                    .ok_or_else(|| "trade_id 不是字符串".to_string())?
                    .to_string(),
            ),
            _ => None,
        };
        let timestamp = state
            .get("timestamp")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| "回报状态缺字段 timestamp".to_string())?;
        Ok(Self {
            order_id,
            status,
            fill_quantity: get_dec("fill_quantity")?,
            fill_price: get_dec("fill_price")?,
            fee: get_dec("fee")?,
            trade_id,
            timestamp: Timestamp::from_nanos(timestamp),
        })
    }
}

/// 同步下单网关
///
/// 只暴露内核主回路需要的三件事：下单、撤单、非阻塞拉回报。具体是 REST +
/// 轮询还是 WS 回调由实现决定，内核不感知。
pub trait LiveOrderGateway: Send {
    /// 提交一笔订单（`order.idempotency_key` 由 sink 填好，重试复用同一个键）
    fn place(&mut self, order: &OmsOrder) -> Result<GatewayAck, String>;
    /// 按 OMS 订单号撤单
    fn cancel(&mut self, id: &OmsOrderId) -> Result<(), String>;
    /// 非阻塞拉取交易所回报（内部可缓存；无回报时返回空）
    fn poll_updates(&mut self) -> Result<Vec<VenueUpdate>, String>;
    /// 统一事件口（`ExchangeEvent::Order`）的订单回报并入回报流（无需轮询直通）
    ///
    /// 默认 `None`：重演 / mock 网关没有「累计→增量」转换状态，不该假装回报
    /// 可信。真实网关（`ExchangeGateway`）覆写后与 `poll_updates` 共用同一份
    /// `last_filled` 状态，形状与簿记路径完全一致。
    fn ingest_order_update(&mut self, _update: axon_exchange::OrderUpdate) -> Option<VenueUpdate> {
        None
    }
    /// 下单 ACK 超时兜底：对提交后超过时限仍未收到任何状态回报的订单，按 client
    /// order id 强拉一次交易所状态并并入回报流
    ///
    /// 默认空实现：重演 / mock 网关没有「下单 → 等回报」的时序，无需兜底。真实
    /// 网关（`ExchangeGateway`）覆写后只做状态收敛、绝不重新下单；sink 在每拍
    /// 排空通道回报**之后**调用（先到的正常回报会完成待确认记录，避免多余请求）。
    fn poll_ack_timeouts(&mut self) -> Vec<VenueUpdate> {
        Vec::new()
    }
    /// 悬单的 client order id：ACK 超时且交易所查无此单（-2013）的订单
    ///
    /// 默认空实现（无兜底的网关不会产生悬单）；对账拿它按「孤儿本地单」告警。
    fn dangling_orders(&self) -> Vec<String> {
        Vec::new()
    }
    /// 关闭与交易所的连接（默认空实现；真实网关在此断开 WS / REST）
    fn disconnect(&mut self) -> Result<(), String> {
        Ok(())
    }
}

/// 崩溃恢复重演期的假网关
///
/// 重演时下沉意图会再次走到 `gateway.place`：首跑交易所同样受理了它们，影子
/// 账本必须复现同样的初始 ack，否则 OMS 状态机在后续成交回报处对不上。回报
/// 队列恒空——真实回报由 journal 经 `replay_external` 注回，不经过网关。
struct ReplayGateway {
    venue_seq: u64,
}

impl LiveOrderGateway for ReplayGateway {
    fn place(&mut self, _order: &OmsOrder) -> Result<GatewayAck, String> {
        self.venue_seq += 1;
        let venue_seq = self.venue_seq;
        Ok(GatewayAck {
            venue_order_id: format!("replay-{venue_seq}"),
            status: OmsOrderStatus::Acknowledged,
        })
    }

    fn cancel(&mut self, _id: &OmsOrderId) -> Result<(), String> {
        Ok(())
    }

    fn poll_updates(&mut self) -> Result<Vec<VenueUpdate>, String> {
        Ok(Vec::new())
    }
}

// RiskCheck / AllowAllRisk 已上移到 axon-kernel（PaperSink 与 LiveSink 共用同一
// pre-trade 接缝）；这里 re-export 保持 `axon_worker::live_sink::RiskCheck` 引用不破。
pub use axon_kernel::risk::{AllowAllRisk, RiskCheck};

/// sink 自己记下的订单元信息
///
/// 回报里只有 OMS 订单号，成交方向、品种、symbol 都要靠这张表还原；`OrderManager`
/// 没有按 id 读整单的接口，每帧 `snapshot()` 又会拷贝全量历史，不能用。
struct LiveOrder {
    kernel_id: u64,
    instrument_id: String,
    instrument: Instrument,
    side: OmsSide,
}

/// 实盘执行出口
pub struct LiveSink {
    gateway: Box<dyn LiveOrderGateway>,
    risk: Box<dyn RiskCheck>,
    oms: OrderManager,
    /// 已记账的交易所成交编号（去重，防重复记账）
    seen_trade_ids: HashSet<String>,
    /// OMS 订单号 → 下单时记下的元信息
    orders: HashMap<OmsOrderId, LiveOrder>,
    /// 内核侧订单号 → OMS 订单号（撤单入口用）
    kernel_index: HashMap<u64, OmsOrderId>,
    /// 内核侧订单号计数器（`Event::Order` / `Event::Fill` 的 id 空间）
    next_order_id: u64,
    /// `BarClosed` 收盘价，仅作为市价单在 OMS 记录里的参考价
    last_price: HashMap<String, f64>,
    /// 本会话涉及的 ID→规格；strategy_positions 直接按 ID 读取 OMS。
    tracked_instruments: HashMap<String, Instrument>,
    /// 品种解析口径（spot / swap + settle/contract_size）。初始持仓只有
    /// 交易所 symbol，必须用与驱动一致的 mode 还原，否则 Swap 会被误判为 Spot。
    instrument_mode: axon_kernel::InstrumentMode,
    /// 完整统一 ID ↔ 规格；交易所 raw symbol 仅保存在 `LiveOrder.symbol`。
    instrument_ids: axon_kernel::InstrumentRegistry,
    /// poll 内攒下的回报状态（内核 `drain_external` 落盘 journal 用）
    pending_update_states: Vec<serde_json::Value>,
    /// poll 拉到、**尚未应用**的回报（两段式落盘后再应用，见 `poll_staged`）
    pending_applies: Vec<VenueUpdate>,
    /// 待 bar 末执行的回调目标仓（instrument, ratio）；同品种后者覆盖前者。
    pending_callback_targets: HashMap<String, (Instrument, f64)>,
    /// 单笔订单最小名义价值（USDT，0 = 关闭）
    ///
    /// 交易所（如 Binance 永续 NOTIONAL 过滤器）会拒绝名义价值低于下限的订单，
    /// 预检避免每根 bar 都打一遍必败请求把 tick 循环刷成 ERROR
    min_notional: f64,
}

impl LiveSink {
    /// 创建实盘 sink
    ///
    /// `shadow_cash` 是 OMS 影子账本的 USDT 初始余额。真实资金在交易所，影子
    /// 账本只用于订单 / 成交流水校验（`axon-oms` 的 `Portfolio` 把计价币硬编码
    /// 为 USDT）。传 `0` 会让所有买入成交被影子账本以「现金不足」拒绝。
    ///
    /// 账务模式默认 [`AccountingMode::Cash`]（现货口径）；合约账户必须用
    /// [`Self::with_accounting_mode`] 切到 [`AccountingMode::Wallet`]。
    pub fn new(gateway: Box<dyn LiveOrderGateway>, shadow_cash: Decimal) -> Self {
        let oms = OrderManager::new();
        oms.deposit("USDT", shadow_cash);
        Self {
            gateway,
            risk: Box::new(AllowAllRisk),
            oms,
            seen_trade_ids: HashSet::new(),
            orders: HashMap::new(),
            kernel_index: HashMap::new(),
            next_order_id: 1,
            last_price: HashMap::new(),
            tracked_instruments: HashMap::new(),
            instrument_mode: axon_kernel::InstrumentMode::Spot,
            instrument_ids: axon_kernel::InstrumentRegistry::new(),
            pending_update_states: Vec::new(),
            pending_applies: Vec::new(),
            pending_callback_targets: HashMap::new(),
            min_notional: 0.0,
        }
    }

    /// 构造崩溃恢复重演期的 sink
    ///
    /// `shadow_cash` 必须与首跑一致：恢复后的对账拿它当基线抓差异，静默改
    /// 初始资金只会把账目差异藏起来。
    pub fn for_replay(shadow_cash: Decimal) -> Self {
        Self::new(Box::new(ReplayGateway { venue_seq: 0 }), shadow_cash)
    }

    /// 注入 adopt 接管的初始持仓（构造后链式注入，OMS 持仓种子）
    ///
    /// fresh start 时由 [`crate::live_driver::LiveDriver::start`] 注入交易所残留持仓；resume 重演时
    /// 注入 manifest 读回的同一份，保证重演带仓起点与首跑一致。只动持仓不动 cash
    /// （cash 已由 `deposit(shadow_cash)` 钉好）。
    /// 设置品种解析口径（必须与驱动 KernelConfig.instrument_mode 一致）
    pub fn with_instrument_mode(mut self, mode: axon_kernel::InstrumentMode) -> Self {
        self.instrument_mode = mode;
        self
    }

    /// 注入与 KernelConfig 相同的完整 ID 注册表。
    pub fn with_instrument_ids(mut self, registry: axon_kernel::InstrumentRegistry) -> Self {
        self.instrument_ids = registry;
        self
    }

    /// 旧恢复数据无完整 ID 时使用确定性 legacy 身份；完整 ID 不经过规格反查。
    fn legacy_account_key(&self, instrument: &Instrument) -> String {
        instrument.legacy_routing_id()
    }

    pub fn with_initial_positions(
        mut self,
        mut positions: Vec<OmsPosition>,
    ) -> Result<Self, String> {
        for position in &mut positions {
            // 旧恢复数据可能仍是 raw BTCUSDT；只有不含 '.' 的历史键允许旧 mode
            // 解析。完整 ID 必须命中显式注册表，绝不能回退 default 空 Spot。
            let (account_id, instrument) = if position.instrument_id.contains('.') {
                let instrument = self
                    .instrument_ids
                    .instrument(&position.instrument_id)
                    .cloned()
                    .ok_or_else(|| {
                        format!(
                            "缺少市场适配器/Instrument 规格：初始持仓 {} 未注册",
                            position.instrument_id
                        )
                    })?;
                (position.instrument_id.clone(), instrument)
            } else if !self.instrument_ids.is_empty() {
                // 新 registry 下的旧恢复/WS raw 持仓也必须解析到完整 ID；
                // 零候选与同 raw 多 venue 均 fail-closed，不能退回规格猜测。
                let raw = position.instrument_id.replace('/', "");
                let account_id = self
                    .instrument_ids
                    .id_for_raw_symbol(&raw)
                    .map_err(|err| format!("初始持仓无法映射：{err}"))?
                    .to_string();
                let instrument = self
                    .instrument_ids
                    .instrument(&account_id)
                    .cloned()
                    .ok_or_else(|| format!("初始持仓 {account_id} 缺少合约规格"))?;
                (account_id, instrument)
            } else {
                let instrument =
                    self.instrument_mode
                        .instrument(&crate::backtest::instrument_key_for(
                            &position.instrument_id,
                        ));
                (self.legacy_account_key(&instrument), instrument)
            };
            position.instrument_id = account_id.clone();
            self.tracked_instruments.insert(account_id, instrument);
        }
        if !positions.is_empty() {
            self.oms.seed_initial_positions(positions);
        }
        Ok(self)
    }

    /// 设置 OMS 影子账本的账务模式（默认 [`AccountingMode::Cash`]）
    ///
    /// **合约必须用 [`AccountingMode::Wallet`]**：合约开仓不扣名义价值、只占用
    /// 保证金，交易所钱包余额（`totalWalletBalance`）只受手续费与已实现盈亏
    /// 影响。按 `Cash` 的全额口径扣现金，现金对账必然偏差。
    pub fn with_accounting_mode(self, mode: AccountingMode) -> Self {
        self.oms.set_accounting_mode(mode);
        self
    }

    /// 设置单笔订单最小名义价值预检（USDT，默认 0 = 关闭）
    ///
    /// 差额单的名义价值（`|delta| * price`）低于该阈值时直接跳过不下单：交易所
    /// 会拒单（Binance 永续 NOTIONAL 过滤器错误码 -4164），重试也是必败，预检
    /// 免掉这轮必败请求。跳过不丢意图——下一根 bar 的 `SetTarget` 会用最新
    /// 权益 / 价格重算差额，跨过阈值后自然放行。
    /// ponytail: 清灰尘仓的用户意图会被跳过；交易所对 reduceOnly 单豁免名义下限，
    /// 升级路径是减仓市价单按方向附 `reduceOnly` 绕过该限制
    pub fn with_min_notional(mut self, min_notional: f64) -> Self {
        // NaN 经 f64::max 落到 0.0（关闭预检），负值同被钳到 0
        self.min_notional = min_notional.max(0.0);
        self
    }

    /// 运行时切换账务模式（语义同 [`Self::with_accounting_mode`]）
    pub fn set_accounting_mode(&mut self, mode: AccountingMode) {
        self.oms.set_accounting_mode(mode);
    }

    /// 替换风控实现（默认 [`AllowAllRisk`]）
    pub fn with_risk(mut self, risk: Box<dyn RiskCheck>) -> Self {
        self.risk = risk;
        self
    }

    /// 挂载真实网关（崩溃恢复续跑用）
    ///
    /// 重演期挂的是假网关（`for_replay` 的 `ReplayGateway`）：重演时宿主重决策
    /// 会走 `place`，绝不能打真单。对账 + 恢复护栏全部通过后，恢复编排才用本
    /// 方法换成真实网关继续跑——「护栏通过前不得调用」由 LiveDriver 状态机保证。
    pub fn set_gateway(&mut self, gateway: Box<dyn LiveOrderGateway>) {
        self.gateway = gateway;
    }

    /// 只读访问 OMS 账本（对账 / 冒烟测试用；不暴露可变句柄）
    pub fn oms(&self) -> &OrderManager {
        &self.oms
    }

    /// 悬单的 client order id（转自网关；ACK 超时且交易所查无此单的订单）
    ///
    /// 对账用：会话重建对账把这些订单并入「孤儿本地单」告警（见 `live_driver`）。
    pub fn dangling_orders(&self) -> Vec<String> {
        self.gateway.dangling_orders()
    }

    /// 直通簿记一条统一事件口的订单回报（`ExchangeEvent::Order` 路径）
    ///
    /// 「终态合并处」的直接消费入口：不经网关 `poll_updates` 轮询，收到即经
    /// 「累计→增量」转换后入两段式暂存（journal 状态行 + 应用队列）。实际落盘
    /// 与应用仍由主回路的 `take_update_states` → journal → `apply_staged` 完成，
    /// 「已应用必然已落盘」的契约不因直通路径被破坏。网关无力转换（无累计状态
    /// 的重演 / mock 实现）时静默丢弃。
    pub fn ingest_order_update(&mut self, update: axon_exchange::OrderUpdate) {
        if let Some(venue_update) = self.gateway.ingest_order_update(update) {
            self.pending_update_states
                .push(venue_update.to_journal_state());
            self.pending_applies.push(venue_update);
        }
    }

    /// 排空网关挂起的回报（会话重建对账前调用）
    ///
    /// 重连间隙的回报序列与事件流的时间交错不可信：丢弃挂起的增量回报，防止
    /// 旧累计基准在重建后继续驱动增量记账。缺口不补——会话重建对账
    /// （live_driver）把这些缺口并入差异清单**只比对不修改**，纠偏动作由
    /// 操作员决策（见 reconcile.rs 模块文档）。行情类消息仍按 `poll_updates`
    /// 语义转 fan-out（丢回报不丢行情）。
    pub fn drain_gateway_updates(&mut self) {
        let _ = self.gateway.poll_updates();
    }

    /// 退出前收尾：撤销所有未完成订单，然后关闭交易所连接
    ///
    /// 只撤非终态订单：`OrderManager::add_fill` 把订单改成 `Filled` 后仍留在活动集合里，
    /// 对已成交 / 已撤的订单再发一次撤单只会被交易所拒绝。
    ///
    /// 撤单失败（典型是订单刚好成交）只记录并继续撤下一笔，最后把所有失败原因
    /// 一起返回，调用方据此决定是否告警。连接关闭失败同样汇总在返回值里。
    pub fn shutdown(&mut self) -> Result<(), String> {
        let active: Vec<OmsOrderId> = self
            .oms
            .snapshot()
            .active_orders
            .iter()
            .filter(|(_, order)| !order.status.is_terminal())
            .map(|(id, _)| *id)
            .collect();
        let mut errors = Vec::new();
        for id in active {
            match self.gateway.cancel(&id) {
                Ok(()) => {
                    // 交易所撤单成功后才把 OMS 落到终态。
                    if let Err(err) = self.oms.cancel(id) {
                        errors.push(format!("{id}: {err}"));
                    }
                }
                Err(err) => errors.push(format!("{id}: {err}")),
            }
        }
        if let Err(err) = self.gateway.disconnect() {
            errors.push(format!("disconnect: {err}"));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    /// 当前持仓（数量，正多负空）
    ///
    /// 取自 OMS 影子账本：成交回报按回报方向累计，ack 之前为 0。
    fn position(&self, instrument_id: &str) -> f64 {
        self.oms
            .snapshot_positions()
            .iter()
            .find(|p| p.instrument_id == instrument_id)
            .and_then(|p| p.quantity.to_f64())
            .unwrap_or(0.0)
    }

    /// `SetTarget`：权益占比 → 绝对数量 → 只下差额
    fn submit_target(
        &mut self,
        instrument_id: &str,
        instrument: &Instrument,
        target_ratio: f64,
        core: &mut KernelCore,
    ) -> Result<Vec<Event>, KernelError> {
        // 与风控/策略视图同一价格口径：优先使用 sink 实时价（tick/depth），
        // 缺失时才退回 core 的 bar 收盘价，避免按旧价换算目标数量。
        let price = self
            .last_price
            .get(instrument_id)
            .copied()
            .or_else(|| core.last_price_by_key(instrument_id))
            .filter(|price| *price > 0.0 && price.is_finite());
        let Some(price) = price else {
            tracing::debug!(instrument = ?instrument, "live sink: 无有效最新价，跳过目标调仓");
            return Ok(Vec::new());
        };
        let equity = core.equity();
        if price <= 0.0 || !price.is_finite() || equity <= 0.0 || !equity.is_finite() {
            tracing::debug!(
                instrument = ?instrument,
                price,
                equity,
                "live sink: 价格或权益非正，跳过目标调仓"
            );
            return Ok(Vec::new());
        }

        // 换算公式与 `BacktestSink::submit` 逐字相同：全链路只有这一个换算点。
        let target_quantity = target_ratio * equity / price;
        let delta = target_quantity - self.position(instrument_id);
        if delta.abs() < MIN_ORDER_QUANTITY {
            tracing::debug!(
                instrument = ?instrument,
                target_quantity,
                "live sink: 已到目标仓位，无需下单"
            );
            return Ok(Vec::new());
        }
        // 名义价值预检：低于交易所最小下单额的差额单必被拒（Binance 永续
        // NOTIONAL 过滤器 -4164），重试两轮也无济于事，直接跳过保住 tick 循环
        if self.min_notional > 0.0 && delta.abs() * price < self.min_notional {
            tracing::debug!(
                instrument = ?instrument,
                notional = delta.abs() * price,
                min_notional = self.min_notional,
                "live sink: 差额名义价值低于最小下单额，跳过（待权益/价格变化跨过阈值）"
            );
            return Ok(Vec::new());
        }
        let side = if delta > 0.0 {
            OmsSide::Buy
        } else {
            OmsSide::Sell
        };
        self.place_order(instrument_id, instrument, side, delta.abs(), None)
    }

    /// 下一笔真实订单（市价）
    ///
    /// `limit_price` 为 `None` 时按市价单提交，OMS 记录里带最近收盘价作为参考。
    fn place_order(
        &mut self,
        instrument_id: &str,
        instrument: &Instrument,
        side: OmsSide,
        quantity: f64,
        limit_price: Option<f64>,
    ) -> Result<Vec<Event>, KernelError> {
        let kernel_id = self.next_order_id;
        self.next_order_id += 1;
        // 幂等键在创建订单时固化：同一次下单的所有重试都复用它。
        let idempotency_key = format!("axon-live-{kernel_id}");

        let quantity = to_decimal(quantity)?;
        let price = match limit_price {
            Some(limit) => to_decimal(limit)?,
            None => self
                .last_price
                .get(instrument_id)
                .copied()
                .map(to_decimal)
                .transpose()?
                .unwrap_or(Decimal::ZERO),
        };
        let order_type = if limit_price.is_some() {
            OmsOrderType::Limit
        } else {
            OmsOrderType::Market
        };
        // OMS 与成交归因只保存统一 ID；交易所网关在协议边界查询 raw symbol。
        let mut order = OmsOrder::new(instrument_id.to_string(), side, order_type, quantity, price)
            .with_instrument(instrument.clone())
            .with_idempotency_key(idempotency_key);
        // 覆盖随机 id 为内核序号派生的确定性 id：journal 里的回报按 OMS 订单号
        // 匹配簿记，重演必须派生出与首跑相同的订单号才能对上回报序列。
        //
        // 实例命名空间约束（0.28.0 审查 #7）：deterministic 只吃本实例序号，
        // 多个 LiveSink 同时驱动同一交易所账户会互撞 clientOrderId（固定 UUID）。
        // 重演（ReplayGateway）会再次执行本函数派生恢复簿记，因此改动生成口径
        // 必须先解决「nonce 持久化进 journal、重演构造恢复同一 nonce」——用进程
        // 随机数会把恢复对账打断。当前单实例语义成立，禁改。
        order.id = OmsOrderId::deterministic(kernel_id);
        let ack = self.place_with_retry(&order)?;
        order
            .meta
            .insert("venue_order_id".to_string(), ack.venue_order_id.clone());

        // 交易所已受理才进 OMS：否则 OMS 会留下一笔从未发出的订单。
        let oms_id = self
            .oms
            .submit(order)
            .map_err(|e| KernelError::Sink(format!("oms submit: {e}")))?;
        if ack.status != OmsOrderStatus::Submitted {
            self.oms
                .update_status(oms_id, ack.status)
                .map_err(|e| KernelError::Sink(format!("oms ack: {e}")))?;
        }
        self.orders.insert(
            oms_id,
            LiveOrder {
                kernel_id,
                instrument_id: instrument_id.to_string(),
                instrument: instrument.clone(),
                side,
            },
        );
        self.kernel_index.insert(kernel_id, oms_id);

        // 故意不回流 `Event::Order(Submitted)`，见模块文档第 1 条硬约束。
        Ok(Vec::new())
    }

    /// 带重试的下单：失败后复用同一个 `OmsOrder`（同一幂等键）再试一次。
    /// 重试间退避 100ms：立即连打对瞬时限流 / 网络抖动几乎必然再败。
    /// ponytail: 未解析交易所 RateLimited 响应的 wait_ms 做精确退避（当前
    /// 错误面无该信息），升级路径是错误面透出建议等待时长后按其退避。
    fn place_with_retry(&mut self, order: &OmsOrder) -> Result<GatewayAck, KernelError> {
        let mut last_error = String::new();
        for attempt in 1..=PLACE_ATTEMPTS {
            if attempt > 1 {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            match self.gateway.place(order) {
                Ok(ack) => return Ok(ack),
                Err(err) => {
                    tracing::warn!(
                        attempt,
                        attempts = PLACE_ATTEMPTS,
                        idempotency_key = ?order.idempotency_key,
                        error = %err,
                        "live sink: 下单失败，复用幂等键重试"
                    );
                    last_error = err;
                }
            }
        }
        Err(KernelError::Sink(format!(
            "gateway place failed after {PLACE_ATTEMPTS} attempts: {last_error}"
        )))
    }

    /// 撤单：网关先撤，OMS 再落状态，最后回流一条 `Cancelled` 事件
    fn cancel_order(
        &mut self,
        kernel_id: OrderId,
        timestamp: Timestamp,
    ) -> Result<Vec<Event>, KernelError> {
        let Some(&oms_id) = self.kernel_index.get(&kernel_id) else {
            return Err(KernelError::Sink(format!(
                "cancel: 未知内核订单号 {kernel_id}"
            )));
        };
        self.gateway
            .cancel(&oms_id)
            .map_err(|e| KernelError::Sink(format!("gateway cancel: {e}")))?;
        self.oms
            .cancel(oms_id)
            .map_err(|e| KernelError::Sink(format!("oms cancel: {e}")))?;
        self.kernel_index.remove(&kernel_id);
        Ok(vec![Event::Order(OrderEvent {
            seq: 0,
            timestamp,
            order_id: kernel_id,
            action: OrderAction::Cancelled(kernel_id),
        })])
    }

    /// 把一条交易所回报落进 OMS 并转成内核事件
    ///
    /// 单条回报的问题（未知订单、非法迁移、重复成交）只告警跳过，不把整条
    /// 主回路打挂；网关本身拉取失败才是 `KernelError::Sink`（见 `poll`）。
    ///
    /// `replay`：journal 重演路径传 true——回报是首跑真实成交，OMS 记账走
    /// 扩容语义（`add_fill_replay`）；实时 poll 传 false，走严格钳制。
    fn apply_update(&mut self, update: VenueUpdate, replay: bool, out: &mut Vec<Event>) {
        let Some(order) = self.orders.get(&update.order_id) else {
            // 无法纳入簿记的回报保留完整线索（状态 / 成交量）：多半源于下单
            // 失败但交易所实际受理（response-loss）。影子账本会随后被纠错逻辑
            // 拉回，但这里必须留下人工可查的痕迹，不能无声吞掉
            tracing::warn!(
                order_id = %update.order_id,
                status = ?update.status,
                fill_quantity = %update.fill_quantity,
                "live sink: 回报对应订单不在簿记中，丢弃"
            );
            return;
        };
        // 先把需要的字段拷出来，结束对 `orders` 的借用，下面才能改其它字段。
        let kernel_id = order.kernel_id;
        let side = order.side;
        let instrument_id = order.instrument_id.clone();
        let instrument = order.instrument.clone();

        if update.fill_quantity > Decimal::ZERO {
            self.apply_fill_update(
                update,
                replay,
                kernel_id,
                side,
                instrument_id,
                instrument,
                out,
            );
            return;
        }

        match self
            .oms
            .update_status(update.order_id, update.status.clone())
        {
            Ok(()) => {
                let action = match &update.status {
                    OmsOrderStatus::Cancelled { .. } => OrderAction::Cancelled(kernel_id),
                    OmsOrderStatus::Rejected { reason } => OrderAction::Rejected {
                        order_id: kernel_id,
                        reason: reason.clone(),
                    },
                    _ => return,
                };
                out.push(Event::Order(OrderEvent {
                    seq: 0,
                    timestamp: update.timestamp,
                    order_id: kernel_id,
                    action,
                }));
            }
            // 非法迁移（如 Filled → Submitted）在这里被状态机拒绝。
            Err(err) => tracing::warn!(
                order_id = %update.order_id,
                status = ?update.status,
                error = %err,
                "live sink: 非法订单状态迁移，拒绝回报"
            ),
        }
    }

    /// 成交类回报：`trade_id` 去重 → OMS 记账 → 回流 `Event::Fill`
    // ponytail: 7 参数来自回报处理的独立语义（路由字段 + replay 分支 + 事件出口），
    // 打包结构体只是搬家；若路由字段还要加，再抽 VenueFillCtx
    #[allow(clippy::too_many_arguments)]
    fn apply_fill_update(
        &mut self,
        update: VenueUpdate,
        replay: bool,
        kernel_id: u64,
        side: OmsSide,
        instrument_id: String,
        instrument: Instrument,
        out: &mut Vec<Event>,
    ) {
        let Some(trade_id) = update.trade_id.clone() else {
            // 没有 trade_id 就无法判断重复，宁可漏记也不重复记账。
            tracing::warn!(
                order_id = %update.order_id,
                "live sink: 成交回报缺 trade_id，拒绝记账"
            );
            return;
        };
        if !self.seen_trade_ids.insert(trade_id.clone()) {
            tracing::debug!(
                trade_id = %trade_id,
                "live sink: 重复成交回报，丢弃"
            );
            return;
        }
        if update.fill_quantity > Decimal::ZERO && update.fill_price == Decimal::ZERO {
            // 零价成交会把现金/权益账记歪（卖出无进账、买入白拿仓位）。仍按
            // 通道语义记账保持与交易所数量一致，靠 reconcile 纠正偏差，但必须告警。
            tracing::warn!(
                order_id = %update.order_id,
                trade_id = %trade_id,
                fill_quantity = %update.fill_quantity,
                "live sink: 成交价格为零（有成交量），本次按 0 记账"
            );
        }

        let signed_quantity = match side {
            OmsSide::Buy => update.fill_quantity,
            OmsSide::Sell => -update.fill_quantity,
        };
        let fill = Fill {
            fill_id: trade_id.clone(),
            instrument_id,
            instrument: Some(instrument),
            price: update.fill_price,
            quantity: signed_quantity,
            fee: update.fee,
            timestamp: to_utc(update.timestamp),
        };
        // 重演回报是首跑真实成交：走扩容语义让簿记镜像交易所；实时回报仍
        // 严格钳制（防异常回报多记账）。
        let fill_result = if replay {
            self.oms.add_fill_replay(update.order_id, fill)
        } else {
            self.oms.add_fill(update.order_id, fill)
        };
        if let Err(err) = fill_result {
            // 未记账就把 trade_id 放回去：交易所重投时还有机会落账。
            self.seen_trade_ids.remove(&trade_id);
            tracing::warn!(
                order_id = %update.order_id,
                trade_id = %trade_id,
                error = %err,
                "live sink: 成交流水记账失败，丢弃本次回报"
            );
            return;
        }

        let trade = Trade::new(
            update.timestamp,
            Price::from_f64(update.fill_price.to_f64().unwrap_or(0.0)),
            Quantity::from_f64(update.fill_quantity.to_f64().unwrap_or(0.0)),
            if side == OmsSide::Buy { kernel_id } else { 0 },
            if side == OmsSide::Sell { kernel_id } else { 0 },
        );
        out.push(Event::Fill(FillEvent::new(0, update.timestamp, trade)));
    }
}

impl ExecutionSink for LiveSink {
    fn order_metadata(
        &self,
        order_id: u64,
    ) -> Option<(String, Instrument, axon_core::market::Side)> {
        let oms_id = self.kernel_index.get(&order_id)?;
        let order = self.orders.get(oms_id)?;
        let side = match order.side {
            OmsSide::Buy => axon_core::market::Side::Buy,
            OmsSide::Sell => axon_core::market::Side::Sell,
        };
        Some((order.instrument_id.clone(), order.instrument.clone(), side))
    }

    fn submit(
        &mut self,
        intent: OrderIntent,
        core: &mut KernelCore,
        ctx: &HostCtx,
    ) -> Result<Vec<Event>, KernelError> {
        if matches!(
            &intent,
            OrderIntent::SubmitOco(_) | OrderIntent::CancelOco { .. }
        ) {
            return Err(KernelError::Sink(
                "OCO 条件单当前仅支持 BacktestSink".to_string(),
            ));
        }
        // 先登记品种，使本次及后续 strategy_positions 能投影 OMS 持仓。
        match &intent {
            OrderIntent::Submit(spec) => {
                self.tracked_instruments
                    .insert(spec.instrument_id.clone(), spec.instrument.clone());
            }
            OrderIntent::SetTarget {
                instrument_id,
                instrument,
                ..
            } => {
                self.tracked_instruments
                    .insert(instrument_id.clone(), instrument.clone());
            }
            OrderIntent::Cancel(_) | OrderIntent::SubmitOco(_) | OrderIntent::CancelOco { .. } => {}
        }
        // 风控内联点：所有意图（含 SetTarget）先过检查，拒单不下发网关。
        self.risk
            .check(&intent, ctx)
            .map_err(|reason| KernelError::Sink(format!("risk rejected: {reason}")))?;

        let timestamp = core.frame_ts();
        match intent {
            OrderIntent::SetTarget {
                instrument_id,
                instrument,
                target_ratio,
            } => {
                // bar 决策的目标比此前 tick 回调暂存的目标更新：丢弃 pending，
                // 避免 finish_bar 在 bar 目标之后又按陈旧目标重复下单/覆盖。
                self.pending_callback_targets.remove(&instrument_id);
                self.submit_target(&instrument_id, &instrument, target_ratio, core)
            }
            OrderIntent::Submit(spec) => {
                let side = match spec.side {
                    axon_core::market::Side::Buy => OmsSide::Buy,
                    axon_core::market::Side::Sell => OmsSide::Sell,
                };
                self.place_order(
                    &spec.instrument_id,
                    &spec.instrument,
                    side,
                    spec.quantity.as_f64(),
                    spec.price.map(|price| price.as_f64()),
                )
            }
            OrderIntent::Cancel(kernel_id) => self.cancel_order(kernel_id, timestamp),
            OrderIntent::SubmitOco(_) | OrderIntent::CancelOco { .. } => Err(KernelError::Sink(
                "OCO 条件单当前仅支持 BacktestSink".to_string(),
            )),
        }
    }

    fn on_market(&mut self, ev: &Event) -> Result<Vec<Event>, KernelError> {
        // bar 与带可靠 instrument 的 tick/depth 都更新参考价；旧事件无品种
        // 归因时不猜测，避免多品种串价。
        if let Event::MarketData(md) = ev {
            let (instrument_id, price) = match &md.payload {
                MarketDataPayload::BarClosed {
                    instrument, bar, ..
                } => (
                    md.instrument_id
                        .clone()
                        .or_else(|| Some(instrument.legacy_routing_id())),
                    bar.close.as_f64(),
                ),
                MarketDataPayload::Tick(tick) => (
                    md.instrument_id
                        .clone()
                        .or_else(|| md.instrument.as_ref().map(|inst| inst.legacy_routing_id())),
                    tick.price.as_f64(),
                ),
                // 不能用 depth 事件的档位算 mid：交易所 depthUpdate 是增量，
                // 可能只含变动档，并不代表完整盘口。完整簿 mid 由 BookSampler
                // 注入 ctx.books；参考价只用 bar 收盘价与逐笔成交价。
                MarketDataPayload::OrderBookSnapshot(_) => (None, 0.0),
                _ => (None, 0.0),
            };
            if let (Some(instrument_id), price) = (instrument_id, price)
                && price > 0.0
                && price.is_finite()
            {
                self.last_price.insert(instrument_id, price);
            }
        }
        Ok(Vec::new())
    }

    fn poll(&mut self) -> Result<Vec<Event>, KernelError> {
        // 组合式：拉取入队 + 应用，两步连做。仅重演 / 非记录路径走这里；
        // 首跑 live 的记录路径走拆分的 poll_staged / apply_staged——journal
        // 写入插在两段之间，保证「已应用」的回报必然「已落盘」。
        self.poll_staged()?;
        self.apply_staged()
    }

    /// 两段式第一段：从网关拉回报，只解析入队、**不应用**，返回恒空。
    ///
    /// 被丢弃的回报（未知订单 / 非法迁移 / 去重）也照攒状态——它们是外部输入，
    /// 重演时交给 apply_update 重现同样的丢弃判定，journal 不替 sink 做决定。
    fn poll_staged(&mut self) -> Result<Vec<Event>, KernelError> {
        let mut updates = self
            .gateway
            .poll_updates()
            .map_err(|e| KernelError::Sink(format!("gateway poll: {e}")))?;
        // ACK 超时兜底排在通道排空之后：本拍刚到的正常回报已完成待确认记录，
        // 只对仍待确认且已过截止的订单强拉；结果与通道回报同走两段式落盘。
        updates.extend(self.gateway.poll_ack_timeouts());
        for update in updates {
            self.pending_update_states.push(update.to_journal_state());
            self.pending_applies.push(update);
        }
        Ok(Vec::new())
    }

    /// 两段式第二段：应用已落盘的暂存回报并产出事件。
    ///
    /// 主回路先调 [`Self::take_update_states`]+journal 落盘，再调本方法：
    /// 中间崩溃时 journal 里至少有回报记录，重演不丢外部输入。
    fn apply_staged(&mut self) -> Result<Vec<Event>, KernelError> {
        let mut out = Vec::new();
        for update in std::mem::take(&mut self.pending_applies) {
            self.apply_update(update, false, &mut out);
        }
        Ok(out)
    }

    fn records_external_responses(&self) -> bool {
        true
    }

    fn take_update_states(&mut self) -> Vec<serde_json::Value> {
        std::mem::take(&mut self.pending_update_states)
    }

    fn replay_external(&mut self, state: &serde_json::Value) -> Result<Vec<Event>, KernelError> {
        let update = VenueUpdate::from_journal_state(state)
            .map_err(|e| KernelError::Sink(format!("回报状态还原失败: {e}")))?;
        let mut out = Vec::new();
        self.apply_update(update, true, &mut out);
        Ok(out)
    }

    fn finish_bar(&mut self, core: &mut KernelCore) -> Result<Vec<Event>, KernelError> {
        // 回调里的 SetTarget 只登记到这里，bar 末统一按差额下单；bar 决策
        // 自身的 SetTarget 仍在 submit 时立即执行（既有 live 语义）。
        let targets = std::mem::take(&mut self.pending_callback_targets);
        for (instrument_id, (instrument, ratio)) in targets {
            self.submit_target(&instrument_id, &instrument, ratio, core)?;
        }
        // 不能调用 `apply_effective_targets`：否则内核撮合引擎会再合成一次成交。
        Ok(Vec::new())
    }

    fn submit_from_callback(
        &mut self,
        intent: OrderIntent,
        core: &mut KernelCore,
        ctx: &HostCtx,
    ) -> Result<Vec<Event>, KernelError> {
        if let OrderIntent::SetTarget {
            instrument_id,
            instrument,
            target_ratio,
        } = &intent
        {
            // 与 submit 相同的品种登记与风控；通过后只暂存，不下单。
            self.tracked_instruments
                .insert(instrument_id.clone(), instrument.clone());
            self.risk
                .check(&intent, ctx)
                .map_err(|reason| KernelError::Sink(format!("risk rejected: {reason}")))?;
            self.pending_callback_targets
                .insert(instrument_id.clone(), (instrument.clone(), *target_ratio));
            return Ok(Vec::new());
        }
        self.submit(intent, core, ctx)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn strategy_positions(&self) -> Option<HashMap<String, f64>> {
        Some(
            self.tracked_instruments
                .keys()
                .map(|instrument_id| (instrument_id.clone(), self.position(instrument_id)))
                .collect(),
        )
    }

    fn strategy_last_prices(&self) -> Option<HashMap<String, f64>> {
        Some(self.last_price.clone())
    }
}

/// `f64` → `Decimal`（NaN / 溢出直接报错，不做静默截断）
///
/// 用 `from_f64`（最短十进制表示）而不是 `from_f64_retain`：交易所的
/// LOT_SIZE / PRICE_FILTER 按十进制字符串校验，`from_f64_retain` 会把 f64 的
/// 二进制尾差展开成 `0.0001000000000000000047…` 这样的数量，必然被判非法。
fn to_decimal(value: f64) -> Result<Decimal, KernelError> {
    Decimal::from_f64(value).ok_or_else(|| KernelError::Sink(format!("非法数量/价格: {value}")))
}

/// 纳秒时间戳 → `chrono::DateTime<Utc>`（OMS `Fill` 的时间字段）
fn to_utc(timestamp: Timestamp) -> DateTime<Utc> {
    DateTime::from_timestamp_nanos(timestamp.nanos)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axon_core::market::Side as CoreSide;
    use axon_core::types::{SpotInstrument, Symbol};
    use axon_kernel::{HostCtx, KernelConfig, OrderSpec};

    use super::*;

    /// 网关收到的一次下单（只留断言需要的字段）
    #[derive(Debug, Clone)]
    struct Placed {
        idempotency_key: Option<String>,
        side: OmsSide,
        quantity: Decimal,
    }

    struct MockGateway {
        placed: Arc<Mutex<Vec<Placed>>>,
        updates: Arc<Mutex<Vec<VenueUpdate>>>,
        /// `shutdown` 收尾时撤掉的 OMS 订单号
        cancelled: Arc<Mutex<Vec<OmsOrderId>>>,
        /// `shutdown` 是否调用过 `disconnect`
        disconnected: Arc<Mutex<bool>>,
        /// 前 N 次 `place` 返回错误（模拟传输超时）
        fail_remaining: usize,
        venue_seq: usize,
    }

    impl LiveOrderGateway for MockGateway {
        fn place(&mut self, order: &OmsOrder) -> Result<GatewayAck, String> {
            self.placed.lock().unwrap().push(Placed {
                idempotency_key: order.idempotency_key.clone(),
                side: order.side,
                quantity: order.quantity,
            });
            if self.fail_remaining > 0 {
                self.fail_remaining -= 1;
                return Err("mock: 传输超时".to_string());
            }
            self.venue_seq += 1;
            Ok(GatewayAck {
                venue_order_id: format!("venue-{}", self.venue_seq),
                status: OmsOrderStatus::Acknowledged,
            })
        }

        fn cancel(&mut self, id: &OmsOrderId) -> Result<(), String> {
            self.cancelled.lock().unwrap().push(*id);
            Ok(())
        }

        fn poll_updates(&mut self) -> Result<Vec<VenueUpdate>, String> {
            Ok(std::mem::take(&mut *self.updates.lock().unwrap()))
        }

        fn disconnect(&mut self) -> Result<(), String> {
            *self.disconnected.lock().unwrap() = true;
            Ok(())
        }
    }

    struct DenyAllRisk;

    impl RiskCheck for DenyAllRisk {
        fn check(&mut self, _intent: &OrderIntent, _ctx: &HostCtx) -> Result<(), String> {
            Err("单笔限额超限".to_string())
        }
    }

    /// mock 网关 + 测试需要观察的共享句柄
    struct MockHandles {
        gateway: Box<dyn LiveOrderGateway>,
        placed: Arc<Mutex<Vec<Placed>>>,
        updates: Arc<Mutex<Vec<VenueUpdate>>>,
        cancelled: Arc<Mutex<Vec<OmsOrderId>>>,
        disconnected: Arc<Mutex<bool>>,
    }

    fn mock(fail_remaining: usize) -> MockHandles {
        let placed = Arc::new(Mutex::new(Vec::new()));
        let updates = Arc::new(Mutex::new(Vec::new()));
        let cancelled = Arc::new(Mutex::new(Vec::new()));
        let disconnected = Arc::new(Mutex::new(false));
        let gateway = MockGateway {
            placed: placed.clone(),
            updates: updates.clone(),
            cancelled: cancelled.clone(),
            disconnected: disconnected.clone(),
            fail_remaining,
            venue_seq: 0,
        };
        MockHandles {
            gateway: Box::new(gateway),
            placed,
            updates,
            cancelled,
            disconnected,
        }
    }

    fn btc() -> Instrument {
        Instrument::Spot(SpotInstrument {
            base: Symbol::from("BTC"),
            quote: Symbol::from("USDT"),
        })
    }

    fn spec(side: CoreSide, quantity: f64) -> OrderSpec {
        let instrument = btc();
        OrderSpec {
            instrument_id: instrument.legacy_routing_id(),
            instrument,
            side,
            quantity: Quantity::from_f64(quantity),
            price: Some(Price::from_f64(100.0)),
        }
    }

    fn core(initial_cash: f64) -> KernelCore {
        KernelCore::new(&KernelConfig {
            initial_cash,
            ..KernelConfig::default()
        })
    }

    fn filled_update(oms_id: OmsOrderId, trade_id: &str, quantity: Decimal) -> VenueUpdate {
        VenueUpdate {
            order_id: oms_id,
            status: OmsOrderStatus::Filled {
                filled_qty: quantity,
                avg_price: Decimal::from(100u32),
            },
            fill_quantity: quantity,
            fill_price: Decimal::from(100u32),
            fee: Decimal::ZERO,
            trade_id: Some(trade_id.to_string()),
            timestamp: Timestamp::from_nanos(1_000),
        }
    }

    /// 1) 幂等：首次下单失败后复用同一幂等键重试，OMS 只留一笔订单
    #[test]
    fn test_place_retry_reuses_idempotency_key() {
        let MockHandles {
            gateway, placed, ..
        } = mock(1);
        let mut sink = LiveSink::new(gateway, Decimal::from(1_000_000u32));
        let mut core = core(10_000.0);

        sink.submit(
            OrderIntent::Submit(spec(CoreSide::Buy, 1.0)),
            &mut core,
            &HostCtx::default(),
        )
        .expect("重试后应成功");

        let placed = placed.lock().unwrap();
        assert_eq!(placed.len(), 2, "首次失败后必须重试一次");
        assert_eq!(
            placed[0].idempotency_key, placed[1].idempotency_key,
            "重试必须复用同一个幂等键"
        );
        assert!(placed[0].idempotency_key.is_some());
        assert_eq!(sink.oms.history_count(), 1, "重试不得产生第二笔 OMS 订单");
        assert_eq!(sink.orders.len(), 1);
    }

    #[test]
    fn same_raw_symbol_different_venues_keep_fill_positions_isolated() {
        let MockHandles {
            gateway, updates, ..
        } = mock(0);
        let mut sink = LiveSink::new(gateway, Decimal::from(1_000_000u32));
        let mut core = core(100_000.0);

        for (index, (id, quantity)) in [
            ("BTCUSDT.BINANCE", Decimal::from(2u32)),
            ("BTCUSDT.OKX", Decimal::from(3u32)),
        ]
        .into_iter()
        .enumerate()
        {
            let mut order_spec = spec(CoreSide::Buy, 5.0);
            order_spec.instrument_id = id.to_string();
            sink.submit(
                OrderIntent::Submit(order_spec),
                &mut core,
                &HostCtx::default(),
            )
            .expect("下单应成功");
            let oms_id = *sink
                .oms
                .snapshot()
                .order_history
                .iter()
                .find(|record| record.order.instrument_id == id)
                .map(|record| &record.order.id)
                .expect("应有对应 OMS 订单");
            updates.lock().unwrap().push(filled_update(
                oms_id,
                &format!("trade-{index}"),
                quantity,
            ));
        }

        let events = sink.poll().expect("poll 不应失败");
        assert_eq!(events.len(), 2, "两笔回报都应产生 Fill 事件");
        let mut fill_ids: Vec<_> = sink
            .oms
            .snapshot()
            .order_history
            .iter()
            .flat_map(|record| record.fills.iter())
            .map(|fill| fill.instrument_id.clone())
            .collect();
        fill_ids.sort();
        assert_eq!(fill_ids, ["BTCUSDT.BINANCE", "BTCUSDT.OKX"]);

        let positions = sink.oms.snapshot_positions();
        let position_quantity = |id: &str| {
            positions
                .iter()
                .find(|position| position.instrument_id == id)
                .and_then(|position| position.quantity.to_f64())
                .unwrap_or(0.0)
        };
        assert_eq!(position_quantity("BTCUSDT.BINANCE"), 2.0);
        assert_eq!(position_quantity("BTCUSDT.OKX"), 3.0);
    }

    /// 2) 重复 `trade_id` 回报：OMS 只记账一次，只回流一条 Fill
    #[test]
    fn test_duplicate_trade_id_booked_once() {
        let MockHandles {
            gateway, updates, ..
        } = mock(0);
        let mut sink = LiveSink::new(gateway, Decimal::from(1_000_000u32));
        let mut core = core(10_000.0);
        sink.submit(
            OrderIntent::Submit(spec(CoreSide::Buy, 5.0)),
            &mut core,
            &HostCtx::default(),
        )
        .expect("下单应成功");
        let oms_id = *sink.orders.keys().next().expect("应有订单");
        let kernel_id = sink.orders.get(&oms_id).expect("订单元数据").kernel_id;
        let (instrument_id, instrument, side) = sink
            .order_metadata(kernel_id)
            .expect("外部成交必须能按内核订单号归因");
        assert_eq!(instrument_id, btc().legacy_routing_id());
        assert_eq!(instrument, btc());
        assert_eq!(side, axon_core::market::Side::Buy);

        let update = filled_update(oms_id, "trade-1", Decimal::from(5u32));
        updates.lock().unwrap().push(update.clone());
        updates.lock().unwrap().push(update);

        let events = sink.poll().expect("poll 不应失败");

        assert_eq!(events.len(), 1, "重复回报只能产出一条 Fill");
        assert!(matches!(events[0], Event::Fill(_)));
        assert_eq!(core.fills_len(), 0, "live 外部回报不写账务成交明细");
        assert_eq!(
            sink.oms.snapshot().order_history[0].fills.len(),
            1,
            "OMS 必须只记账一次"
        );
        assert_eq!(sink.position(&btc().legacy_routing_id()), 5.0);
    }

    /// 3) 非法状态迁移（Filled → Submitted，等价于 Filled → Pending）：
    ///    拒绝、不 panic，OMS 状态保持不变
    #[test]
    fn test_invalid_transition_is_rejected() {
        let MockHandles {
            gateway, updates, ..
        } = mock(0);
        let mut sink = LiveSink::new(gateway, Decimal::from(1_000_000u32));
        let mut core = core(10_000.0);
        sink.submit(
            OrderIntent::Submit(spec(CoreSide::Buy, 5.0)),
            &mut core,
            &HostCtx::default(),
        )
        .expect("下单应成功");
        let oms_id = *sink.orders.keys().next().expect("应有订单");

        updates
            .lock()
            .unwrap()
            .push(filled_update(oms_id, "trade-1", Decimal::from(5u32)));
        sink.poll().expect("成交回报应能落账");

        updates.lock().unwrap().push(VenueUpdate {
            order_id: oms_id,
            status: OmsOrderStatus::Submitted,
            fill_quantity: Decimal::ZERO,
            fill_price: Decimal::ZERO,
            fee: Decimal::ZERO,
            trade_id: None,
            timestamp: Timestamp::from_nanos(2_000),
        });
        let events = sink.poll().expect("非法迁移不得打挂主回路");

        assert!(events.is_empty(), "非法迁移不产生事件");
        assert_eq!(
            sink.oms.get_order_status(oms_id),
            Some(OmsOrderStatus::Filled {
                filled_qty: Decimal::from(5u32),
                avg_price: Decimal::from(100u32),
            }),
            "状态机必须停在 Filled"
        );
    }

    /// 4) 重演路径：回报超出重演订单数量时必须扩容入账而非钳制烧结
    #[test]
    fn test_replay_external_expands_overfill() {
        // worker_3 对账事故回归：重演路径回报是首跑真实成交，超出重演订单
        // 数量时必须扩容入账而非钳制烧结，否则重启后持仓/现金对不上交易所。
        let MockHandles { gateway, .. } = mock(0);
        let mut sink = LiveSink::new(gateway, Decimal::from(1_000_000u32));
        let mut core = core(10_000.0);
        sink.submit(
            OrderIntent::Submit(spec(CoreSide::Buy, 5.0)),
            &mut core,
            &HostCtx::default(),
        )
        .expect("下单应成功");
        let oms_id = *sink.orders.keys().next().expect("应有订单");

        // 首跑真实成交 6.0，重演侧订单意图只剩 5.0（journal 不存意图，重演
        // delta 重算偏小）→ 经 journal state 行回放
        let update = filled_update(oms_id, "trade-replay", Decimal::from(6u32));
        let events = sink
            .replay_external(&update.to_journal_state())
            .expect("重演回报应能入账");

        assert!(matches!(events[0], Event::Fill(_)));
        assert_eq!(
            sink.position(&btc().legacy_routing_id()),
            6.0,
            "重演必须全额入账（扩容非钳制）"
        );
        match sink.oms.get_order_status(oms_id) {
            Some(OmsOrderStatus::Filled { filled_qty, .. }) => {
                assert_eq!(filled_qty, Decimal::from(6u32));
            }
            other => panic!("扩容后应 Filled，实际 {other:?}"),
        }
    }

    /// 5) `SetTarget` 差额单：持仓 10、目标 15 → 只下 5
    #[test]
    fn test_set_target_places_only_the_difference() {
        let MockHandles {
            gateway,
            placed,
            updates,
            ..
        } = mock(0);
        let mut sink = LiveSink::new(gateway, Decimal::from(1_000_000u32));
        let mut core = core(15.0);
        core.update_last_price(&btc(), 1.0);

        // 先用一笔成交把影子账本持仓做成 10
        sink.submit(
            OrderIntent::Submit(spec(CoreSide::Buy, 10.0)),
            &mut core,
            &HostCtx::default(),
        )
        .expect("建仓下单应成功");
        let oms_id = *sink.orders.keys().next().expect("应有订单");
        updates.lock().unwrap().push(VenueUpdate {
            order_id: oms_id,
            status: OmsOrderStatus::Filled {
                filled_qty: Decimal::from(10u32),
                avg_price: Decimal::ZERO,
            },
            fill_quantity: Decimal::from(10u32),
            fill_price: Decimal::ZERO,
            fee: Decimal::ZERO,
            trade_id: Some("seed-fill".to_string()),
            timestamp: Timestamp::from_nanos(1_000),
        });
        sink.poll().expect("建仓成交应能落账");
        assert_eq!(sink.position(&btc().legacy_routing_id()), 10.0);

        // 权益 15 / 价格 1 时 ratio=1.0 → 目标 15，差额 5
        sink.submit(
            OrderIntent::SetTarget {
                instrument_id: btc().legacy_routing_id(),
                instrument: btc(),
                target_ratio: 1.0,
            },
            &mut core,
            &HostCtx::default(),
        )
        .expect("目标调仓应成功");

        let placed = placed.lock().unwrap();
        let rebalance = placed.last().expect("应有调仓单");
        assert_eq!(rebalance.quantity, Decimal::from(5u32), "只允许下差额");
        assert_eq!(rebalance.side, OmsSide::Buy);
        assert_eq!(placed.len(), 2, "建仓 1 笔 + 差额 1 笔");
    }

    /// 4b) `SetTarget` 最小名义预检：差额名义价值低于阈值直接跳过（不下单、不报错），
    ///     跨过阈值后放行——防 Binance -4164「notional < 20」必败拒单刷 tick 异常
    #[test]
    fn test_set_target_skips_below_min_notional() {
        let mut core = core(15.0);
        core.update_last_price(&btc(), 1.0);
        let intent = OrderIntent::SetTarget {
            instrument_id: btc().legacy_routing_id(),
            instrument: btc(),
            target_ratio: 1.0,
        };

        // 差额 15（名义 15 USDT）< 阈值 20 → 跳过，网关零调用
        let MockHandles {
            gateway, placed, ..
        } = mock(0);
        let mut sink = LiveSink::new(gateway, Decimal::from(1_000_000u32)).with_min_notional(20.0);
        sink.submit(intent.clone(), &mut core, &HostCtx::default())
            .expect("低于最小名义额应静默跳过而非报错");
        assert!(placed.lock().unwrap().is_empty(), "预检拦截后不得触达网关");

        // 同一意图，阈值降到 10 → 名义 15 跨过阈值，正常下单
        let MockHandles {
            gateway, placed, ..
        } = mock(0);
        let mut sink = LiveSink::new(gateway, Decimal::from(1_000_000u32)).with_min_notional(10.0);
        sink.submit(intent, &mut core, &HostCtx::default())
            .expect("跨过阈值的目标调仓应成功");
        assert_eq!(placed.lock().unwrap().len(), 1, "跨过阈值必须放行");
    }

    /// 5) 风控拒绝 → `submit` 返回 Err，网关一次都没被调用
    #[test]
    fn test_risk_rejection_blocks_gateway() {
        let MockHandles {
            gateway, placed, ..
        } = mock(0);
        let mut sink =
            LiveSink::new(gateway, Decimal::from(1_000_000u32)).with_risk(Box::new(DenyAllRisk));
        let mut core = core(10_000.0);

        let err = sink
            .submit(
                OrderIntent::Submit(spec(CoreSide::Buy, 1.0)),
                &mut core,
                &HostCtx::default(),
            )
            .expect_err("风控拒绝必须返回错误");

        assert!(matches!(err, KernelError::Sink(_)), "错误类型应为 Sink");
        assert!(placed.lock().unwrap().is_empty(), "网关不得被调用");
        assert_eq!(sink.oms.history_count(), 0);
    }

    /// 6) 退出收尾：撤销所有未完成订单并关闭交易所连接
    #[test]
    fn test_shutdown_cancels_active_orders_and_disconnects() {
        let MockHandles {
            gateway,
            cancelled,
            disconnected,
            ..
        } = mock(0);
        let mut sink = LiveSink::new(gateway, Decimal::from(1_000_000u32));
        let mut core = core(10_000.0);
        sink.submit(
            OrderIntent::Submit(spec(CoreSide::Buy, 1.0)),
            &mut core,
            &HostCtx::default(),
        )
        .expect("下单应成功");
        let oms_id = *sink.orders.keys().next().expect("应有订单");

        sink.shutdown().expect("收尾应成功");

        assert_eq!(
            *cancelled.lock().unwrap(),
            vec![oms_id],
            "收尾必须撤销未完成订单"
        );
        assert!(*disconnected.lock().unwrap(), "收尾必须关闭连接");
        assert_eq!(sink.oms.active_count(), 0, "撤单后 OMS 不应留有活动订单");
    }

    /// 7) `f64` → `Decimal` 走最短表示：交易所按十进制字符串校验数量 / 价格
    #[test]
    fn test_to_decimal_uses_shortest_representation() {
        assert_eq!(to_decimal(0.0001).unwrap().to_string(), "0.0001");
        assert_eq!(to_decimal(0.1).unwrap().to_string(), "0.1");
        assert_eq!(to_decimal(50_000.5).unwrap().to_string(), "50000.5");
        assert!(to_decimal(f64::NAN).is_err(), "NaN 必须报错");
    }

    /// 8) ACK 超时兜底经 sink 接线：`poll_staged` 排空通道后对超时订单强拉一次，
    ///    拉到的状态先落 journal 状态行再驱动 OMS——策略侧看到的订单状态 / 持仓
    ///    以交易所为准收敛，且绝不重新下单
    #[test]
    fn test_ack_timeout_fetched_update_converges_oms() {
        use std::sync::atomic::{AtomicI64, Ordering};

        use crate::exchange_gateway::ExchangeGateway;
        use crate::test_support::{FetchOrderReply, mock_session};
        use axon_exchange::types::{
            ExchangeId, OrderId as ExchangeOrderId, OrderStatus as ExchangeOrderStatus,
            OrderUpdate as ExchangeOrderUpdate,
        };

        let (session, handle) = mock_session(ExchangeId::Binance);
        // 可控时钟：下单时刻 1_000_000ms，推进到 +6s 越过 5s 截止时刻
        let now = Arc::new(AtomicI64::new(1_000_000));
        let clock_now = Arc::clone(&now);
        let gateway = ExchangeGateway::shared(session)
            .unwrap()
            .with_clock(Arc::new(move || clock_now.load(Ordering::SeqCst)));
        let mut sink = LiveSink::new(Box::new(gateway), Decimal::from(1_000_000u32));
        let mut core = core(10_000.0);

        sink.submit(
            OrderIntent::Submit(spec(CoreSide::Buy, 5.0)),
            &mut core,
            &HostCtx::default(),
        )
        .expect("下单应成功");
        let oms_id = *sink.orders.keys().next().expect("应有订单");
        assert_eq!(
            sink.oms().get_order_status(oms_id),
            Some(OmsOrderStatus::Acknowledged),
            "下单后本地停在「已确认」等待回报"
        );

        // REST 查到的终态行：已成交 5 张，不带均价 / 成交号（与 Binance GET /order 同形）
        handle.state().fetch_order_reply = FetchOrderReply::Found(ExchangeOrderUpdate {
            order_id: "venue-1".into(),
            client_order_id: ExchangeOrderId(oms_id.0),
            status: ExchangeOrderStatus::Filled {
                filled_qty: Decimal::from(5),
                avg_price: Decimal::ZERO,
            },
            filled_qty: Decimal::from(5),
            avg_price: None,
            fee: Decimal::ZERO,
            trade_id: None,
            timestamp_ms: 1_006_000,
        });
        now.store(1_006_000, Ordering::SeqCst);

        // 两段式：先拉取入队（供 journal 落状态行），再应用
        sink.poll_staged().expect("拉取不应失败");
        assert_eq!(
            sink.take_update_states().len(),
            1,
            "兜底拉到的回报必须先进 journal 状态行（已应用必然已落盘）"
        );
        let events = sink.apply_staged().expect("应用不应失败");
        assert_eq!(events.len(), 1);
        assert!(
            matches!(events[0], Event::Fill(_)),
            "终态成交应回流 Fill 事件"
        );

        assert_eq!(
            sink.position(&btc().legacy_routing_id()),
            5.0,
            "影子持仓应收敛到交易所成交量"
        );
        match sink.oms().get_order_status(oms_id) {
            Some(OmsOrderStatus::Filled { filled_qty, .. }) => {
                assert_eq!(filled_qty, Decimal::from(5));
            }
            other => panic!("订单应收敛到 Filled，实际 {other:?}"),
        }
        assert_eq!(handle.state().fetch_order_calls.len(), 1);
        assert_eq!(
            handle.state().sent_orders.len(),
            1,
            "兜底只做状态收敛，不得重新下单"
        );
    }
}
