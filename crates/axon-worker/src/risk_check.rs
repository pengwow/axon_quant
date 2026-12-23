//! 内核风控接缝的引擎实现：`axon-risk::DefaultRiskEngine` → `RiskCheck`
//!
//! 宿主应用风控接线：paper / live 驱动配置 [`axon_risk::config::RiskConfig`] 后，把
//! [`EngineRiskCheck`] 装进 `PaperSink::with_risk` / `LiveSink::with_risk`，
//! 三环境（回测除外，历史结果一致性优先）共用同一套 pre-trade 风控。
//!
//! 核心语义是**拒开仓、放减仓**：平仓与同向减仓在进引擎检查链之前直接放行
//! ——熔断触发后引擎拒一切订单，减仓放行分支保证此时仍能止损出场；扩仓
//! （从零建仓 / 同向加仓 / 跨零翻仓）才走
//! [`axon_risk::engine::RiskEngine::check_order`]（熔断 → 限价单名义额 → 杠杆 → 回撤）。
//!
//! 口径注记：引擎的 `max_position_per_instrument` 是**数量**口径，而
//! 宿主应用的风控层是**金额/比例**口径，桥层把前者置
//! `f64::INFINITY` 禁用，另以运行时可热更的 `max_position_value` 做目标净仓
//! 名义额检查。paper 侧当日盈亏由 Python 经 [`RiskHandle::update_daily_pnl`]
//! 回灌，累计亏损触达 `max_daily_loss` 时联动熔断；跨日调用
//! [`RiskHandle::reset_daily`]。运行时热更走 [`RiskHandle::update_config`]
//! / [`RiskHandle::set_enabled`]：阈值替换不追溯熔断激活态；停用（bypass）
//! 顶层短路全放行（含熔断态扩仓），停用期间 pnl 回灌照常累计。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

use axon_core::market::Side;
use axon_core::order::{Order, OrderType, TimeInForce};
use axon_core::portfolio::{Currency, Portfolio, Position};
use axon_core::types::{Instrument, Price, Quantity};
use axon_kernel::host::{HostCtx, OrderIntent, OrderSpec};
use axon_kernel::risk::RiskCheck;
use axon_risk::config::RiskConfig;
use axon_risk::engine::{DefaultRiskEngine, RiskEngine};
use axon_risk::error::RiskResult;

/// 品种的可读标识（风控错误信息用）
fn instrument_key(instrument: &Instrument) -> String {
    format!("{}/{}", instrument.base(), instrument.quote())
}

/// 引擎锁的中毒恢复提取（两处持有方共用）：单次 panic 不应把风控永久锁死
/// （拒绝服务比带缺陷放行更糟）
fn lock_engine(engine: &Mutex<DefaultRiskEngine>) -> MutexGuard<'_, DefaultRiskEngine> {
    engine.lock().unwrap_or_else(|p| p.into_inner())
}

/// RiskHandle ↔ EngineRiskCheck 的运行时热更通道。
///
/// 加锁顺序固定「先 RwLock 后引擎 Mutex」，所有用例遵守此序，防交叉死锁。
#[derive(Clone)]
struct SharedRiskState {
    /// 单品种名义额上限（金额口径）；`None` = 不限
    max_position_value: Arc<RwLock<Option<f64>>>,
    /// 人工停用风控（enabled=False）置 true：check() 顶层短路全放行（含熔断态扩仓）
    bypass: Arc<AtomicBool>,
}

impl SharedRiskState {
    fn read_max_position_value(&self) -> Option<f64> {
        // 读侧中毒恢复：写锁持有者 panic 后读锁仍可拿回数据
        *self
            .max_position_value
            .read()
            .unwrap_or_else(|p| p.into_inner())
    }
}

/// 事件驱动策略的额外本地限制（可选，默认全关）
///
/// 与 `RiskConfig` 的关系：后者已覆盖单笔名义（`max_order_value`）、杠杆、
/// 回撤、集中度等；本结构只补两类高频/事件场景才需要的规则，避免重复建模。
/// 时间源统一用 `HostCtx.event_time_ns`（由内核注入），不用墙钟，保证回测/
/// 重演口径可复现；事件时间缺失（0）时频率检查直接放行并告警一次的职责在
/// 调用方，这里不猜测时间。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct EventRiskLimits {
    /// 滑动窗口（纳秒）内允许的最大意图数；`None` = 不限
    pub max_intents_per_window: Option<usize>,
    /// 滑动窗口长度（纳秒）；仅在频率上限存在时生效，默认 1 秒
    pub window_ns: i64,
    /// 限价单相对参考价（委托价 vs 最新价/簿 mid）的最大偏离比例（如 0.02 = 2%）；
    /// `None` = 不检查。市价单不适用。
    pub max_price_deviation: Option<f64>,
}

impl Default for EventRiskLimits {
    fn default() -> Self {
        Self {
            max_intents_per_window: None,
            window_ns: 1_000_000_000,
            max_price_deviation: None,
        }
    }
}

/// 频率窗口状态：只保留窗口内的意图时间戳（VecDeque 头部为最旧）
#[derive(Debug, Default)]
struct RateWindow {
    timestamps: std::collections::VecDeque<i64>,
}

