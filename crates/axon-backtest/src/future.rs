//! 到期线性期货的逐合约独立账本。
//!
//! 与加密永续的关键区别：
//! - 开仓不支付名义价值，保证金只占用、不从 cash 重复扣除；
//! - 每日按官方 settle 把相对上一结算基准的盈亏划入 cash；
//! - 原始开仓价只用于交易归因，平仓现金使用上一结算基准，避免重复计利；
//! - 今昨仓按开仓交易日 FIFO 分配，分别计算平今/平昨费用。

use std::collections::BTreeMap;

use axon_core::market::Side;
use axon_core::types::FutureInstrument;
use serde::{Deserialize, Serialize};

/// 期货订单守门拒绝原因。`code()` 是跨 Rust/Python 的稳定统计键，
/// 展示文案只进入日志，不能用于上游聚合。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FutureOrderError {
    /// 合约未注册独立账本。
    UnknownInstrument(String),
    /// 数量不是正数或整数手。
    InvalidQuantity(String),
    /// 限价不是合法的最小变动价位整数倍。
    InvalidPriceTick(String),
    /// 已交割或超过最后交易日。
    Expired(String),
    /// 最后交易日试图开仓、加仓或反手。
    LastTradeOpen(String),
    /// 穿仓冻结后试图开仓。
    Ruined(String),
    /// 压力成交价或最新 bar 价下保证金不足。
    InsufficientMargin(String),
}

impl FutureOrderError {
    /// 稳定的机器可读原因码。
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnknownInstrument(_) => "unknown_instrument",
            Self::InvalidQuantity(_) => "invalid_quantity",
            Self::InvalidPriceTick(_) => "invalid_price_tick",
            Self::Expired(_) => "expired",
            Self::LastTradeOpen(_) => "last_trade_open",
            Self::Ruined(_) => "ruined",
            Self::InsufficientMargin(_) => "insufficient_margin",
        }
    }
}

impl std::fmt::Display for FutureOrderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownInstrument(message)
            | Self::InvalidQuantity(message)
            | Self::InvalidPriceTick(message)
            | Self::Expired(message)
            | Self::LastTradeOpen(message)
            | Self::Ruined(message)
            | Self::InsufficientMargin(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for FutureOrderError {}

/// 固定期货费用与保证金假设。整段回测不变，不代表历史真实费率。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FutureAccountConfig {
    /// 初始/维持保证金占用率（首轮两者可相同）。
    pub margin_rate: f64,
    /// 触发日终强平的维持保证金率。
    pub maintenance_margin_rate: f64,
    /// 开仓费率，按成交价 × 手数 × multiplier 计。
    pub open_fee_rate: f64,
    /// 平昨费率。
    pub close_fee_rate: f64,
    /// 平今费率。
    pub close_today_fee_rate: f64,
    /// 现金交割费率。
    pub delivery_fee_rate: f64,
}

impl Default for FutureAccountConfig {
    fn default() -> Self {
        Self {
            margin_rate: 0.1,
            maintenance_margin_rate: 0.1,
            open_fee_rate: 0.0,
            close_fee_rate: 0.0,
            close_today_fee_rate: 0.0,
            delivery_fee_rate: 0.0,
        }
    }
}

/// 每日无负债结算流水。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FutureSettlementEvent {
    /// 完整合约 ID。
    pub instrument_id: String,
    /// 交易日。
    pub trade_date: String,
    /// 官方结算价，绝不能用 close 替代。
    pub settle_price: f64,
    /// 本次结算的现金划转；正为收入、负为支出。
    pub cash_delta: f64,
    /// 结算后的持仓手数（带方向）。
    pub position: f64,
    /// 结算后的占用保证金。
    pub margin_occupied: f64,
    /// 结算后的账户权益。
    pub equity: f64,
}

