//! 账务核心:内核侧的 `BacktestEngine` 代理
//!
//! 内核自己**不记账**——撮合、现金、持仓、保证金、资金费全部复用
//! [`BacktestEngine`]。本模块只补三样内核需要的
//! 编排状态:
//!
//! 1. 前向填充的最新价 `last_price`(某品种本帧无真实 bar 时沿用旧价);
//! 2. `effective_targets`:本轮**最终生效**的目标数量(Hold 沿用、预算缩放后),
//!    单位是绝对数量而不是权益占比;
//! 3. `liquidated_before`:上一根 bar 被强平的品种快照,挡住 Hold 复活旧目标。
//!
//! 「占比 → 数量」的换算不在这里,由 [`BacktestSink`](crate::sink::BacktestSink)
//! 在唯一换算点完成(设计文档 4.4)。

use std::collections::{BTreeMap, HashMap, HashSet};

use axon_backtest::L1MatchingEngine;
use axon_backtest::engine::{BacktestEngine, BacktestEngineConfig, FeeConfig, RunResult};
use axon_backtest::margin::MarginSpec;
use axon_core::market::Side;
use axon_core::portfolio::{FillRecord, TradeRecord};
use axon_core::types::{
    EquityInstrument, FutureInstrument, Instrument, SwapInstrument, SwapSettle, Symbol,
};
use axon_core::{Event, EventQueue, SimulatedClock, Timestamp};

use crate::conditional::{OcoOrderSpec, TriggerPrice, exit_price};
use crate::pump::GridFrame;

/// 品种撮合口径(现货 / 永续 / 股票)
///
/// 与 `axon-worker::backtest::InstrumentKind` 同义,但在内核侧重新定义,
/// 避免把 `axon-worker`(依赖 `axon-strategy` / `axon-llm`)拉进内核依赖图。
#[derive(Debug, Clone, PartialEq, Default)]
pub enum InstrumentMode {
    /// 现货
    #[default]
    Spot,
    /// 永续合约(保证金结算方式 + 合约乘数)
    Swap {
        /// 结算方式(USD 保证金 / 币本位)
        settle: SwapSettle,
        /// 合约乘数
        contract_size: f64,
    },
    /// 股票（按股数交易的证券）；规格由调用方显式传入，引擎不硬编码市场规则。
    Equity {
        /// 报价/结算币种（cn_a=CNY，us=USD）
        currency: Symbol,
        /// 买入申报整手股数（cn_a=100，us=1）
        lot_size: f64,
        /// 当日买入是否下一交易日才可卖（cn_a=true，us=false）
        t_plus_one: bool,
    },
    /// 到期线性期货；完整 ID 路径按合约分别提供规格，禁止用全局到期日。
    Future(FutureInstrument),
}

impl InstrumentMode {
    /// 由交易所 symbol 字符串构造 `Instrument`
    ///
    /// 先按 `BASE/QUOTE` / `BASE-QUOTE` 解析(复用 `Instrument::from_symbol`),
    /// 再在 `Swap` 模式下把解析出的 Spot 改造成 Swap。symbol 无分隔符时
    /// `from_symbol` 退化为默认品种,此处原样返回。
    pub fn instrument(&self, symbol: &str) -> Instrument {
        let parsed = Instrument::from_symbol(&Symbol::from(symbol));
        match self {
            InstrumentMode::Swap {
                settle,
                contract_size,
            } => match parsed {
                Instrument::Spot(s) => Instrument::Swap(SwapInstrument {
                    base: s.base,
                    quote: s.quote,
                    settle: *settle,
                    contract_size: *contract_size,
                }),
                other => other,
            },
            // 股票 ID 由 identity::resolve_instrument_id 显式构造；此入口仅用于无 registry 的旧路径。
            InstrumentMode::Equity {
                currency,
                lot_size,
                t_plus_one,
            } => Instrument::Equity(EquityInstrument {
                symbol: Symbol::from(symbol.replace(['/', '-', '_'], "")),
                currency: currency.clone(),
                lot_size: *lot_size,
                t_plus_one: *t_plus_one,
            }),
            InstrumentMode::Future(future) => Instrument::Future(future.clone()),
            InstrumentMode::Spot => parsed,
        }
    }
}