impl RateWindow {
    /// 记录并检查一次意图；返回 true = 允许
    fn check_and_record(&mut self, now_ns: i64, window_ns: i64, max: usize) -> bool {
        if now_ns <= 0 {
            // 没有可信事件时间：不做频率判定（避免把同一默认时间的多条意图
            // 误判为瞬时突发），也不污染窗口。
            return true;
        }
        let cutoff = now_ns.saturating_sub(window_ns);
        while self.timestamps.front().is_some_and(|ts| *ts < cutoff) {
            self.timestamps.pop_front();
        }
        if self.timestamps.len() >= max {
            return false;
        }
        self.timestamps.push_back(now_ns);
        true
    }
}

/// 引擎背书的 pre-trade 风控（实现内核接缝 `RiskCheck`）
pub struct EngineRiskCheck {
    /// 与 [`RiskHandle`] 共享同一引擎实例：handle 负责 pnl 回灌 / 跨日清零 / 热更
    engine: Arc<Mutex<DefaultRiskEngine>>,
    /// 与 [`RiskHandle`] 共享的热更通道（名义额上限 + 启停开关）
    shared: SharedRiskState,
    /// 可选的事件驱动额外限制（频率 / 价格带）
    event_limits: EventRiskLimits,
    /// 频率窗口状态（按品种隔离，避免一个品种的突发挤占其他品种额度）
    rate_windows: HashMap<Instrument, RateWindow>,
}

/// 共享引擎状态的运行时句柄：回灌当日盈亏（联动熔断）、跨日清零、配置热更
///
/// `Clone` 设计：驱动层可以把句柄转交给 Python 侧的 pnl 回灌线程/Sync 线程。
#[derive(Clone)]
pub struct RiskHandle {
    engine: Arc<Mutex<DefaultRiskEngine>>,
    shared: SharedRiskState,
}

impl EngineRiskCheck {
    /// 创建（检查器，句柄）对
    ///
    /// `Box<dyn RiskCheck>` 装进 sink 后取不回，运行时状态更新必须走同时
    /// 返回的 `RiskHandle`。
    pub fn new(config: RiskConfig, max_position_value: Option<f64>) -> (Self, RiskHandle) {
        let mut config = config;
        // 兑现模块级文档口径：数量限额对低价标的（如 $0.1 币种，10 万"个"仅 1 万名义）
        // 会误拒正常仓位，统一禁用，仓位限额只走金额口径的 max_position_value
        config.max_position_per_instrument = f64::INFINITY;
        let engine = Arc::new(Mutex::new(DefaultRiskEngine::new(config)));
        let shared = SharedRiskState {
            max_position_value: Arc::new(RwLock::new(max_position_value)),
            bypass: Arc::new(AtomicBool::new(false)),
        };
        (
            Self {
                engine: Arc::clone(&engine),
                shared: shared.clone(),
                event_limits: EventRiskLimits::default(),
                rate_windows: HashMap::new(),
            },
            RiskHandle { engine, shared },
        )
    }

    /// 启用事件驱动额外限制（频率 / 价格带）；不调用即全部关闭
    pub fn with_event_limits(mut self, limits: EventRiskLimits) -> Self {
        self.event_limits = limits;
        self
    }

    /// 频率检查（按品种）。返回拒绝原因；通过时记录本次时间戳。
    fn check_rate(&mut self, instrument: &Instrument, ctx: &HostCtx) -> Result<(), String> {
        let Some(max) = self.event_limits.max_intents_per_window else {
            return Ok(());
        };
        let window_ns = if self.event_limits.window_ns > 0 {
            self.event_limits.window_ns
        } else {
            1_000_000_000
        };
        let window = self.rate_windows.entry(instrument.clone()).or_default();
        if window.check_and_record(ctx.event_time_ns, window_ns, max) {
            Ok(())
        } else {
            Err(format!(
                "订单频率超限：{window_ns}ns 窗口内最多 {max} 个意图（instrument={}）",
                instrument_key(instrument)
            ))
        }
    }

    /// 价格安全带：限价相对最新价（优先簿 mid，其次 last_price）偏离超限即拒。
    fn check_price_deviation(&self, spec: &OrderSpec, ctx: &HostCtx) -> Result<(), String> {
        let Some(max_ratio) = self.event_limits.max_price_deviation else {
            return Ok(());
        };
        let Some(limit_price) = spec.price.map(|p| p.as_f64()) else {
            return Ok(()); // 市价单无委托价，不适用
        };
        if !limit_price.is_finite() || limit_price <= 0.0 {
            return Err(format!("非法委托价 {limit_price}，拒绝下单"));
        }
        let instrument_id = spec.instrument_id.clone();
        let reference = ctx
            .books
            .get(&instrument_id)
            .and_then(|book| book.mid_price())
            .or_else(|| {
                ctx.last_price
                    .get(&instrument_id)
                    .copied()
                    .filter(|p| *p > 0.0)
            });
        let Some(reference) = reference else {
            // 无参考价时无法判断"胖指"：fail-closed 会让启动初期的限价单全部
            // 被拒，因此这里放行并交由引擎名义/保证金检查兜底。
            return Ok(());
        };
        let deviation = (limit_price - reference).abs() / reference;
        if deviation > max_ratio {
            return Err(format!(
                "限价偏离参考价 {:.2}% 超过上限 {:.2}%（limit={limit_price}, ref={reference:.4}）",
                deviation * 100.0,
                max_ratio * 100.0
            ));
        }
        Ok(())
    }