/// 日终强平或现金交割事件。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FutureRiskEvent {
    /// 完整合约 ID。
    pub instrument_id: String,
    /// `liquidation` / `delivery`。
    pub event_type: String,
    /// 交易日。
    pub trade_date: String,
    /// 强平判定价或官方交割价。
    pub price: f64,
    /// 强制平仓手数（正数）。
    pub quantity: f64,
    /// 本次费用。
    pub fee: f64,
    /// 事件后的带符号持仓。
    pub position_after: f64,
    /// 事件后的账户权益。
    pub equity_after: f64,
    /// 强平原因；交割固定为 `last_trade_date_settle`。
    pub reason: String,
    /// 强平/交割后是否穿仓。
    pub ruined: bool,
    /// 对应审计成交的 fill_id。
    pub fill_id: Option<u32>,
}

/// 一笔成交在期货账本中的结果。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FutureFillOutcome {
    /// 本轮平仓中属于昨仓的手数。
    pub close_yesterday_qty: f64,
    /// 本轮平仓中属于今仓的手数。
    pub close_today_qty: f64,
    /// 按各今昨仓分配分别四舍五入后的费用。
    pub fee: f64,
    /// 相对上一结算基准的平仓现金差额（不含费用）。
    pub settlement_cash_delta: f64,
    /// 相对原始开仓价的交易归因盈亏。
    pub realized_trade_pnl: f64,
}

#[derive(Debug, Clone, PartialEq)]
struct FutureLot {
    qty: f64,
    direction: f64,
    entry_price: f64,
    settlement_basis: f64,
    open_trade_date: String,
}

/// 单合约账本；QuantCell 的 per_symbol 模式为每个 ID 创建独立实例。
#[derive(Debug, Clone)]
pub struct FutureAccount {
    spec: FutureInstrument,
    margin_rate: f64,
    cash: f64,
    lots: Vec<FutureLot>,
    realized_trade_pnl: f64,
    realized_close_settlement_pnl: f64,
    daily_settlement_pnl: f64,
    total_fees: f64,
    last_settle: Option<f64>,
    last_trade_date: Option<String>,
    settled_dates: std::collections::BTreeSet<String>,
    delivered: bool,
    ruined: bool,
}

impl FutureAccount {
    fn new(spec: FutureInstrument, margin_rate: f64, initial_cash: f64) -> Self {
        Self {
            spec,
            margin_rate,
            cash: initial_cash,
            lots: Vec::new(),
            realized_trade_pnl: 0.0,
            realized_close_settlement_pnl: 0.0,
            daily_settlement_pnl: 0.0,
            total_fees: 0.0,
            last_settle: None,
            last_trade_date: None,
            settled_dates: std::collections::BTreeSet::new(),
            delivered: false,
            ruined: false,
        }
    }

    /// 当前带符号持仓手数。
    pub fn position(&self) -> f64 {
        self.lots.iter().map(|lot| lot.direction * lot.qty).sum()
    }

    /// 当前现金；保证金占用已包含在权益中，不在这里重复扣除。
    pub fn cash(&self) -> f64 {
        self.cash
    }

    /// 原始开仓价口径的累计平仓盈亏，仅用于交易归因。
    pub fn realized_trade_pnl(&self) -> f64 {
        self.realized_trade_pnl
    }

    /// 每日结算累计现金盈亏（只含已执行的日终 settle）。
    pub fn daily_settlement_pnl(&self) -> f64 {
        self.daily_settlement_pnl
    }

    /// 平仓相对上一结算基准的累计现金盈亏。
    pub fn realized_close_settlement_pnl(&self) -> f64 {
        self.realized_close_settlement_pnl
    }

    /// 交易费用累计。
    pub fn total_fees(&self) -> f64 {
        self.total_fees
    }

    /// 穿仓后冻结开仓，只允许减仓。
    pub fn is_ruined(&self) -> bool {
        self.ruined
    }

    /// 自最近一次日终结算起的浮动盈亏。
    pub fn unrealized_since_settle(&self, mark: f64) -> f64 {
        self.lots
            .iter()
            .map(|lot| {
                (mark - lot.settlement_basis) * lot.qty * lot.direction * self.spec.multiplier
            })
            .sum()
    }

    /// 账户权益 = 现金 + 自上次结算起的浮盈亏。
    pub fn equity(&self, mark: f64) -> f64 {
        self.cash + self.unrealized_since_settle(mark)
    }