/// 撮合种子流动性配置(回测「瞬时对手盘」语义)
///
/// 默认值与 `BacktestRunner` 的模块常量逐位一致(parity 要求):
/// `half_spread = 0.0005`、`depth_levels = 5`、`size_per_level = 100.0`。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SeedLiquidity {
    /// 每层价差(相对 mid 的比例)
    pub half_spread: f64,
    /// 每侧挂单层数
    pub depth_levels: usize,
    /// 每层挂单数量
    pub size_per_level: f64,
}

impl Default for SeedLiquidity {
    fn default() -> Self {
        Self {
            half_spread: 0.0005,
            depth_levels: 5,
            size_per_level: 100.0,
        }
    }
}

/// 策略决策的执行时机（M2-A）
///
/// - `SameClose`（默认）：经典行为，bar 收盘决策在当帧 `finish_bar` 按收盘价成交。
/// - `NextOpen`：bar t 收盘产生的 `SetTarget` 只登记目标数量，在 bar t+1 的
///   `begin_bar` 里按 t+1 开盘价成交。当前仅支持单标的 + `BacktestSink` 的
///   `SetTarget` 意图，见 `BarLifecycle::on_bar_closed` 的前置校验。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExecutionTiming {
    /// 信号与成交发生在同一根 bar 的收盘。
    #[default]
    SameClose,
    /// 信号在 bar t 收盘产生，在 bar t+1 开盘成交。
    NextOpen,
}

/// 内核配置
///
/// 字段口径与 `axon-worker::BacktestRunner::run()` 的参数一一对应,
/// 默认值即 `BacktestRunner` 的硬编码常量(见 `backtest.rs` 模块顶部)。
#[derive(Debug, Clone)]
pub struct KernelConfig {
    /// 初始资金(所有 instrument 共享同一笔)
    pub initial_cash: f64,
    /// 手续费率(taker 单费率,与 `BacktestEngine` 的 `FeeConfig` 同义)
    ///
    /// 默认取引擎默认值,保证不传时与旧回测逐位一致;RL 训练侧用
    /// `transaction_cost` 口径时需要显式传入以对齐。
    pub fee_rate: f64,
    /// 卖出方向附加费率（A 股印花税）；None = 无附加，保持加密默认。
    pub sell_extra_fee_rate: Option<f64>,
    /// 买入方向附加费率（A 股过户费买入侧）；None = 无附加。
    pub buy_extra_fee_rate: Option<f64>,
    /// 回测结束 EOD 是否强制市价平仓(透传引擎)
    pub force_liquidate: bool,
    /// 每品种保证金规格(key = `"BTC/USDT"`);空 = 不启用保证金模拟
    pub margin_specs: HashMap<String, MarginSpec>,
    /// 品种撮合口径(决定 legacy symbol → Instrument 的构造)
    pub instrument_mode: InstrumentMode,
    /// 完整统一 ID ↔ Instrument 的显式注册表。
    ///
    /// 新 Python/驱动入口必须填充；为空只表示旧 Rust 测试/旧恢复路径，
    /// 此时账务键回退 `"BASE/QUOTE"`，不能用于跨 venue 身份隔离。
    pub instruments_by_id: crate::InstrumentRegistry,
    /// K 线周期(`"1m"` / `"15m"` / `"1h"`),用于推导收市时刻
    pub interval: String,
    /// 执行时机：默认 `SameClose`，保持 M1 及历史回测逐位不变。
    pub execution_timing: ExecutionTiming,
    /// 自动 rebalance 阈值(绝对数量);`BacktestRunner` 固定 0.001
    pub rebalance_threshold: f64,
    /// 撮合种子流动性
    pub seed: SeedLiquidity,
    /// 组合资金约束(调用方传 `initial_cash × leverage`);
    /// 启用保证金(`margin_specs` 非空)时强制停用,口径见 `BacktestRunner::run`
    pub capital_budget: Option<f64>,
    /// 资金费查找表（`instrument_id -> (纳秒时间戳 -> (rate, mark))`）。
    ///
    /// 旧 Rust 调用方和历史数据在空 registry 时仍可能使用 `BTC/USDT` 或 raw
    /// `BTCUSDT` 作为 legacy 候选；registry 非空时只查完整 ID，避免跨 venue 串用。
    pub funding_by_instrument_id: BTreeMap<String, BTreeMap<i64, (f64, f64)>>,
    /// 网格屏障的期望品种全集(回测可精确知道;为空时由 `load_frames` 推导)
    pub expected_instruments: HashSet<String>,
    /// 显式启用的 CFFEX IF 固定保证金/费率；None = 旧市场路径。
    pub future_account_config: Option<axon_backtest::future::FutureAccountConfig>,
}