    /// SetTarget 分支：先按权益换算目标数量，减仓放行、扩仓进引擎链
    fn check_set_target(
        &mut self,
        instrument_id: &str,
        instrument: &Instrument,
        target_ratio: f64,
        ctx: &HostCtx,
    ) -> Result<(), String> {
        // 无报价 / 非正价：无法换算目标数量也无从评险，放行（撮合层处理无价场景）
        let Some(&price) = ctx.last_price.get(instrument_id) else {
            return Ok(());
        };
        if price <= 0.0 {
            return Ok(());
        }
        let current = ctx.positions.get(instrument_id).copied().unwrap_or(0.0);
        // 与 BacktestSink 同款的唯一换算点：target_qty = ratio × equity / price
        let target_qty = target_ratio * ctx.equity / price;
        // 平仓放行
        if target_qty == 0.0 {
            return Ok(());
        }
        // 同向减仓放行（风险只降不升；熔断后的出场通道，必须位于引擎链之前）
        if current * target_qty > 0.0 && target_qty.abs() <= current.abs() {
            return Ok(());
        }
        // 爆仓（权益耗尽）禁扩仓
        if ctx.equity <= 0.0 {
            return Err(format!("equity {:+.2} <= 0，禁止扩仓", ctx.equity));
        }
        let side = if target_qty > 0.0 {
            Side::Buy
        } else {
            Side::Sell
        };
        self.check_notional(target_qty.abs(), price, "目标仓位")?;
        self.run_engine(
            instrument,
            side,
            (target_qty - current).abs(),
            Some(price),
            ctx,
        )
    }

    /// 判断 Submit 是否为"风险不增加"的减仓/平仓（含跨零但规模不超过现仓
    /// 的情形按既有语义不算减仓，保持与 check_submit 一致）。
    fn is_risk_reducing_submit(spec: &OrderSpec, ctx: &HostCtx) -> bool {
        let qty = spec.quantity.as_f64();
        let instrument_id = &spec.instrument_id;
        let current = ctx.positions.get(instrument_id).copied().unwrap_or(0.0);
        let delta = match spec.side {
            Side::Buy => qty,
            Side::Sell => -qty,
        };
        let new_qty = current + delta;
        new_qty == 0.0 || (current * new_qty > 0.0 && new_qty.abs() <= current.abs())
    }

    /// SetTarget 是否为减仓/平仓（无法换算时返回 None，交由后续逻辑处理）
    fn is_risk_reducing_target(
        instrument_id: &str,
        target_ratio: f64,
        ctx: &HostCtx,
    ) -> Option<bool> {
        let price = ctx
            .last_price
            .get(instrument_id)
            .copied()
            .filter(|p| *p > 0.0)?;
        let current = ctx.positions.get(instrument_id).copied().unwrap_or(0.0);
        let target_qty = target_ratio * ctx.equity / price;
        Some(target_qty == 0.0 || (current * target_qty > 0.0 && target_qty.abs() <= current.abs()))
    }

    /// Submit 分支：按目标净仓判断减仓 / 扩仓，市价无价单只跑引擎链
    fn check_submit(&mut self, spec: &OrderSpec, ctx: &HostCtx) -> Result<(), String> {
        let qty = spec.quantity.as_f64();
        let instrument_id = &spec.instrument_id;
        let current = ctx.positions.get(instrument_id).copied().unwrap_or(0.0);
        let delta = match spec.side {
            Side::Buy => qty,
            Side::Sell => -qty,
        };
        let new_qty = current + delta;
        // 平仓放行
        if new_qty == 0.0 {
            return Ok(());
        }
        // 同向减仓放行（同上：熔断后的出场通道）
        if current * new_qty > 0.0 && new_qty.abs() <= current.abs() {
            return Ok(());
        }
        if ctx.equity <= 0.0 {
            return Err(format!("equity {:+.2} <= 0，禁止扩仓", ctx.equity));
        }
        // 参考价：限价单用委托价，市价单用盯市价；两者皆无（市价 + 无报价）
        // 则名义额不可估，跳过名义额检查、只跑引擎链——宁可放行也不卡死交易
        let ref_price = spec
            .price
            .map(|p| p.as_f64())
            .filter(|p| *p > 0.0)
            .or_else(|| {
                ctx.last_price
                    .get(instrument_id)
                    .copied()
                    .filter(|p| *p > 0.0)
            });
        if let Some(price) = ref_price {
            self.check_notional(new_qty.abs(), price, "订单")?;
        }
        self.run_engine(&spec.instrument, spec.side, qty, ref_price, ctx)
    }

    /// 金额口径名义额上限（引擎 `max_position_per_instrument` 是数量口径，
    /// 桥层已禁用，这里代管宿主应用的金额/比例语义；运行时可热更）
    fn check_notional(&self, net_qty: f64, price: f64, label: &str) -> Result<(), String> {
        if let Some(limit) = self.shared.read_max_position_value() {
            let notional = (net_qty * price).abs();
            if notional > limit {
                return Err(format!(
                    "{label}名义额 {notional:.2} 超过单品种上限 {limit:.2}"
                ));
            }
        }
        Ok(())
    }