    /// 按判定价计算占用保证金。
    pub fn margin(&self, mark: f64) -> f64 {
        self.position().abs() * mark * self.spec.multiplier * self.margin_rate
    }

    /// 可用保证金。
    pub fn available(&self, mark: f64) -> f64 {
        self.equity(mark) - self.margin(mark)
    }

    /// 截至当前的总结算盈亏；与 realized_trade_pnl 不可直接相加。
    pub fn settlement_pnl(&self) -> f64 {
        self.realized_close_settlement_pnl + self.daily_settlement_pnl
    }

    /// 官方合约规格。
    pub fn spec(&self) -> &FutureInstrument {
        &self.spec
    }

    /// 最后交易日（官方参数，禁止从合约年月推导）。
    pub fn last_trade_date(&self) -> &str {
        &self.spec.last_trade_date
    }

    /// 是否已完成现金交割。
    pub fn is_delivered(&self) -> bool {
        self.delivered
    }

    /// 指定交易日是否已完成日终结算。
    pub fn is_settled_on(&self, trade_date: &str) -> bool {
        self.settled_dates.contains(trade_date)
    }

    /// 当前持仓的原始开仓均价（仅用于旧持仓快照/交易归因展示）。
    pub fn average_entry_price(&self) -> f64 {
        let qty: f64 = self.lots.iter().map(|lot| lot.qty).sum();
        if qty <= 1e-12 {
            0.0
        } else {
            self.lots
                .iter()
                .map(|lot| lot.entry_price * lot.qty)
                .sum::<f64>()
                / qty
        }
    }
}

/// instrument_id → 独立合约账本。
#[derive(Debug, Clone)]
pub struct FutureLedger {
    config: FutureAccountConfig,
    accounts: BTreeMap<String, FutureAccount>,
    settlement_events: Vec<FutureSettlementEvent>,
}

impl FutureLedger {
    /// 创建空账本；每个 ID 必须显式注册，禁止用默认乘数 1 放行。
    pub fn new(config: FutureAccountConfig) -> Self {
        Self {
            config,
            accounts: BTreeMap::new(),
            settlement_events: Vec::new(),
        }
    }

    /// 注册独立资金池合约。
    pub fn register(
        &mut self,
        instrument_id: &str,
        spec: &FutureInstrument,
        initial_cash: f64,
    ) -> Result<(), String> {
        if instrument_id.trim().is_empty()
            || !initial_cash.is_finite()
            || initial_cash < 0.0
            || !spec.multiplier.is_finite()
            || spec.multiplier <= 0.0
            || !spec.lot_size.is_finite()
            || spec.lot_size <= 0.0
            || !spec.price_tick.is_finite()
            || spec.price_tick <= 0.0
        {
            return Err(format!("{instrument_id} 的期货规格或初始资金非法"));
        }
        if !(0.0..=1.0).contains(&self.config.margin_rate)
            || !(0.0..=1.0).contains(&self.config.maintenance_margin_rate)
        {
            return Err("期货保证金率必须位于 [0, 1]".to_string());
        }
        if self.accounts.contains_key(instrument_id) {
            return Err(format!("{instrument_id} 重复注册期货账本"));
        }
        self.accounts.insert(
            instrument_id.to_string(),
            FutureAccount::new(spec.clone(), self.config.margin_rate, initial_cash),
        );
        Ok(())
    }

    /// 读取账户。
    pub fn account(&self, instrument_id: &str) -> Option<&FutureAccount> {
        self.accounts.get(instrument_id)
    }

    /// 全部结算流水。
    pub fn settlement_events(&self) -> &[FutureSettlementEvent] {
        &self.settlement_events
    }

    /// 校验显式订单的正整数手与限价价位。市价单没有委托价，不做 tick 检查；
    /// 成交价可能含撮合滑点，不能反过来要求落在 tick 网格上。
    pub fn validate_order(
        &self,
        instrument_id: &str,
        quantity: f64,
        limit_price: Option<f64>,
    ) -> Result<(), String> {
        self.validate_order_with_reason(instrument_id, quantity, limit_price)
            .map_err(|error| error.to_string())
    }