impl Default for KernelConfig {
    fn default() -> Self {
        Self {
            initial_cash: 100_000.0,
            // 不在这里重复硬编码 0.001:费率口径的唯一来源是引擎的 `FeeConfig`
            fee_rate: FeeConfig::default().taker_rate,
            sell_extra_fee_rate: None,
            buy_extra_fee_rate: None,
            force_liquidate: false,
            margin_specs: HashMap::new(),
            instrument_mode: InstrumentMode::Spot,
            instruments_by_id: crate::InstrumentRegistry::new(),
            interval: "1m".to_string(),
            execution_timing: ExecutionTiming::SameClose,
            rebalance_threshold: 0.001,
            seed: SeedLiquidity::default(),
            capital_budget: None,
            funding_by_instrument_id: BTreeMap::new(),
            expected_instruments: HashSet::new(),
            future_account_config: None,
        }
    }
}

/// 未注册完整 ID 时的 legacy 账务键。
///
/// 仅用于旧 Rust 测试和旧 journal/snapshot 恢复。新 Python/驱动路径必须先
/// 注册 `InstrumentId -> Instrument`，不能把这个 `"BASE/QUOTE"` 当作统一身份。
pub(crate) fn symbol_key(instrument: &Instrument) -> String {
    format!(
        "{}/{}",
        instrument.base().as_str(),
        instrument.quote().as_str()
    )
}

/// 某品种当前挂出的一张 OCO 及其休眠/激活状态。
#[derive(Debug, Clone)]
struct ActiveOco {
    spec: OcoOrderSpec,
    /// 是否已经见过反向持仓；见过后持仓归零/反手会自动撤销。
    armed: bool,
}

/// 内核账务核心
///
/// 持有一个 `BacktestEngine`(L1 撮合 + `SimulatedClock` + `EventQueue`),
/// 以及编排层需要的状态映射。所有方法都是同步的,不做异步包装。
pub struct KernelCore {
    engine: BacktestEngine,
    /// 完整 instrument_id（旧路径为 `"BASE/QUOTE"`）→ 最近 bar close。
    last_price: BTreeMap<String, f64>,
    /// instrument_id → 撮合规格；`last_price` 与目标位据此回指。
    instruments: BTreeMap<String, Instrument>,
    /// 统一 ID ↔ 结构化规格注册表。
    registry: crate::InstrumentRegistry,
    /// 本轮最终生效的目标数量(绝对数量,含预算缩放结果)
    effective_targets: BTreeMap<String, f64>,
    /// 上一根 bar 被强平的品种 key 快照
    liquidated_before: HashSet<String>,
    /// 本帧的网格时间戳(bar 起始时间,不是收市时刻)
    frame_ts: Timestamp,
    /// 每品种最多一张平仓型 OCO 条件单。
    oco_orders: HashMap<String, ActiveOco>,
}