    /// 镜像 Portfolio 后跑引擎检查链（熔断 → 限价单名义额 → 杠杆 → 回撤）
    fn run_engine(
        &self,
        instrument: &Instrument,
        side: Side,
        qty: f64,
        ref_price: Option<f64>,
        ctx: &HostCtx,
    ) -> Result<(), String> {
        let engine = lock_engine(&self.engine);
        let portfolio = mirror_portfolio(ctx);
        let order = build_order(instrument, side, qty, ref_price);
        match engine.check_order(&order, &portfolio) {
            RiskResult::Allow => Ok(()),
            // Warn 是引擎的预警档：记日志、不拦截
            RiskResult::Warn(msg) => {
                tracing::warn!(risk_warning = %msg, "风控预警（放行）");
                Ok(())
            }
            RiskResult::Reject(reason) => Err(format!("{reason:?}")),
        }
    }
}

impl RiskCheck for EngineRiskCheck {
    fn check(&mut self, intent: &OrderIntent, ctx: &HostCtx) -> Result<(), String> {
        // 人工停用风控：顶层短路全放行（含熔断态扩仓）；停用期间引擎侧
        // daily_pnl 回灌照常累计，重启用后以热更阈值接续判定
        if self.shared.bypass.load(Ordering::Acquire) {
            return Ok(());
        }
        match intent {
            // 撤单只动既有挂单、不改变敞口，价格/名义检查不适用。Cancel 仅有
            // 内核订单号、没有 instrument，无法按品种计入频率窗口，故本阶段
            // 保持恒放行；交易所级撤单限频由网关侧限流负责。
            OrderIntent::Cancel(_) => Ok(()),
            // OCO 条件单当前仅 BacktestSink 原生支持；风险检查层显式拒绝，
            // 避免在未实现条件触发执行语义的通道上被静默放行。
            OrderIntent::SubmitOco(_) | OrderIntent::CancelOco { .. } => {
                Err("OCO 条件单当前仅支持回测通道".to_string())
            }
            OrderIntent::SetTarget {
                instrument_id,
                instrument,
                target_ratio,
            } => {
                // 输入校验先于一切：非法 ratio 不得进入换算或引擎。
                if !target_ratio.is_finite() || !(-1.0..=1.0).contains(target_ratio) {
                    return Err(format!("非法目标权益占比 {target_ratio}（允许 [-1, 1]）"));
                }
                // 减仓/平仓是熔断后的逃生通道：跳过频率限制。
                let reducing = Self::is_risk_reducing_target(instrument_id, *target_ratio, ctx)
                    .unwrap_or(false);
                if !reducing {
                    self.check_rate(instrument, ctx)?;
                }
                self.check_set_target(instrument_id, instrument, *target_ratio, ctx)
            }
            OrderIntent::Submit(spec) => {
                // 统一输入校验（无论是否启用价格带/频率）：非法数量或限价
                // 必须拒绝，不能依赖 Quantity::from_f64 的归零行为。
                let qty = spec.quantity.as_f64();
                if !qty.is_finite() || qty <= 0.0 {
                    return Err(format!("非法下单数量 {qty}：必须为有限正数"));
                }
                if let Some(price) = spec.price.map(|p| p.as_f64())
                    && (!price.is_finite() || price <= 0.0)
                {
                    return Err(format!("非法委托价 {price}：必须为有限正数"));
                }
                // 减仓/平仓优先判定：跳过频率与价格带，保证熔断/极端行情下
                // 仍能出场；引擎链内部本身也对减仓放行。
                let reducing = Self::is_risk_reducing_submit(spec, ctx);
                if !reducing {
                    self.check_rate(&spec.instrument, ctx)?;
                    self.check_price_deviation(spec, ctx)?;
                }
                self.check_submit(spec, ctx)
            }
        }
    }
}

impl RiskHandle {
    /// 回灌当日盈亏（**累加**语义：每次传增量 delta，不是累计值）
    ///
    /// 引擎内部累计触达 `-max_daily_loss` 即触发熔断，之后的扩仓全部被拒。
    pub fn update_daily_pnl(&self, pnl: f64) {
        lock_engine(&self.engine).update_daily_pnl(pnl);
    }

    /// 跨日清零：清当日累计盈亏与熔断器（不清 VaR 历史窗口）
    pub fn reset_daily(&self) {
        lock_engine(&self.engine).reset_daily();
    }

    /// 运行时热更引擎配置与单品种名义额上限（阈值替换不追溯熔断激活态）。
    ///
    /// 加锁顺序「先 RwLock 后引擎 Mutex」；数量口径限额由共享槽位接管，
    /// 统一按模块口径禁用。
    pub fn update_config(&self, config: RiskConfig, max_position_value: Option<f64>) {
        *self
            .shared
            .max_position_value
            .write()
            .unwrap_or_else(|p| p.into_inner()) = max_position_value;
        let mut cfg = config;
        cfg.max_position_per_instrument = f64::INFINITY;
        lock_engine(&self.engine).set_config(cfg);
    }

    /// 人工启停风控：停用（false）时 check() 顶层短路全放行（含熔断态扩仓）
    pub fn set_enabled(&self, enabled: bool) {
        self.shared.bypass.store(!enabled, Ordering::Release);
    }
}