    /// 引擎守门使用结构化原因码；公开校验方法继续保持 String 错误契约。
    pub(crate) fn validate_order_with_reason(
        &self,
        instrument_id: &str,
        quantity: f64,
        limit_price: Option<f64>,
    ) -> Result<(), FutureOrderError> {
        let account = self.accounts.get(instrument_id).ok_or_else(|| {
            FutureOrderError::UnknownInstrument(format!("{instrument_id} 未注册期货账本"))
        })?;
        let lot_count = quantity / account.spec.lot_size;
        if !quantity.is_finite() || quantity <= 0.0 || (lot_count - lot_count.round()).abs() > 1e-9
        {
            return Err(FutureOrderError::InvalidQuantity(format!(
                "{instrument_id} 期货订单数量必须是整手，收到 {quantity}"
            )));
        }
        if let Some(price) = limit_price {
            let ticks = price / account.spec.price_tick;
            if !price.is_finite() || price <= 0.0 || (ticks - ticks.round()).abs() > 1e-9 {
                return Err(FutureOrderError::InvalidPriceTick(format!(
                    "{instrument_id} 委托价 {price} 不符合最小变动价位 {}",
                    account.spec.price_tick
                )));
            }
        }
        Ok(())
    }

    /// 按给定虚拟持仓检查一张委托的保证金。
    ///
    /// 调用方按到达顺序把在途订单作用于同一虚拟持仓，避免多张反向订单
    /// 都被误判为“纯平仓”。纯减仓始终放行；反手只对超过旧仓的新仓收
    /// 保证金。这里不修改账本，实际 FIFO/费用仍由成交路径处理。
    // 全部是同一张委托的标量属性，拆结构体只会增加一层转发样板。
    #[allow(clippy::too_many_arguments)]
    pub fn check_order_at_position(
        &self,
        instrument_id: &str,
        side: Side,
        price: f64,
        quantity: f64,
        position: f64,
        equity: f64,
        trade_date: &str,
    ) -> Result<f64, String> {
        self.check_order_at_position_with_reason(
            instrument_id,
            side,
            price,
            quantity,
            position,
            equity,
            trade_date,
        )
        .map_err(|error| error.to_string())
    }