impl KernelCore {
    /// 按配置构造账务核心
    ///
    /// 引擎的初始时钟置 0,真正的起始时间由 [`Self::set_clock`] 在每帧第一步
    /// 写入(`load_frames` 也会把时钟预置到首帧),因此空跑时 `final_time` 为 0。
    pub fn new(config: &KernelConfig) -> Self {
        // 非完整 ID 路径：margin_specs 的 key 必须与引擎内部 state key 同口径
        // （`legacy_routing_id()`，区分 Spot/Swap/settle）。否则保证金 tracker
        // 的品种键与持仓快照键对不上，强平判定永远拿不到名义价值（静默失效）。
        // 完整 ID 路径由调用方直接传完整 ID，无需转换。
        let margin_specs = if config.instruments_by_id.is_empty() {
            config
                .margin_specs
                .iter()
                .map(|(key, spec)| {
                    (
                        config.instrument_mode.instrument(key).legacy_routing_id(),
                        spec.clone(),
                    )
                })
                .collect()
        } else {
            config.margin_specs.clone()
        };
        let mut engine = BacktestEngine::new(
            BacktestEngineConfig {
                clock: SimulatedClock::new(Timestamp::from_nanos(0)),
                matching_engine: Box::new(L1MatchingEngine::new()),
                impact_model: None,
                initial_cash: config.initial_cash,
                fee_config: FeeConfig {
                    taker_rate: config.fee_rate,
                    sell_extra_rate: config.sell_extra_fee_rate,
                    buy_extra_rate: config.buy_extra_fee_rate,
                },
                force_liquidate: config.force_liquidate,
                margin_specs,
            },
            EventQueue::new(),
        );
        if !config.instruments_by_id.is_empty() {
            // 只有显式完整 ID 路径改变保证金键与排序；旧 Rust/journal 路径保持 canonical parity。
            engine = engine.with_full_instrument_ids();
        }
        if let Some(future_config) = config.future_account_config {
            let mut accounts = Vec::new();
            for (id, instrument) in config.instruments_by_id.all() {
                if let Instrument::Future(spec) = instrument {
                    accounts.push((id.to_string(), spec.clone()));
                }
            }
            if !accounts.is_empty() {
                engine
                    .enable_future_accounting(future_config, accounts)
                    .expect("已校验的 Future 规格不应重复注册或非法");
            }
        }
        // 与 `BacktestRunner::run()` 一致的撮合配置(parity 常量)
        engine.with_auto_rebalance(config.rebalance_threshold);
        engine.with_seed_liquidity(
            config.seed.half_spread,
            config.seed.depth_levels,
            config.seed.size_per_level,
        );
        Self {
            engine,
            registry: config.instruments_by_id.clone(),
            last_price: BTreeMap::new(),
            instruments: BTreeMap::new(),
            effective_targets: BTreeMap::new(),
            liquidated_before: HashSet::new(),
            frame_ts: Timestamp::from_nanos(0),
            oco_orders: HashMap::new(),
        }
    }

    /// 把引擎时钟与内核帧时间同时推进到 `ts`
    ///
    /// `ts` 是**网格时间戳(bar 起始时间)**,与 `BacktestRunner` 的
    /// `engine.set_clock(grid_ts)` 逐字对齐;`sample_bar_nav` 的打点也用它,
    /// 因此这里不能传收市时刻。
    pub fn set_clock(&mut self, ts: Timestamp) {
        self.frame_ts = ts;
        self.engine.set_clock(ts);
    }

    /// 本帧的网格时间戳
    pub fn frame_ts(&self) -> Timestamp {
        self.frame_ts
    }