/// 用 ctx 镜像一份保证金语义的 Portfolio：
/// cash = equity − 持仓盯市市值（有报价的仓位），NAV ≈ equity。
///
/// 杠杆 = NAV/cash ≈ 权益/(权益−敞口)，满仓（cash<=0）由引擎的杠杆检查
/// 拒绝扩仓（`InsufficientMargin`）。ponytail: `Position::market_value` 带符号
/// 而 `Portfolio::nav()` 直加，空头仓位镜像后 NAV = equity − 2|mv| 数值失真
/// （更保守），cash<=0 的兜底仍在；升级路径是引擎侧换 NAV 口径的杠杆。
fn mirror_portfolio(ctx: &HostCtx) -> Portfolio {
    let mut pf = Portfolio::new(Currency::USDT, 0.0);
    // equity 全额入保证金账户
    pf.deposit(Currency::USDT, ctx.equity);
    for (instrument_id, &qty) in &ctx.positions {
        if qty == 0.0 {
            continue;
        }
        let market = ctx
            .last_price
            .get(instrument_id)
            .copied()
            .filter(|p| *p > 0.0);
        if let Some(price) = market {
            // 有报价的仓位才扣盯市市值——无报价仓位对杠杆无贡献（保守侧可接受）
            pf.deposit(Currency::USDT, -(qty * price).abs());
        }
        let Some(instrument_spec) = ctx.instrument_spec(instrument_id).cloned() else {
            // 无结构化规格时不能构造 Portfolio 仓位；仅跳过该笔镜像，
            // 名义额/订单级风控仍已执行。正常 Kernel 会提供完整索引。
            continue;
        };
        let mut pos = Position::with_instrument_id(
            instrument_id.clone().into(),
            instrument_spec,
            Quantity::from_f64(qty),
            Price::from_f64(market.unwrap_or(0.0)),
        );
        pos.market_price = market.map(Price::from_f64);
        pf.add_position(pos);
    }
    pf
}