    /// 引擎压力序列需要按原因码聚合，因此保留类型化内部入口。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn check_order_at_position_with_reason(
        &self,
        instrument_id: &str,
        side: Side,
        price: f64,
        quantity: f64,
        position: f64,
        equity: f64,
        trade_date: &str,
    ) -> Result<f64, FutureOrderError> {
        let account = self.accounts.get(instrument_id).ok_or_else(|| {
            FutureOrderError::UnknownInstrument(format!("{instrument_id} 未注册期货账本"))
        })?;
        if account.delivered || trade_date > account.spec.last_trade_date.as_str() {
            return Err(FutureOrderError::Expired(format!(
                "{instrument_id} 已到期交割，不再接受交易"
            )));
        }
        let signed = if side == Side::Buy {
            quantity
        } else {
            -quantity
        };
        let closing = position != 0.0 && position.signum() != signed.signum();
        let opens = !closing || signed.abs() > position.abs();
        if trade_date == account.spec.last_trade_date.as_str() && opens {
            return Err(FutureOrderError::LastTradeOpen(format!(
                "{instrument_id} 最后交易日只允许平仓，禁止新开仓/反手"
            )));
        }
        if account.ruined && opens {
            return Err(FutureOrderError::Ruined(format!(
                "{instrument_id} 已穿仓冻结，只允许减仓"
            )));
        }
        let rate = if closing {
            self.config
                .close_fee_rate
                .max(self.config.close_today_fee_rate)
        } else {
            self.config.open_fee_rate
        };
        let estimated_fee = price * quantity * account.spec.multiplier * rate;
        if !opens {
            // 纯减仓释放保证金。即使费用可能导致穿仓，也必须允许成交，
            // 否则账户会被“平仓费 > 可用保证金”永久锁死。
            return Ok(estimated_fee);
        }
        // 反手时旧仓先释放，只对超过旧仓的新仓收保证金。权益由调用方按
        // 最坏成交价累计浮动盈亏和费用，不能再重复扣现有保证金。
        let new_position = position + signed;
        let projected_margin =
            new_position.abs() * price * account.spec.multiplier * self.config.margin_rate;
        if projected_margin + estimated_fee > equity + 1e-6 {
            return Err(FutureOrderError::InsufficientMargin(format!(
                "{instrument_id} 可用保证金不足：预计保证金 {projected_margin:.2} + 费用 {estimated_fee:.2} > 压力后权益 {equity:.2}"
            )));
        }
        Ok(estimated_fee)
    }

    /// 记录一笔已成交订单并更新 FIFO 批次。调用方必须先完成保证金预检。
    pub fn apply_fill(
        &mut self,
        instrument_id: &str,
        side: Side,
        price: f64,
        quantity: f64,
        trade_date: &str,
    ) -> Result<FutureFillOutcome, String> {
        self.apply_fill_with_fee_mode(instrument_id, side, price, quantity, trade_date, false)
    }

    /// `delivery=true` 只用于最后交易日的内部现金交割：交割手续费替代
    /// 本轮所有平仓费率，避免先收 close 再回补导致通用费用审计不一致。
    pub fn apply_fill_with_fee_mode(
        &mut self,
        instrument_id: &str,
        side: Side,
        price: f64,
        quantity: f64,
        trade_date: &str,
        delivery: bool,
    ) -> Result<FutureFillOutcome, String> {
        self.validate_order(instrument_id, quantity, None)
            .map_err(|error| error.to_string())?;
        if !price.is_finite() || price <= 0.0 {
            return Err(format!("{instrument_id} 成交价非法: {price}"));
        }
        if self.accounts[instrument_id].delivered {
            return Err(format!("{instrument_id} 已完成交割，禁止再成交"));
        }
        let multiplier = self.accounts[instrument_id].spec.multiplier;
        let last_trade_date = self.accounts[instrument_id].spec.last_trade_date.clone();
        let current_position = self.accounts[instrument_id].position();
        let signed = if side == Side::Buy {
            quantity
        } else {
            -quantity
        };
        if trade_date > last_trade_date.as_str() {
            return Err(format!("{instrument_id} 在最后交易日之后仍尝试成交"));
        }
        let closes_position = current_position != 0.0
            && current_position.signum() != signed.signum()
            && signed.abs() <= current_position.abs();
        if !delivery && trade_date == last_trade_date && !closes_position {
            return Err(format!(
                "{instrument_id} 最后交易日只允许纯减仓，禁止开仓、加仓或反手"
            ));
        }
        if self.accounts[instrument_id].ruined && !closes_position {
            return Err(format!("{instrument_id} 已穿仓，只允许纯减仓"));
        }
        let mut outcome = FutureFillOutcome::default();
        let mut remaining = quantity;

        {
            let account = self.accounts.get_mut(instrument_id).expect("前面已注册");
            account.last_trade_date = Some(trade_date.to_string());

            // 先平反向批次，严格 FIFO。
            while remaining > 1e-12 && !account.lots.is_empty() {
                let current_direction = account.lots[0].direction;
                if current_direction == signed.signum() {
                    break;
                }
                let close_qty = remaining.min(account.lots[0].qty);
                let lot = &mut account.lots[0];
                let is_today = lot.open_trade_date == trade_date;
                let rate = if delivery {
                    self.config.delivery_fee_rate
                } else if is_today {
                    self.config.close_today_fee_rate
                } else {
                    self.config.close_fee_rate
                };
                let fee = round_money(price * close_qty * multiplier * rate);
                let settlement_delta =
                    (price - lot.settlement_basis) * close_qty * current_direction * multiplier;
                let trade_pnl =
                    (price - lot.entry_price) * close_qty * current_direction * multiplier;

                outcome.fee += fee;
                outcome.settlement_cash_delta += settlement_delta;
                outcome.realized_trade_pnl += trade_pnl;
                if is_today {
                    outcome.close_today_qty += close_qty;
                } else {
                    outcome.close_yesterday_qty += close_qty;
                }
                account.cash += settlement_delta - fee;
                account.realized_close_settlement_pnl += settlement_delta;
                account.realized_trade_pnl += trade_pnl;
                account.total_fees += fee;

                lot.qty -= close_qty;
                remaining -= close_qty;
                if lot.qty <= 1e-12 {
                    account.lots.remove(0);
                }
            }

            // 剩余数量是同向开仓（包括反手后的新仓）。
            if remaining > 1e-12 {
                let fee = round_money(price * remaining * multiplier * self.config.open_fee_rate);
                outcome.fee += fee;
                account.cash -= fee;
                account.total_fees += fee;
                account.lots.push(FutureLot {
                    qty: remaining,
                    direction: signed.signum(),
                    entry_price: price,
                    settlement_basis: price,
                    open_trade_date: trade_date.to_string(),
                });
            }
        }

        if let Some(account) = self.accounts.get_mut(instrument_id) {
            account.ruined = account.equity(price) <= 0.0;
        }
        Ok(outcome)
    }

    /// 日终按官方 settle 结算全部剩余批次，并把基准重置为 settle。
    pub fn settle(
        &mut self,
        instrument_id: &str,
        settle_price: f64,
        trade_date: &str,
        _timestamp_ns: i64,
    ) -> Result<FutureSettlementEvent, String> {
        if !settle_price.is_finite() || settle_price <= 0.0 {
            return Err(format!(
                "{instrument_id} 缺少合法官方 settle，禁止用 close 替代: {settle_price}"
            ));
        }
        let rate = self.config.margin_rate;
        let account = self
            .accounts
            .get_mut(instrument_id)
            .ok_or_else(|| format!("{instrument_id} 未注册期货账本"))?;
        if account.delivered {
            return Err(format!("{instrument_id} 已交割，不能重复日终结算"));
        }
        if account.settled_dates.contains(trade_date) {
            return Err(format!(
                "{instrument_id} {trade_date} 已完成日终结算，禁止重复划转"
            ));
        }
        if trade_date > account.spec.last_trade_date.as_str() {
            return Err(format!("{instrument_id} 在最后交易日之后仍收到行情/结算"));
        }
        let mut cash_delta = 0.0;
        for lot in &mut account.lots {
            let delta = (settle_price - lot.settlement_basis)
                * lot.qty
                * lot.direction
                * account.spec.multiplier;
            cash_delta += delta;
            lot.settlement_basis = settle_price;
        }
        account.cash += cash_delta;
        account.daily_settlement_pnl += cash_delta;
        account.last_settle = Some(settle_price);
        account.last_trade_date = Some(trade_date.to_string());
        account.settled_dates.insert(trade_date.to_string());
        let position = account.position();
        let equity = account.equity(settle_price);
        let margin = position.abs() * settle_price * account.spec.multiplier * rate;
        account.ruined = equity <= 0.0;
        let event = FutureSettlementEvent {
            instrument_id: instrument_id.to_string(),
            trade_date: trade_date.to_string(),
            settle_price,
            cash_delta,
            position,
            margin_occupied: margin,
            equity,
        };
        self.settlement_events.push(event.clone());
        Ok(event)
    }

    /// 日终风险检查：权益低于维持保证金时返回需要减仓的手数（整数手）。
    pub fn required_liquidation_qty(&self, instrument_id: &str, mark: f64) -> f64 {
        let Some(account) = self.accounts.get(instrument_id) else {
            return 0.0;
        };
        let position = account.position();
        if position.abs() <= 1e-12 {
            return 0.0;
        }
        let equity = account.equity(mark);
        let maintenance =
            position.abs() * mark * account.spec.multiplier * self.config.maintenance_margin_rate;
        if equity > 0.0 && equity >= maintenance {
            return 0.0;
        }
        if equity <= 0.0 {
            return position.abs();
        }
        // 同一判定价下，平仓只是把浮盈亏转成现金，总权益不随减仓改变；
        // 因此可保留手数由 equity / (mark × mult × maintenance_rate) 给出。
        // 需要减去的是“超出可保留手数”的部分，而不是直接返回可保留手数。
        let allowed = (equity
            / (mark * account.spec.multiplier * self.config.maintenance_margin_rate))
            .floor();
        (position.abs() - allowed.max(0.0)).ceil().max(0.0)
    }

    /// 开仓前检查；`trade_date` 同时用于最后交易日禁开仓和穿仓冻结。
    ///
    /// 单笔直接调用没有在途委托上下文，按当前真实持仓和成交价权益检查；
    /// 引擎路径会改用 `check_order_at_position` 合并全部在途风险。
    pub fn check_order(
        &self,
        instrument_id: &str,
        side: Side,
        price: f64,
        quantity: f64,
        trade_date: &str,
        limit_price: Option<f64>,
    ) -> Result<(), String> {
        self.validate_order(instrument_id, quantity, limit_price)?;
        let account = self
            .accounts
            .get(instrument_id)
            .ok_or_else(|| format!("{instrument_id} 未注册期货账本"))?;
        let position = account.position();
        let equity = account.equity(price);
        self.check_order_at_position(
            instrument_id,
            side,
            price,
            quantity,
            position,
            equity,
            trade_date,
        )?;
        Ok(())
    }

    /// 现金交割：先由调用方完成当日 settle，再按同一 settle 收取交割费并
    /// 清零批次。调用顺序固定为 settle → delivery，保证只结算一次。
    pub fn deliver(
        &mut self,
        instrument_id: &str,
        delivery_price: f64,
        trade_date: &str,
    ) -> Result<Option<FutureFillOutcome>, String> {
        let position = self
            .account(instrument_id)
            .ok_or_else(|| format!("{instrument_id} 未注册期货账本"))?
            .position();
        if position.abs() <= 1e-12 {
            self.mark_delivered_on_last_trade_date(instrument_id, trade_date)?;
            return Ok(None);
        }
        let side = if position > 0.0 {
            Side::Sell
        } else {
            Side::Buy
        };
        let outcome = self.apply_fill_with_fee_mode(
            instrument_id,
            side,
            delivery_price,
            position.abs(),
            trade_date,
            true,
        )?;
        self.mark_delivered_on_last_trade_date(instrument_id, trade_date)?;
        Ok(Some(outcome))
    }

    fn mark_delivered_on_last_trade_date(
        &mut self,
        instrument_id: &str,
        trade_date: &str,
    ) -> Result<(), String> {
        let account = self.accounts.get_mut(instrument_id).expect("刚检查");
        if trade_date != account.spec.last_trade_date {
            return Err(format!(
                "{instrument_id} 只能在官方最后交易日交割，收到 {trade_date}"
            ));
        }
        account.delivered = true;
        Ok(())
    }

    /// 标记最后交易日交割完成；无持仓合约也必须有明确终态。
    pub fn mark_delivered(&mut self, instrument_id: &str) -> Result<(), String> {
        let account = self
            .accounts
            .get_mut(instrument_id)
            .ok_or_else(|| format!("{instrument_id} 未注册期货账本"))?;
        account.delivered = true;
        Ok(())
    }

    /// 全部账户（结果聚合/审计使用）。
    pub fn accounts(&self) -> &BTreeMap<String, FutureAccount> {
        &self.accounts
    }

    /// 固定费率与保证金配置。
    pub fn config(&self) -> FutureAccountConfig {
        self.config
    }

    /// 生成可序列化期末报告；无持仓时用最近 settle 计算保证金和权益。
    pub fn report(&self, initial_cash: f64) -> FutureReport {
        let accounts = self
            .accounts
            .iter()
            .map(|(instrument_id, account)| {
                let mark = account.last_settle.unwrap_or(0.0);
                let equity = account.equity(mark);
                let margin = account.margin(mark);
                FutureAccountReport {
                    instrument_id: instrument_id.clone(),
                    symbol: account.spec.symbol.to_string(),
                    currency: account.spec.currency.to_string(),
                    multiplier: account.spec.multiplier,
                    last_trade_date: account.spec.last_trade_date.clone(),
                    initial_cash,
                    cash: account.cash,
                    position: account.position(),
                    margin_occupied: margin,
                    available_margin: equity - margin,
                    equity,
                    realized_trade_pnl: account.realized_trade_pnl,
                    settlement_pnl: account.settlement_pnl(),
                    daily_settlement_pnl: account.daily_settlement_pnl,
                    realized_close_settlement_pnl: account.realized_close_settlement_pnl,
                    total_fees: account.total_fees,
                    delivered: account.delivered,
                    ruined: account.ruined,
                }
            })
            .collect();
        FutureReport {
            config: self.config,
            accounts,
            settlements: self.settlement_events.clone(),
            risk_events: Vec::new(),
        }
    }
}