    /// 账户当前权益(NAV)
    ///
    /// 口径 = `BacktestEngine::nav(frame_ts)` = 现金 + 逐仓保证金 + 持仓按本 bar
    /// mid 的市值 / 浮盈亏。这是只读查询,不推进任何账务状态。
    pub fn equity(&self) -> f64 {
        self.engine.nav(self.frame_ts)
    }

    /// 完整 ID 对应的合约规格；禁止以规格反查身份。
    pub fn instrument_spec(&self, instrument_id: &str) -> Option<&Instrument> {
        self.instruments.get(instrument_id)
    }

    /// 供 HostCtx 填充 ID→规格表。
    pub fn instruments_map(&self) -> HashMap<String, Instrument> {
        self.instruments
            .iter()
            .map(|(id, instrument)| (id.clone(), instrument.clone()))
            .collect()
    }

    /// 保存 ID 对应的合约规格，不改变行情/持仓状态。
    pub fn register_instrument_spec(&mut self, instrument_id: &str, instrument: Instrument) {
        self.instruments
            .insert(instrument_id.to_string(), instrument);
    }

    /// 完整 ID 对应的交易所原始代码；未注册时返回 None，禁止猜测拼接。
    pub fn raw_symbol(&self, instrument_id: &str) -> Option<&str> {
        self.registry.raw_symbol(instrument_id)
    }

    /// 当前持仓快照，键为完整 instrument_id（旧路径为 legacy label）。
    pub fn positions(&self) -> HashMap<String, f64> {
        self.instruments
            .keys()
            .filter_map(|id| {
                let qty = self.engine.get_position_for_id(id);
                (qty.abs() > 1e-12).then(|| (id.clone(), qty))
            })
            .collect()
    }

    /// 某品种的当前持仓(无持仓返回 0)
    pub fn get_position(&self, instrument: &Instrument) -> f64 {
        self.engine.get_position(instrument)
    }

    /// 成交明细累计条数（paper 运行期增量读取的游标锚点）
    pub fn fills_len(&self) -> usize {
        self.engine.fills_len()
    }

    /// 自游标 `cursor` 起的成交明细（append-only、不消费，语义见引擎同名方法）
    pub fn fills_since(&self, cursor: usize) -> &[FillRecord] {
        self.engine.fills_since(cursor)
    }

    /// 已配对交易累计条数（paper 运行期增量读取的游标锚点）
    pub fn trades_len(&self) -> usize {
        self.engine.trades_len()
    }

    /// 自游标 `cursor` 起的已配对交易（append-only、不消费，语义见引擎同名方法）
    pub fn trades_since(&self, cursor: usize) -> &[TradeRecord] {
        self.engine.trades_since(cursor)
    }

    /// 显式 ID 更新最新价；Instrument 仅保存规格。
    pub fn update_last_price_for_id(
        &mut self,
        instrument_id: &str,
        instrument: &Instrument,
        price: f64,
    ) {
        self.instruments
            .insert(instrument_id.to_string(), instrument.clone());
        self.last_price.insert(instrument_id.to_string(), price);
    }

    /// 旧 Rust 入口的 latest-price 包装。
    pub fn update_last_price(&mut self, instrument: &Instrument, price: f64) {
        self.update_last_price_for_id(&instrument.legacy_routing_id(), instrument, price);
    }

    /// 某品种的最新价（旧 Rust 便捷查询）。
    pub fn last_price(&self, instrument: &Instrument) -> Option<f64> {
        self.last_price_by_key(&instrument.legacy_routing_id())
    }

    /// 按账务 key 查最新价(预算缩放 / 资金费兜底用)
    pub fn last_price_by_key(&self, key: &str) -> Option<f64> {
        self.last_price.get(key).copied()
    }

    /// 全部已知品种的最新价（instrument_id -> price，供 `HostCtx` 回填）。
    pub fn last_price_map(&self) -> HashMap<String, f64> {
        self.last_price.clone().into_iter().collect()
    }