/// 构造风控评估用的订单：限价用参考价（GTC）、市价无价（IOC）。
/// quantity 是本笔**增量**（扩仓时 |target − current|），与订单本义一致；
/// 引擎的数量口径 position limit 已在桥层禁用，这里仅供 order_size 查限价单名义额。
fn build_order(instrument: &Instrument, side: Side, qty: f64, ref_price: Option<f64>) -> Order {
    let quantity = Quantity::from_f64(qty.abs());
    let (order_type, tif) = match ref_price {
        Some(price) => (
            OrderType::Limit {
                price: Price::from_f64(price),
            },
            TimeInForce::GTC,
        ),
        None => (OrderType::Market, TimeInForce::IOC),
    };
    match instrument {
        Instrument::Spot(s) => Order::spot(
            0,
            s.base.clone(),
            s.quote.clone(),
            side,
            order_type,
            quantity,
            tif,
        ),
        Instrument::Swap(s) => Order::swap(
            0,
            s.base.clone(),
            s.quote.clone(),
            s.settle,
            s.contract_size,
            side,
            order_type,
            quantity,
            tif,
        ),
        Instrument::Equity(e) => Order::equity(
            0,
            e.symbol.clone(),
            e.currency.clone(),
            side,
            order_type,
            quantity,
            tif,
        ),
        Instrument::Future(future) => {
            Order::future(0, future.clone(), side, order_type, quantity, tif)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use axon_core::market::Side;
    use axon_core::types::{Instrument, Quantity, SpotInstrument, Symbol};

    use super::*;

    fn btc() -> Instrument {
        Instrument::Spot(SpotInstrument {
            base: Symbol::from("BTC"),
            quote: Symbol::from("USDT"),
        })
    }

    /// 默认 RiskConfig + 金额口径上限 `max_value`
    fn make_pair(max_value: f64) -> (EngineRiskCheck, RiskHandle) {
        EngineRiskCheck::new(RiskConfig::default(), Some(max_value))
    }

    fn ctx(equity: f64, price: f64, current: f64) -> HostCtx {
        let instrument = btc();
        let instrument_id = instrument.legacy_routing_id();
        HostCtx {
            positions: if current != 0.0 {
                HashMap::from([(instrument_id.clone(), current)])
            } else {
                HashMap::new()
            },
            equity,
            last_price: HashMap::from([(instrument_id.clone(), price)]),
            instrument_specs: HashMap::from([(instrument_id, instrument)]),
            ..HostCtx::default()
        }
    }

    fn set_target(ratio: f64) -> OrderIntent {
        let instrument = btc();
        OrderIntent::SetTarget {
            instrument_id: instrument.legacy_routing_id(),
            instrument,
            target_ratio: ratio,
        }
    }

    fn submit(side: Side, qty: f64, price: Option<f64>) -> OrderIntent {
        let instrument = btc();
        OrderIntent::Submit(OrderSpec {
            instrument_id: instrument.legacy_routing_id(),
            instrument,
            side,
            quantity: Quantity::from_f64(qty),
            price: price.map(Price::from_f64),
        })
    }

    #[test]
    fn cancel_and_priceless_set_target_pass() {
        let (mut check, _h) = make_pair(5_000.0);
        check
            .check(&OrderIntent::Cancel(7), &HostCtx::default())
            .expect("撤单恒放行");
        // 无报价：无法换算目标数量，放行
        let ctx = HostCtx {
            positions: HashMap::new(),
            equity: 10_000.0,
            last_price: HashMap::new(),
            ..HostCtx::default()
        };
        check
            .check(&set_target(0.5), &ctx)
            .expect("无价 SetTarget 放行");
    }

    #[test]
    fn set_target_reduce_passes_and_expansion_blocked_by_notional() {
        let (mut check, _h) = make_pair(5_000.0);
        // equity 10k / price 100：0.6 目标 = 60 qty × 100 = 6000 名义 > 5000 → 拒
        let err = check
            .check(&set_target(0.6), &ctx(10_000.0, 100.0, 0.0))
            .expect_err("扩仓应被名义额上限拒绝");
        assert!(err.contains("名义额"), "实际拒因: {err}");
        // 已有 60 qty，目标 0.4 = 40 qty：同向减仓放行（不查名义额）
        check
            .check(&set_target(0.4), &ctx(10_000.0, 100.0, 60.0))
            .expect("同向减仓放行");
    }

    #[test]
    fn circuit_breaker_blocks_expansion_but_reduce_and_reset_work() {
        let (mut check, handle) = make_pair(5_000.0);
        // 默认 max_daily_loss = 10_000：累计 −10_000 触发熔断
        handle.update_daily_pnl(-10_000.0);
        let err = check
            .check(&set_target(0.4), &ctx(10_000.0, 100.0, 0.0))
            .expect_err("熔断后扩仓必须被拒");
        assert!(err.contains("CircuitBreaker"), "实际拒因: {err}");
        // 减仓 / 平仓仍放行（熔断下的出场通道）
        check
            .check(&set_target(0.4), &ctx(10_000.0, 100.0, 60.0))
            .expect("熔断后减仓放行");
        check
            .check(&set_target(0.0), &ctx(10_000.0, 100.0, 60.0))
            .expect("熔断后平仓放行");
        // 跨日清零后扩仓恢复受名义额约束（0.4 → 4000 < 5000 → 放行）
        handle.reset_daily();
        check
            .check(&set_target(0.4), &ctx(10_000.0, 100.0, 0.0))
            .expect("熔断恢复后扩仓过名义额即放行");
    }

    #[test]
    fn exhausted_equity_blocks_expansion() {
        let (mut check, _h) = make_pair(5_000.0);
        // 负权益（爆仓态）：0.5 目标换算出非零空头 target（ratio × equity < 0），
        // 非减仓 → 权益检查拒。注意 equity 恰为 0 时 target 换算恒 0、走"平仓
        // 放行"短路——那是无敞口变化的空操作，放行本就安全
        let err = check
            .check(&set_target(0.5), &ctx(-1_000.0, 100.0, 0.0))
            .expect_err("负权益禁止扩仓");
        assert!(err.contains("equity"), "实际拒因: {err}");
    }

    #[test]
    fn leverage_link_rejects_near_full_position() {
        // 名义额放宽，验证引擎杠杆链（数量口径 position limit 已禁用不挡路）
        let (mut check, _h) = make_pair(1_000_000.0);
        // 已有 85 qty（mv 8500），目标 0.999 → 99.9 qty：镜像 cash = 10000−8500 = 1500
        // leverage = nav/cash = 10000/1500 ≈ 6.7 > 5 → MaxLeverageExceeded
        let err = check
            .check(&set_target(0.999), &ctx(10_000.0, 100.0, 85.0))
            .expect_err("接近满仓应被引擎杠杆检查拒绝");
        assert!(
            err.contains("MaxLeverage") || err.contains("Exceeded"),
            "实际拒因: {err}"
        );
    }

    #[test]
    fn submit_reduce_passes_priceless_market_only_engine_chain() {
        let (mut check, _h) = make_pair(5_000.0);
        // 无价环境下的减仓：new = 5 − 2 = 3，同向减仓放行
        let instrument = btc();
        let instrument_id = instrument.legacy_routing_id();
        let ctx = HostCtx {
            positions: HashMap::from([(instrument_id.clone(), 5.0)]),
            instrument_specs: HashMap::from([(instrument_id, instrument)]),
            equity: 10_000.0,
            last_price: HashMap::new(),
            ..HostCtx::default()
        };
        check
            .check(&submit(Side::Sell, 2.0, None), &ctx)
            .expect("无价市价减仓放行");
        // 无仓 + 无价 + 市价：跨零扩仓，名义额不可估 → 跳过名义额只跑引擎链 → 放行
        let ctx_flat = HostCtx {
            positions: HashMap::new(),
            equity: 10_000.0,
            last_price: HashMap::new(),
            ..HostCtx::default()
        };
        check
            .check(&submit(Side::Buy, 100.0, None), &ctx_flat)
            .expect("无价市价扩仓只跑引擎链（跳过名义额）");
    }

    #[test]
    fn submit_cross_zero_expansion_blocked_by_notional() {
        let (mut check, _h) = make_pair(500.0);
        // 持多 5，卖出 12 → 目标净空 7 × 100 = 700 名义 > 500 → 拒
        let err = check
            .check(
                &submit(Side::Sell, 12.0, Some(100.0)),
                &ctx(10_000.0, 100.0, 5.0),
            )
            .expect_err("跨零翻仓按目标净仓名义额拒绝");
        assert!(err.contains("名义额"), "实际拒因: {err}");
    }

    #[test]
    fn bypass_allows_expansion_even_active_breaker() {
        let (mut check, handle) = make_pair(1_000.0);
        // 默认 max_daily_loss = 10_000：累计 −10_000 触发熔断
        handle.update_daily_pnl(-10_000.0);
        // 0.5 × 1000 / 10 = 50 qty × 10 = 500 名义 ≤ 1000：过名义额、熔断拒
        let err = check
            .check(&set_target(0.5), &ctx(1_000.0, 10.0, 0.0))
            .expect_err("熔断态扩仓应被引擎拒绝");
        assert!(err.contains("CircuitBreaker"), "实际拒因: {err}");
        // 人工停用：check() 顶层短路，熔断态扩仓也放行
        handle.set_enabled(false);
        check
            .check(&set_target(0.5), &ctx(1_000.0, 10.0, 0.0))
            .expect("停用后扩仓全放行");
    }

    #[test]
    fn update_config_swaps_notional_limit() {
        let (mut check, handle) = make_pair(10.0);
        // 50 qty × 10 = 500 名义 > 10 → 拒
        let err = check
            .check(&set_target(0.5), &ctx(1_000.0, 10.0, 0.0))
            .expect_err("初始上限下扩仓应被拒");
        assert!(err.contains("名义额"), "实际拒因: {err}");
        // 热更放宽到 1000：同一笔放行
        handle.update_config(RiskConfig::default(), Some(1_000.0));
        check
            .check(&set_target(0.5), &ctx(1_000.0, 10.0, 0.0))
            .expect("热更放宽后同一笔放行");
        // 热更为不限（None）：仍放行
        handle.update_config(RiskConfig::default(), None);
        check
            .check(&set_target(0.5), &ctx(1_000.0, 10.0, 0.0))
            .expect("上限取消后仍放行");
    }

    #[test]
    fn update_config_keeps_state_and_updates_threshold() {
        let (mut check, handle) = make_pair(1_000.0);
        // 累计 −8_000 未触默认阈值 10_000
        handle.update_daily_pnl(-8_000.0);
        // 热更收紧阈值为 5_000：整段替换 config，但 daily_pnl 等状态保留
        handle.update_config(
            RiskConfig {
                max_daily_loss: 5_000.0,
                ..RiskConfig::default()
            },
            Some(1_000.0),
        );
        // 累计 −8_001 ≤ −5_000 → 以新阈值触发熔断
        handle.update_daily_pnl(-1.0);
        let err = check
            .check(&set_target(0.1), &ctx(1_000.0, 10.0, 0.0))
            .expect_err("热更收紧后累计亏损接续触发熔断");
        assert!(err.contains("CircuitBreaker"), "实际拒因: {err}");
    }

    // ---- 事件驱动额外限制：频率 / 价格带 ----

    fn event_ctx(ts_ns: i64, price: f64) -> HostCtx {
        HostCtx {
            event_time_ns: ts_ns,
            ..ctx(1_000_000.0, price, 0.0)
        }
    }

    #[test]
    fn rate_limit_rejects_burst_then_allows_after_window() {
        let (check, _h) = make_pair(10_000_000.0);
        let mut check = check.with_event_limits(EventRiskLimits {
            max_intents_per_window: Some(2),
            window_ns: 1_000_000_000,
            max_price_deviation: None,
        });
        let intent = submit(Side::Buy, 0.01, Some(100.0));

        assert!(check.check(&intent, &event_ctx(1_000, 100.0)).is_ok());
        assert!(check.check(&intent, &event_ctx(2_000, 100.0)).is_ok());
        let err = check
            .check(&intent, &event_ctx(3_000, 100.0))
            .expect_err("第 3 个意图必须被频率规则拒绝");
        assert!(err.contains("频率超限"), "实际拒因: {err}");

        // 窗口滑过（旧时间戳 < now - 1s）后恢复放行
        assert!(
            check
                .check(&intent, &event_ctx(2_000_000_000, 100.0))
                .is_ok()
        );
    }

    #[test]
    fn rate_limit_without_event_time_does_not_reject() {
        let (check, _h) = make_pair(10_000_000.0);
        let mut check = check.with_event_limits(EventRiskLimits {
            max_intents_per_window: Some(1),
            window_ns: 1_000_000_000,
            max_price_deviation: None,
        });
        let intent = submit(Side::Buy, 0.01, Some(100.0));
        for _ in 0..5 {
            check
                .check(&intent, &ctx(1_000_000.0, 100.0, 0.0))
                .expect("event_time_ns=0 时不做频率判定");
        }
    }

    #[test]
    fn price_collar_rejects_fat_finger_and_accepts_boundary() {
        let (check, _h) = make_pair(10_000_000.0);
        let mut check = check.with_event_limits(EventRiskLimits {
            max_intents_per_window: None,
            window_ns: 0,
            max_price_deviation: Some(0.02),
        });

        // 偏离 5% → 拒
        let err = check
            .check(&submit(Side::Buy, 0.01, Some(105.0)), &event_ctx(1, 100.0))
            .expect_err("5% 偏离超过 2% 安全带");
        assert!(err.contains("限价偏离"), "实际拒因: {err}");

        // 恰好 2%（浮点误差范围内用 101.9）→ 放行
        check
            .check(&submit(Side::Buy, 0.01, Some(101.9)), &event_ctx(2, 100.0))
            .expect("2% 以内应放行");

        // 市价单无委托价，不适用价格带
        check
            .check(&submit(Side::Buy, 0.01, None), &event_ctx(3, 100.0))
            .expect("市价单不做价格偏离检查");
    }

    #[test]
    fn invalid_limit_price_is_rejected_when_collar_enabled() {
        let (check, _h) = make_pair(10_000_000.0);
        let mut check = check.with_event_limits(EventRiskLimits {
            max_intents_per_window: None,
            window_ns: 0,
            max_price_deviation: Some(0.02),
        });
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let err = check
                .check(&submit(Side::Buy, 0.01, Some(bad)), &event_ctx(1, 100.0))
                .expect_err("非法委托价必须拒绝");
            assert!(err.contains("非法委托价"), "bad={bad}, 实际: {err}");
        }
    }

    /// I-4：减仓/平仓必须绕过价格带与频率限制（逃生通道）
    #[test]
    fn reducing_orders_bypass_collar_and_rate_limit() {
        let (check, _h) = make_pair(10_000_000.0);
        let mut check = check.with_event_limits(EventRiskLimits {
            max_intents_per_window: Some(1),
            window_ns: 1_000_000_000,
            max_price_deviation: Some(0.02),
        });
        // 持多 1 BTC，参考价 100；Sell 1 @95 平仓，偏离 5%
        let mut ctx = ctx(1_000_000.0, 100.0, 1.0);
        ctx.event_time_ns = 1_000;
        check
            .check(&submit(Side::Buy, 0.01, Some(100.0)), &ctx)
            .expect("第一笔加仓占用频率额度");

        let close = submit(Side::Sell, 1.0, Some(95.0));
        check
            .check(&close, &ctx)
            .expect("平仓不得被价格带/频率阻断");

        // 同向减仓（卖 0.5，剩余 0.5）同样放行
        check
            .check(&submit(Side::Sell, 0.5, Some(95.0)), &ctx)
            .expect("减仓不得被价格带/频率阻断");
    }

    /// I-5：所有非法数量/价格/目标占比在进入规则前拒绝
    #[test]
    fn invalid_numeric_inputs_are_rejected_unconditionally() {
        let (check, _h) = make_pair(10_000_000.0);
        let mut check = check.with_event_limits(EventRiskLimits::default());
        let ctx = ctx(1_000_000.0, 100.0, 0.0);

        for qty in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let err = check
                .check(&submit(Side::Buy, qty, Some(100.0)), &ctx)
                .expect_err("非法 qty 必须拒绝");
            assert!(err.contains("非法下单数量"), "qty={qty}: {err}");
        }
        for price in [Some(0.0), Some(-1.0), Some(f64::NAN), Some(f64::INFINITY)] {
            let err = check
                .check(&submit(Side::Buy, 1.0, price), &ctx)
                .expect_err("非法限价必须拒绝");
            assert!(err.contains("非法委托价"), "price={price:?}: {err}");
        }
        for ratio in [f64::NAN, f64::INFINITY, 2.0, -2.0] {
            let err = check
                .check(&set_target(ratio), &ctx)
                .expect_err("非法 target_ratio 必须拒绝");
            assert!(err.contains("非法目标权益占比"), "ratio={ratio}: {err}");
        }
        // 合法边界不被输入校验拒绝（后续引擎可能因其他原因拒绝，这里只确认
        // 错误信息不是输入校验）
        for ratio in [-1.0, 1.0] {
            let result = check.check(&set_target(ratio), &ctx);
            if let Err(err) = result {
                assert!(!err.contains("非法目标权益占比"), "ratio={ratio}: {err}");
            }
        }
    }

    /// I-6：EventRiskLimits 的 serde 兼容与默认值
    #[test]
    fn event_risk_limits_serde_defaults_and_values() {
        let empty: EventRiskLimits = serde_json::from_str("{}").expect("空配置应可用");
        assert_eq!(empty.window_ns, 1_000_000_000);
        assert!(empty.max_intents_per_window.is_none());
        assert!(empty.max_price_deviation.is_none());

        let parsed: EventRiskLimits = serde_json::from_str(
            r#"{"max_intents_per_window":2,"window_ns":500000000,"max_price_deviation":0.02}"#,
        )
        .expect("完整配置应可解析");
        assert_eq!(parsed.max_intents_per_window, Some(2));
        assert_eq!(parsed.window_ns, 500_000_000);
        assert_eq!(parsed.max_price_deviation, Some(0.02));
    }

    #[test]
    fn existing_risk_config_serde_schema_unchanged() {
        // 本阶段未改 RiskConfig 字段：现有配置 JSON（序列化形态）必须仍可读回，
        // 新增 EventRiskLimits 是驱动侧可选结构，不进入该 schema。
        let config = RiskConfig::default();
        let value = serde_json::to_value(&config).expect("RiskConfig 应可序列化");
        let restored: RiskConfig = serde_json::from_value(value).expect("旧配置形态必须可反序列化");
        assert_eq!(restored.max_order_value, config.max_order_value);
        assert_eq!(
            restored.max_leg_pair_net_exposure,
            config.max_leg_pair_net_exposure
        );

        // 未配置 EventRiskLimits 时默认全关
        let limits = EventRiskLimits::default();
        assert!(limits.max_intents_per_window.is_none());
        assert!(limits.max_price_deviation.is_none());
    }
}