/// 单合约期末报告；金额均为 CNY，手数带方向。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FutureAccountReport {
    /// 完整合约 ID。
    pub instrument_id: String,
    /// 交易所裸合约代码。
    pub symbol: String,
    /// 结算币种。
    pub currency: String,
    /// 每点每手乘数。
    pub multiplier: f64,
    /// 官方最后交易日。
    pub last_trade_date: String,
    /// 该独立资金池初始资金。
    pub initial_cash: f64,
    /// 日终已划转现金（不含未结算浮盈）。
    pub cash: f64,
    /// 带符号持仓手数。
    pub position: f64,
    /// 按最近 settle 计算的保证金占用。
    pub margin_occupied: f64,
    /// 权益减保证金占用。
    pub available_margin: f64,
    /// 现金加自最近结算起的浮盈亏。
    pub equity: f64,
    /// 原始开仓价口径的交易归因盈亏。
    pub realized_trade_pnl: f64,
    /// 每日结算与平仓结算的合计现金盈亏。
    pub settlement_pnl: f64,
    /// 日终 settle 累计划转。
    pub daily_settlement_pnl: f64,
    /// 平仓相对上一结算基准的累计盈亏。
    pub realized_close_settlement_pnl: f64,
    /// 累计手续费与交割费。
    pub total_fees: f64,
    /// 是否已完成到期交割。
    pub delivered: bool,
    /// 是否出现穿仓。
    pub ruined: bool,
}