    /// `begin_bar_multi` 的 legs:所有已有最新价的品种
    ///
    /// 尚未出现真实 bar(未上市 / 数据缺口)的品种不参与 seed 与盯市,与
    /// `BacktestRunner` 的 `legs` 过滤条件一致。
    pub fn legs(&self) -> Vec<(String, Instrument, f64)> {
        self.instruments
            .iter()
            .filter_map(|(key, inst)| {
                self.last_price
                    .get(key)
                    .map(|p| (key.clone(), inst.clone(), *p))
            })
            .collect()
    }

    /// 快照引擎最近一次保证金检查中被强平的品种
    ///
    /// 引擎只保留「最近一次 `check_margin`」的结果,所以必须在
    /// `begin_bar_multi` 的自动 rebalance 之前取,否则本 bar 的强平信息会被
    /// 上一 bar 的清空覆盖。
    pub fn snapshot_liquidated(&mut self) {
        let mut ids = HashSet::new();
        for liquidation_key in self.engine.liquidated_symbols() {
            // 引擎现在直接记录账户 ID；旧 Rust 与完整 ID 均无需规格反查。
            ids.insert(liquidation_key.clone());
        }
        self.liquidated_before = ids;
    }

    /// 上一根 bar 被强平的品种 key 集合
    pub fn liquidated_before(&self) -> &HashSet<String> {
        &self.liquidated_before
    }

    /// bar 开始:seed 流动性 + 自动 rebalance + funding 调度 + NAV 采样
    ///
    /// 全部复用引擎实现;`sample_bar_nav` 在引擎内部完成,内核不要再调一次。
    pub fn begin_bar_multi(&mut self) {
        let legs = self.legs();
        self.engine.begin_bar_multi_for_id(legs);
    }

    /// 登记某品种本轮生效的目标数量(由 sink 的换算点写入)
    pub fn set_effective_target_for_id(
        &mut self,
        instrument_id: &str,
        instrument: &Instrument,
        quantity: f64,
    ) {
        self.instruments
            .insert(instrument_id.to_string(), instrument.clone());
        self.effective_targets
            .insert(instrument_id.to_string(), quantity);
    }

    /// 旧 Rust 策略的目标登记包装。
    pub fn set_effective_target(&mut self, instrument: &Instrument, quantity: f64) {
        self.set_effective_target_for_id(&instrument.legacy_routing_id(), instrument, quantity);
    }

    /// 本轮生效目标数量（instrument_id -> qty）
    pub fn effective_targets(&self) -> &BTreeMap<String, f64> {
        &self.effective_targets
    }

    /// 按比例缩放全部目标数量(组合资金约束)
    pub fn scale_effective_targets(&mut self, scale: f64) {
        for qty in self.effective_targets.values_mut() {
            *qty *= scale;
        }
    }

    /// Hold 决策的目标解析
    ///
    /// - 未命中 `liquidated_before`:什么都不做,沿用上一轮生效目标;
    /// - 命中(刚被强平):目标清零,避免 Hold 把旧目标原样写回去复活仓位。
    pub fn resolve_hold_for_id(&mut self, instrument_id: &str, instrument: &Instrument) {
        if self.liquidated_before.contains(instrument_id) {
            self.set_effective_target_for_id(instrument_id, instrument, 0.0);
        }
    }

    /// 旧 Rust 策略的 Hold 包装。
    pub fn resolve_hold(&mut self, instrument: &Instrument) {
        self.resolve_hold_for_id(&instrument.legacy_routing_id(), instrument);
    }

    /// 只把 `effective_targets` 写入引擎的 leg 目标，不触发 rebalance。
    ///
    /// NextOpen 在下一帧 `begin_bar_multi` 之前调用：随后 `begin_bar_multi`
    /// 内的自动 rebalance 会按新 bar 开盘 seed 的盘口成交本批目标。
    /// SameClose 通过 `apply_effective_targets` 间接使用。
    pub fn register_effective_targets(&mut self) {
        let targets: Vec<(String, Instrument, f64)> = self
            .effective_targets
            .iter()
            .filter_map(|(key, qty)| {
                self.instruments
                    .get(key)
                    .map(|inst| (key.clone(), inst.clone(), *qty))
            })
            .collect();
        for (instrument_id, instrument, qty) in targets {
            self.engine
                .set_target_position_for_id(&instrument_id, instrument, qty);
        }
    }