/// 期货回测完整扩展报告。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FutureReport {
    /// 本场固定保证金/费率假设。
    pub config: FutureAccountConfig,
    /// 各独立合约资金池期末状态。
    pub accounts: Vec<FutureAccountReport>,
    /// 逐日结算流水。
    pub settlements: Vec<FutureSettlementEvent>,
    /// 自动强平与现金交割事件。
    pub risk_events: Vec<FutureRiskEvent>,
}

fn round_money(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

/// 日线时间戳按 Asia/Shanghai 还原交易日。固定 UTC+8，避免依赖宿主机 TZ；
/// 不使用系统当前日期，也不把纳秒时间戳直接当 UTC 日期。
pub fn trade_date_from_ns(timestamp_ns: i64) -> String {
    use chrono::{FixedOffset, TimeZone};
    let shanghai = FixedOffset::east_opt(8 * 3600).expect("UTC+8 固定偏移有效");
    let seconds = timestamp_ns.div_euclid(1_000_000_000);
    let nanos = timestamp_ns.rem_euclid(1_000_000_000) as u32;
    match shanghai.timestamp_opt(seconds, nanos).single() {
        Some(value) => value.format("%Y-%m-%d").to_string(),
        // 有效回测时间戳不会越界；返回空串会让到期比较失败而不是静默放行。
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axon_core::types::Symbol;

    #[test]
    fn rejects_non_integer_lots_and_invalid_tick() {
        let spec = FutureInstrument {
            symbol: Symbol::from("IF2512"),
            currency: Symbol::from("CNY"),
            multiplier: 300.0,
            lot_size: 1.0,
            price_tick: 0.2,
            last_trade_date: "2025-12-19".to_string(),
        };
        let mut ledger = FutureLedger::new(FutureAccountConfig::default());
        ledger.register("IF2512.CFFEX", &spec, 1_000_000.0).unwrap();
        assert!(ledger.validate_order("IF2512.CFFEX", 1.5, None).is_err());
        assert!(
            ledger
                .validate_order("IF2512.CFFEX", 1.0, Some(4000.1))
                .is_err()
        );
        assert!(
            ledger
                .validate_order("IF2512.CFFEX", 2.0, Some(4000.2))
                .is_ok()
        );
    }
}