    /// 把本轮全部生效目标写入引擎并触发一次 rebalance
    ///
    /// `set_target_position` 只登记意图,必须再调 `rebalance_to_target(None)`
    /// 才真正撮合。bar_id guard 会让同 bar 的第二次 rebalance 变成 no-op,
    /// 这是「目标下一根 bar 生效」时序的一部分,不要绕过。
    pub fn apply_effective_targets(&mut self) {
        self.register_effective_targets();
        self.engine.rebalance_to_target(None);
    }

    /// 挂出（或替换）某品种的一张平仓型 OCO 条件单。
    pub fn submit_oco(&mut self, spec: OcoOrderSpec) -> Result<(), String> {
        spec.validate()?;
        let position = self.engine.get_position_for_id(&spec.instrument_id);
        let armed = match spec.exit_side {
            Side::Sell => position > 1e-12,
            Side::Buy => position < -1e-12,
        };
        self.oco_orders
            .insert(spec.instrument_id.clone(), ActiveOco { spec, armed });
        Ok(())
    }

    /// 撤销某品种当前挂出的 OCO 条件单（不存在时 no-op）。
    pub fn cancel_oco(&mut self, instrument_id: &str) {
        self.oco_orders.remove(instrument_id);
    }

    /// 在 bar 开盘目标执行之后评估所有 OCO。
    ///
    /// 休眠单在首次出现反向持仓时激活；已激活单在持仓归零/反手时自动撤销；
    /// 触发时按触发价全量平仓并清零 `effective_targets`，同时按 bar.close
    /// 重采样本帧 NAV。
    pub fn evaluate_oco(&mut self, frame: &GridFrame) -> Result<(), String> {
        if self.oco_orders.is_empty() {
            return Ok(());
        }
        for (instrument_id, instrument, bar) in &frame.bars {
            let Some(active) = self.oco_orders.get(instrument_id).cloned() else {
                continue;
            };
            let position = self.engine.get_position_for_id(instrument_id);
            let opposite = match active.spec.exit_side {
                Side::Sell => position > 1e-12,
                Side::Buy => position < -1e-12,
            };
            if !opposite {
                if active.armed {
                    self.oco_orders.remove(instrument_id);
                }
                continue;
            }
            let uses_bps = matches!(active.spec.stop_loss, TriggerPrice::AvgEntryBps(_))
                || matches!(active.spec.take_profit, TriggerPrice::AvgEntryBps(_));
            let avg_entry = if uses_bps {
                self.engine
                    .position_avg_entry_price_for_id(instrument_id)
                    .ok_or_else(|| format!("OCO {instrument_id}: 存在反向持仓但缺少有效开仓均价"))?
            } else {
                0.0
            };
            if let Some(price) = exit_price(&active.spec, avg_entry, bar) {
                self.oco_orders.remove(instrument_id);
                let closed =
                    self.engine
                        .close_position_at_price_for_id(instrument_id, instrument, price);
                if closed {
                    self.set_effective_target_for_id(instrument_id, instrument, 0.0);
                    self.engine.mark_bar_price_for_id(
                        instrument_id,
                        instrument.clone(),
                        bar.close.as_f64(),
                        frame.ts,
                    );
                }
            } else if !active.armed
                && let Some(stored) = self.oco_orders.get_mut(instrument_id)
            {
                stored.armed = true;
            }
        }
        Ok(())
    }

    /// 以指定价格更新某品种的 mark 并重采样本帧 NAV（显式 ID）。
    ///
    /// 供 NextOpen 在开盘成交前后和收盘时调用：mark_cache 决定
    /// `compute_nav` 的持仓估值，也供 `sink.submit` 换算目标数量使用。
    pub fn mark_bar_price_for_id(
        &mut self,
        instrument_id: &str,
        instrument: &Instrument,
        price: f64,
        ts: Timestamp,
    ) {
        self.engine
            .mark_bar_price_for_id(instrument_id, instrument.clone(), price, ts);
    }

    /// 推入资金费结算事件
    pub fn push_funding_for_id(
        &mut self,
        instrument_id: &str,
        instrument: Instrument,
        rate: f64,
        mark_price: f64,
        ts: Timestamp,
    ) {
        self.engine
            .push_funding_for_id(instrument_id, instrument, rate, mark_price, ts);
    }

    /// 旧 Rust funding 入口。
    pub fn push_funding(
        &mut self,
        instrument: Instrument,
        rate: f64,
        mark_price: f64,
        ts: Timestamp,
    ) {
        self.push_funding_for_id(
            &instrument.legacy_routing_id(),
            instrument,
            rate,
            mark_price,
            ts,
        );
    }

    /// 保证金检查与强平(未启用保证金时引擎侧 no-op)
    pub fn check_margin(&mut self) {
        self.engine.check_margin();
    }

    /// 记录当前 IF 原始 bar 时间，避免日线网格时钟导致审计日期早一天。
    pub fn set_future_bar_timestamp(&mut self, instrument_id: &str, timestamp_ns: i64) {
        self.engine
            .set_future_bar_timestamp(instrument_id, Timestamp::from_nanos(timestamp_ns));
    }

    /// 最后交易日开盘决策前撤销该合约的在途挂单。
    pub fn cancel_future_orders_on_last_trade_day(
        &mut self,
        instrument_id: &str,
        trade_date: &str,
    ) {
        self.engine
            .cancel_future_orders_on_last_trade_day(instrument_id, trade_date);
    }

    /// IF 日终结算、风险减仓与到期交割。
    pub fn process_future_day_end(
        &mut self,
        trade_date: &str,
        timestamp_ns: i64,
        settlements: &[(String, f64, String, i64)],
    ) -> Result<(), String> {
        self.engine
            .process_future_day_end(trade_date, timestamp_ns, settlements)
    }

    /// 是否启用了 IF 独立账本。
    pub fn has_future_accounting(&self) -> bool {
        self.engine.future_ledger().is_some()
    }

    /// 导出期货账户与事件的可序列化快照。
    pub fn future_report(&self) -> Option<axon_backtest::future::FutureReport> {
        self.engine.future_report()
    }

    /// 引擎内部队列还剩多少事件
    pub fn pending_events(&self) -> usize {
        self.engine.pending_events()
    }

    /// 单步处理引擎队列中的一个事件
    pub fn step(&mut self) {
        let _ = self.engine.step();
    }

    /// 排空引擎队列(与 `BacktestRunner` 的 `while pending > 0 { step }` 同义)
    pub fn drain(&mut self) {
        while self.pending_events() > 0 {
            self.step();
        }
    }

    /// 推入事件(订单 / 成交 / mark / funding 的账务入口)
    pub fn push_event(&mut self, event: Event) {
        self.engine.push_event(event);
    }

    /// 收尾:消费残余事件、EOD 强平、构造 `RunResult`
    ///
    /// 只由 `Kernel::finalize` 调用一次;`finished` 只由引擎的 `run()` 置位,
    /// 因此重复调用是幂等的。
    pub fn run(&mut self) -> RunResult {
        self.engine.run()
    }

    /// 测试专用:直接注入强平快照(真实强平路径的构造成本过高)
    #[cfg(test)]
    pub(crate) fn force_liquidated_for_test(&mut self, keys: HashSet<String>) {
        self.liquidated_before = keys;
    }
}
