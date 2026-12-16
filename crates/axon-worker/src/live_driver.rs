//! 实盘驱动：统一内核 × 真实交易所网关的接线层
//!
//! 装配状态机：`new`（构校验）→ `connect`（WS 握手 + 订阅）→ `start`（全新起跑）
//! 或 `resume`（journal 重演 + 对账守卫）→ 外层循环调 [`LiveDriver::tick`]
//! → `shutdown`（撤单 + 禁用下单）。
//!
//! # tick 节奏
//!
//! 外层（宿主应用的 Python 线程）按固定周期（建议 1s）调 [`LiveDriver::tick`]。
//! 注意回报有「落定落后一拍」的语义：WS 消息在 tick 尾部 `poll_external`
//! 时才被拉取处理，其产生的回流事件要等下一 tick 的 `step()` 才被内核消化。
//! 行情断流期间的缺口由泵记录，tick 中段用 REST 网关拉历史 bar 补灌
//! （见 `backfill_gap`，与 `paper_driver` 同构）。
//!
//! # 实时数据通路（v1 无后台任务）
//!
//! 本模块不 spawn 任何任务，WS 消息全靠拉取：tick 尾部
//! `Kernel::poll_external` → `LiveSink::poll` → `ExchangeGateway::poll_updates`
//! （同步 try_recv）。行情类消息转 fanout 供下一 tick 的 pump 排空，
//! 回报类消息在 sink 内走 OMS 簿记并 push_batch 回流事件。
//!
//! # 边界（v1）
//!
//! - 仅支持永续合约（`InstrumentMode::Swap`）+ 钱包口径（`AccountingMode::Wallet`），
//!   现货请走原 StrategyLoop；
//! - 风控默认 `LiveSink` 的 `AllowAllRisk`；`with_risk` 配置后 start 装配
//!   `EngineRiskCheck`（B3），resume 恢复路径不注入；
//! - 行情 fanout 通道满时新行情被丢弃（容量 4096，正常 tick 节奏不会触顶）；
//! - 多品种共享一个内核一个账本，不同品种收市 bar 乱序会 `Err`——v1 以单品种为主；
//! - 交易所成交流水审计只翻最近 1000 笔（`TRADES_PAGE_LIMIT`），更长的停机窗口
//!   依赖 `resume_guard` 对账差异告警兜底。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;

use chrono::Utc;
use rust_decimal::Decimal;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use tokio::sync::mpsc;

use axon_core::Instrument;
use axon_exchange::ability::session::ExchangeSession;
use axon_exchange::ability::types::{
    BalanceUpdate, ExchangeEvent, MarginCallAlert, PositionUpdate,
};
use axon_exchange::types::{OpenInterest, Side as ExchangeSide, Symbol as ExchangeSymbol};
use axon_kernel::{
    InstrumentMode, Journal, Kernel, KernelConfig, KernelError, ManifestPosition, RunManifest,
    StrategyHost, interval_to_nanos,
};
use axon_oms::{AccountingMode, Position as OmsPosition};
use axon_risk::RiskConfig;

use crate::backtest::instrument_key_for;
use crate::book_sampler::{BookRecorder, BookSampler, SharedBook};
use crate::exchange_gateway::ExchangeGateway;
use crate::live_sink::LiveSink;
use crate::pump::{Gap, KernelPump};
use crate::reconcile::{
    LocalSnapshot, ReconcileConfig, ReconcileReport, VenueSnapshot, reconcile, resume_guard,
};
use crate::risk_check::{EngineRiskCheck, EventRiskLimits, RiskHandle};

/// 行情 fan-out 通道容量：满即丢新增行情（tick 节奏下不会触顶）
const FANOUT_CHANNEL_CAPACITY: usize = 4096;
/// ponytail: 精确审计需游标全量拉取，v1 只翻最近 1000 笔，超长停机靠 resume_guard 告警兜底
const TRADES_PAGE_LIMIT: u32 = 1000;
/// 单次缺口补灌的最大拉取根数（`fetch_ohlcv` 无 since 参数、只能取最近 N 根）
const MAX_GAP_FETCH: usize = 1000;
/// resume 守卫拒绝错误的固定前缀。宿主 Python 侧
///（worker/resume_auto_recovery.py）按该前缀识别「可自动归档重启」，
/// 属跨语言弱契约：改前缀会静默破坏自动恢复。测试锁定。
const RESUME_GUARD_REJECT_PREFIX: &str = "恢复守卫拒绝继续交易";

/// start 阶段对交易所已有持仓的策略
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExistingPositions {
    /// freqtrade 式恢复精神（默认）：把残留持仓抄进影子账本带仓起跑，
    /// 并随 `RunManifest` 持久化，resume 重演时种回同一初始持仓
    #[default]
    Adopt,
    /// 保守选项：残留持仓即拒绝起跑（强制干净起点）
    Reject,
}

/// 统一内核的实盘驱动器
///
/// 持有 pump（行情 → 事件）、可选内核（connect 后 start/resume 才建立）
/// 与网关（start/resume 时 move 进 `LiveSink`）。
pub struct LiveDriver {
    /// 内核配置（构造时校验必须 `InstrumentMode::Swap`）
    config: KernelConfig,
    /// 会话所属交易所（构造期从 session 取一次；宿主据此确认装配口径）
    exchange_id: axon_exchange::types::ExchangeId,
    /// 影子保证金：钱包口径下的记账起始现金（USDT）
    shadow_cash: Decimal,
    /// 记账口径（构造时校验必须 `AccountingMode::Wallet`）
    accounting: AccountingMode,
    /// 订阅品种
    symbols: Vec<ExchangeSymbol>,
    /// 交易所网关；`start` / `resume` 成功后 move 进内救 sink，
    /// `connect` 前后均保留在此，便于错误路径放回重试
    gateway: Option<ExchangeGateway>,
    /// 行情泵（fanout 接收端在构造时接好）
    pump: KernelPump,
    /// instrument → 交易所 symbol 反查表，缺口补灌按 `gap.instrument` 找 fetch 入参
    by_instrument: Vec<(String, Instrument, ExchangeSymbol)>,
    /// REST 专用网关（断线缺口补灌）：与 sink 内主网关共享 session，但不取
    /// `take_market_rx` 单消费者通道，也从不 poll
    rest_gateway: ExchangeGateway,
    /// 统一内核；`tick` / `snapshot` / `shutdown` 要求已启动
    kernel: Option<Kernel>,
    /// B3 风控：start 时注入 LiveSink 的配置（None = 默认 AllowAllRisk，
    /// 行为同接线前）；`f64` 是单品种仓名义额上限，`None` 表示不做名义额检查
    risk: Option<(RiskConfig, Option<f64>)>,
    /// 事件驱动额外限制（频率/价格带）；仅在注入 risk 时生效
    event_risk_limits: Option<EventRiskLimits>,
    /// 各品种完整簿句柄（订阅失败的品种不在表中，策略读不到簿视图）
    books: HashMap<String, SharedBook>,
    /// 簿取样与 TTL 状态
    book_sampler: BookSampler,
    /// 可选 JSONL 簿录制器
    book_recorder: Option<BookRecorder>,
    /// start 成功后的引擎句柄，上层经它回灌当日盈亏（联动熔断）/ 跨日清零
    risk_handle: Option<RiskHandle>,
    /// 起跑时对交易所残留持仓的策略（Adopt 接管 / Reject 拒绝）
    existing_positions: ExistingPositions,
    /// 单笔订单最小名义价值（USDT，0 = 不预检）；start 时透传给 LiveSink
    min_notional: f64,
    /// 统一事件接收端（`take_event_rx` 的单消费者）；None = 会话未提供事件口
    event_rx: Option<mpsc::Receiver<ExchangeEvent>>,
    /// 统一事件口的滚动状态（账户缓存 / 对账计数 / 最近对账报告）
    events: SessionEventState,
    /// 本 run 的对账窗口起点（毫秒）：resume = journal 首条记录时刻，start =
    /// 起跑时刻。SessionRebuilt 的成交流水对账用它圈 REST 拉取窗口，防长跑
    /// 账户把窗口外历史成交整体误报 missing_fills（worker_3 117 笔误报教训）
    reconcile_since_ms: Option<i64>,
}

impl LiveDriver {
    /// 构造驱动器：校验品种口径与记账模式，接好行情 fan-out
    ///
    /// v1 仅支持永续 + 钱包口径，其余配置直接报错（现货请走原 StrategyLoop）。
    pub fn new(
        session: Arc<tokio::sync::Mutex<Box<dyn ExchangeSession>>>,
        config: KernelConfig,
        accounting: AccountingMode,
        shadow_cash: f64,
        symbols: Vec<String>,
        existing_positions: ExistingPositions,
    ) -> Result<Self, String> {
        if !matches!(config.instrument_mode, InstrumentMode::Swap { .. }) {
            return Err(
                "LiveDriver v1 仅支持永续合约（Swap），现货请走原 StrategyLoop".to_string(),
            );
        }
        if !matches!(accounting, AccountingMode::Wallet) {
            return Err("LiveDriver v1 仅支持钱包口径（Wallet）记账".to_string());
        }
        if symbols.is_empty() {
            return Err("至少需要一个交易品种".to_string());
        }
        // 行情订阅按 config.interval 参数化（装配期经
        // BinanceSession::set_kline_interval 归入会话），非法周期串会被
        // Binance 静默忽略（订阅成功、零推送），构造期拒绝
        if interval_to_nanos(&config.interval).is_none() {
            return Err(format!(
                "不支持的 interval 周期串（只认小写 s/m/h/d/w 后缀，如 \"1m\"/\"15m\"/\"1h\"）: {}",
                config.interval
            ));
        }
        let shadow_cash = Decimal::from_f64(shadow_cash)
            .ok_or_else(|| format!("影子保证金不是有效数字: {shadow_cash}"))?;
        // instrument → 交易所 symbol 反查表（缺口补灌按 gap.instrument 反查）
        let by_instrument = symbols
            .iter()
            .map(|sym| {
                if config.instruments_by_id.is_empty() {
                    let instrument = config.instrument_mode.instrument(&instrument_key_for(sym));
                    let instrument_id = instrument.legacy_routing_id();
                    Ok((instrument_id, instrument, ExchangeSymbol(sym.clone())))
                } else {
                    if sym.contains('.') {
                        return Err(format!(
                            "交易所订阅列表收到了完整 instrument_id {sym}；必须先映射为 raw symbol"
                        ));
                    }
                    let instrument_id = config.instruments_by_id.id_for_raw_symbol(sym)?;
                    let instrument = config
                        .instruments_by_id
                        .instrument(instrument_id)
                        .cloned()
                        .ok_or_else(|| format!("instrument_id {instrument_id} 缺少规格"))?;
                    Ok((
                        instrument_id.to_string(),
                        instrument,
                        ExchangeSymbol(sym.clone()),
                    ))
                }
            })
            .collect::<Result<Vec<_>, String>>()?;
        let symbols = symbols.into_iter().map(ExchangeSymbol).collect();

        // fan-out 接收端交给 pump（按构造口径解析品种），发送端交给网关；
        // 另备一个 REST 专用网关，只做断线缺口的历史 bar 补拉。
        // 统一事件通道在装配期单次取走，tick 第 3.5 步同步消费（本驱动无
        // 后台任务）：会话重连在该通道发 SessionRebuilt（对账触发器），
        // 账户域事件（Balance/Position/MarginCall）上最近值缓存。
        let (fanout_tx, fanout_rx) = mpsc::channel(FANOUT_CHANNEL_CAPACITY);
        // 会话身份与事件口在同一次加锁里取出：`exchange_id` 只作观测（宿主
        // 用来确认装配到的交易所），不参与任何路由决策。
        let (exchange_id, event_rx) = {
            let guard = session.blocking_lock();
            (guard.exchange(), guard.take_event_rx())
        };
        let gateway = ExchangeGateway::shared(session.clone())?
            .with_instrument_ids(config.instruments_by_id.clone())
            .with_market_data_fanout(fanout_tx);
        let rest_gateway = ExchangeGateway::shared_rest_only(session)?
            .with_instrument_ids(config.instruments_by_id.clone());
        let pump_routes = by_instrument
            .iter()
            .map(|(instrument_id, instrument, raw)| {
                (instrument_id.clone(), instrument.clone(), raw.0.clone())
            });
        let pump = KernelPump::with_instrument_mode(fanout_rx, config.instrument_mode.clone())
            .with_instrument_routes(pump_routes);
        Ok(Self {
            config,
            exchange_id,
            shadow_cash,
            accounting,
            symbols,
            by_instrument,
            gateway: Some(gateway),
            rest_gateway,
            pump,
            kernel: None,
            risk: None,
            risk_handle: None,
            event_risk_limits: None,
            books: HashMap::new(),
            book_sampler: BookSampler::default(),
            book_recorder: None,
            existing_positions,
            min_notional: 0.0,
            event_rx,
            events: SessionEventState::default(),
            reconcile_since_ms: None,
        })
    }

    /// 注入 pre-trade 风控（B3）：start 时装配进 LiveSink
    ///
    /// `max_position_value` 是单品种目标净仓的金额上限（金额口径；None = 不查）。
    /// 不调用此方法时 LiveSink 用默认 `AllowAllRisk`，行为同接线前。
    /// 注意 resume 恢复路径不装配风控（恢复会话优先对账放行）。
    pub fn with_risk(mut self, config: RiskConfig, max_position_value: Option<f64>) -> Self {
        self.set_risk(config, max_position_value);
        self
    }

    /// 非消耗版装配（pyo3 绑定层复用）：driver 已在锁里，无法走 consuming builder
    pub fn set_risk(&mut self, config: RiskConfig, max_position_value: Option<f64>) {
        self.risk = Some((config, max_position_value));
    }

    /// 设置事件驱动额外限制（频率/价格带）；需先 `with_risk`/`set_risk`。
    /// resume 恢复路径不装配策略，因此该配置不影响恢复对账语义。
    pub fn set_event_risk_limits(&mut self, limits: EventRiskLimits) {
        self.event_risk_limits = Some(limits);
    }

    /// 启用盘口 JSONL 录制（追加写；仅 seq 推进时记录）。打开失败返回错误，
    /// 写入过程中失败只熔断录制，不影响交易。
    pub fn with_book_recording(
        mut self,
        path: impl AsRef<std::path::Path>,
    ) -> Result<Self, String> {
        let recorder = BookRecorder::open(path).map_err(|e| format!("打开簿录制文件失败: {e}"))?;
        self.book_recorder = Some(recorder);
        Ok(self)
    }

    /// 非消耗版装配（pyo3 绑定层复用）：设置单笔订单最小名义价值预检（USDT，0 = 关闭）
    ///
    /// start 时透传给 LiveSink；resume 路径**不**透传——重演期重决策的开销单
    /// 被过滤会与首跑账目不一致，恢复对账会出假阳性
    pub fn set_min_notional(&mut self, min_notional: f64) {
        self.min_notional = min_notional.max(0.0);
    }

    /// start 成功后的风控引擎句柄（未注入风控时为 None）
    pub fn risk_handle(&self) -> Option<&RiskHandle> {
        self.risk_handle.as_ref()
    }

    /// 本驱动装配到的交易所（构造期从会话取一次，供宿主核对口径）
    pub fn exchange_id(&self) -> axon_exchange::types::ExchangeId {
        self.exchange_id
    }

    /// 连接交易所并订阅品种（幂等安全：失败时网关放回可重试）
    pub fn connect(&mut self) -> Result<(), String> {
        let gateway = self
            .gateway
            .take()
            .ok_or_else(|| "驱动器网关缺失".to_string())?;
        let mut gateway = gateway;
        let outcome = gateway
            .connect_sync()
            .and_then(|()| gateway.subscribe(&self.symbols, &self.config.interval));
        // 簿订阅是策略只读视图的增强项：交易所不支持/订阅失败只告警，不阻断
        // 主流程（bar 与下单不依赖簿）。
        if outcome.is_ok() {
            for symbol in &self.symbols {
                match gateway.subscribe_book(symbol) {
                    Ok(book) => {
                        let instrument_id = if self.config.instruments_by_id.is_empty() {
                            let instrument = self
                                .config
                                .instrument_mode
                                .instrument(&crate::backtest::instrument_key_for(&symbol.0));
                            instrument.legacy_routing_id()
                        } else {
                            match self.config.instruments_by_id.id_for_raw_symbol(&symbol.0) {
                                Ok(id) => id.to_string(),
                                Err(err) => {
                                    tracing::warn!(%err, symbol = %symbol.0, "簿订阅无法映射唯一 instrument_id，跳过");
                                    continue;
                                }
                            }
                        };
                        self.books.insert(instrument_id, book);
                    }
                    Err(err) => {
                        tracing::warn!(%err, symbol = %symbol.0, "簿订阅失败，策略簿视图不可用")
                    }
                }
            }
        }
        // 成败都放回：调用方对失败可整体重试
        self.gateway = Some(gateway);
        outcome
    }

    /// 全新起跑：建内核、挂 journal、注册策略宿主
    ///
    /// start 前先做交易所侧体检（base 都要求 connect 已完成，走同一 REST 通道）：
    /// - 影子基线钉到真实钱包余额（`total_balance - unrealized_pnl`，与 resume
    ///   对账的 venue 口径一致）。拉取失败 fail-fast 放回网关可重试——影子基线
    ///   拒绝回退兜底值，基线错位正是重启后对账假阳性的根源；
    /// - 账户已有持仓时的处理由 [`ExistingPositions`] 决定：默认 `Adopt` 把残留持仓
    ///   抄进影子账本带仓起跑（随 manifest 持久化，resume 重演种回同一份）；
    ///   `Reject` 保留干净起点守卫（带仓跑会让 resume 对账必然断裂）。
    ///
    /// journal 建立失败属启动期硬故障（kernel 连 sink 一起 drop，网关随之释放），
    /// 需重建 LiveDriver 重 connect。
    pub fn start(
        &mut self,
        journal_path: &Path,
        hosts: Vec<Box<dyn StrategyHost>>,
    ) -> Result<(), String> {
        if self.kernel.is_some() {
            return Err("内核已启动，不可重复 start".to_string());
        }
        if hosts.is_empty() {
            return Err("至少需要一个策略宿主".to_string());
        }
        let gateway = self
            .gateway
            .take()
            .ok_or_else(|| "驱动器网关缺失，请先 connect".to_string())?;
        // 影子基线 = 交易所真实钱包余额；initial_cash 只是调用方的预算语义，
        // 直接当基线会让「影子账本起点 ≠ 交易所钱包」，resume 对账第一天就验不过
        let shadow_cash = match venue_cash(&gateway) {
            Ok(cash) => cash,
            Err(e) => {
                // 网关放回：重试走完整的 connect → start
                self.gateway = Some(gateway);
                return Err(format!(
                    "start 前拉取交易所钱包余额失败，拒绝以兜底值建立影子基线: {e}"
                ));
            }
        };
        // 带仓起跑策略：Reject 走干净起点守卫；Adopt（默认）把交易所残留持仓
        // 抄进影子账本。采集与解析都在 sink 构造（gateway move 进 sink）之前完成，
        // 失败时网关放回可整体重试
        let adopted = match self.existing_positions {
            ExistingPositions::Adopt => collect_positions(&gateway, &self.config.instruments_by_id)
                .and_then(|collected| seed_positions(&collected).map(|oms| (collected, oms))),
            ExistingPositions::Reject => {
                check_no_positions(&gateway).map(|()| (Vec::new(), Vec::new()))
            }
        };
        let (manifest_positions, oms_positions) = match adopted {
            Ok(positions) => positions,
            Err(e) => {
                // 网关放回：重试走完整的 connect → start
                self.gateway = Some(gateway);
                return Err(format!("start 前交易所持仓体检失败: {e}"));
            }
        };
        let sink = LiveSink::new(Box::new(gateway), shadow_cash)
            .with_accounting_mode(self.accounting)
            .with_instrument_mode(self.config.instrument_mode.clone())
            .with_instrument_ids(self.config.instruments_by_id.clone())
            .with_initial_positions(oms_positions)
            .map_err(|e| format!("初始化 live 持仓失败: {e}"))?
            .with_min_notional(self.min_notional);
        // B3：有风控配置则装配 EngineRiskCheck 并留出句柄供 pnl 回灌；
        // 无配置保持 AllowAllRisk（opt-in，行为不变）
        let sink = if let Some((risk_config, max_position_value)) = self.risk.take() {
            let (mut check, handle) = EngineRiskCheck::new(risk_config, max_position_value);
            if let Some(limits) = self.event_risk_limits.take() {
                check = check.with_event_limits(limits);
            }
            self.risk_handle = Some(handle);
            sink.with_risk(Box::new(check))
        } else {
            sink
        };
        let mut kernel = Kernel::new(self.config.clone(), Box::new(sink));
        // 实际生效的影子基线随 manifest 落 journal 首行，resume 读回同一值：
        // 重演起点必须等于首跑起点，兜底值只在旧 journal 缺字段时凑数
        let manifest = RunManifest {
            shadow_cash: Some(shadow_cash.to_string()),
            initial_positions: (!manifest_positions.is_empty()).then_some(manifest_positions),
            ..RunManifest::default()
        };
        kernel.set_manifest(manifest);
        for host in hosts {
            kernel.add_host(host);
        }
        // journal 是崩溃恢复的根基，建立失败直接 fail-fast
        if let Err(e) = kernel.attach_journal(journal_path) {
            return Err(format!(
                "journal 建立失败（属启动期硬故障，需重建 LiveDriver 重 connect）: {e}"
            ));
        }
        // 对账窗口起点 = 本 run 起跑时刻：SessionRebuilt 的 REST 成交流水
        // 拉取从这之后开始，既覆盖本 run 全部成交，又排除起跑前的历史流水
        self.reconcile_since_ms = Some(Utc::now().timestamp_millis());
        self.kernel = Some(kernel);
        Ok(())
    }

    /// 崩溃恢复：重演 journal → 本地快照 → 交易所对账 → 守卫放行
    ///
    /// 守卫拒绝（持仓/资金断裂）时网关放回本结构，人工核对后可整体重试。
    pub fn resume(
        &mut self,
        journal_path: &Path,
        hosts: Vec<Box<dyn StrategyHost>>,
    ) -> Result<ReconcileReport, String> {
        if self.kernel.is_some() {
            return Err("内核已启动，不可重复 resume".to_string());
        }
        if hosts.is_empty() {
            return Err("至少需要一个策略宿主".to_string());
        }
        let mut gateway = self
            .gateway
            .take()
            .ok_or_else(|| "驱动器网关缺失，请先 connect".to_string())?;
        match Self::resume_attempt(
            &mut gateway,
            journal_path,
            hosts,
            &self.config,
            self.shadow_cash,
            self.accounting,
            &self.symbols,
        ) {
            Ok((mut kernel, report, since_ms)) => {
                // Ok 之后无失败点：把真实网关挂回 sink，供后续下单与 poll_updates
                let sink = kernel
                    .sink_mut()
                    .as_any_mut()
                    .downcast_mut::<LiveSink>()
                    .expect("resume_attempt 构造的 sink 必为 LiveSink");
                sink.set_gateway(Box::new(gateway));
                // 对账窗口起点沿袭 resume 口径（journal 首条时刻）：恢复后
                // SessionRebuilt 的成交流水对账与恢复对账圈同一个窗口
                self.reconcile_since_ms = since_ms;
                self.kernel = Some(kernel);
                Ok(report)
            }
            Err(e) => {
                // 对账失败/守卫拒绝时放回网关，人工介入后可整体重试
                self.gateway = Some(gateway);
                Err(e)
            }
        }
    }

    /// resume 七步：预读 journal → ReplaySink → 重演 → 本地快照 → 交易所体检
    /// → 对账 → 守卫放行
    fn resume_attempt(
        gateway: &mut ExchangeGateway,
        journal_path: &Path,
        hosts: Vec<Box<dyn StrategyHost>>,
        config: &KernelConfig,
        shadow_cash: Decimal,
        accounting: AccountingMode,
        symbols: &[ExchangeSymbol],
    ) -> Result<(Kernel, ReconcileReport, Option<i64>), String> {
        // ① 预读 journal：恢复 manifest 供 set_manifest；entries 的首条时间戳
        //     还作为 ⑤ 交易所成交流水的对账窗口起点
        let (manifest, entries) =
            Journal::open(journal_path).map_err(|e| format!("journal 预读失败: {e}"))?;
        // ①' 重演基线：start 已把首跑实际生效的影子基线（交易所钱包余额）落进
        //     manifest 首行，优先取它；旧 journal 缺字段回退调用方传入值（行为
        //     不变）。字段非法 = 文件被手改，直接拒绝不猜。
        let replay_cash = match &manifest.shadow_cash {
            Some(raw) => raw
                .parse::<Decimal>()
                .map_err(|_| format!("journal manifest 的影子基线不是合法十进制数: {raw}"))?,
            None => shadow_cash,
        };
        // ②' adopt 接管的初始持仓：首跑已随 manifest 落 journal 首行，重演必须
        //     种回同一份，才能维持「影子持仓 = 初始持仓 + 成交效果 = 交易所持仓」；
        //     旧 journal 缺字段读回 None（行为不变），字段非法 = 文件被手改，拒绝不猜
        let replay_positions = match &manifest.initial_positions {
            Some(list) => seed_positions(list)?,
            None => Vec::new(),
        };
        // ② 重演期用假网关的 sink（避免重演的 place_order 打真实交易所）
        let sink = LiveSink::for_replay(replay_cash)
            .with_accounting_mode(accounting)
            .with_instrument_mode(config.instrument_mode.clone())
            .with_instrument_ids(config.instruments_by_id.clone())
            .with_initial_positions(replay_positions)
            .map_err(|e| format!("恢复 live 持仓失败: {e}"))?;
        // ③ 建内核并重演
        let mut kernel = Kernel::new(config.clone(), Box::new(sink));
        kernel.set_manifest(manifest);
        for host in hosts {
            kernel.add_host(host);
        }
        kernel
            .resume_replay(journal_path)
            .map_err(|e| format!("journal 重演失败: {e}"))?;
        // ④ 本地快照（重演后 sink 内的账面）
        let local = Self::local_snapshot(&kernel)?;
        // ④' 从重演出的 OMS 历史重建网关「累计→增量」状态：last_filled 只在
        //     内存里，重启即空；不从重演恢复的话，恢复后同一订单的下一笔
        //     回报会以 0 为基准算出虚增的增量，把已恢复的成交重复记账。
        let replayed = kernel
            .sink()
            .as_any()
            .downcast_ref::<LiveSink>()
            .expect("LiveDriver 的 sink 必为 LiveSink");
        gateway.restore_last_filled(&replayed.oms().snapshot().order_history);
        // ⑤ 交易所体检（此时 gateway 未 move，失败可整体重试）
        // fill 对账窗口从本 run 的首条 journal 记录起：fetch_my_trades 不带
        // since 只回最近 N 笔，长跑账户会把窗口外历史成交全部报成
        // missing_fills（worker_3 实测 117 笔误报全源于此）。空 journal（首启
        // 前崩溃等极端场景）退回全量拉取，保守不漏。
        let since_ms = entries
            .first()
            .map(|entry| entry.event.timestamp().nanos / 1_000_000);
        let venue = fetch_venue_snapshot(
            gateway,
            symbols,
            since_ms,
            &config.instruments_by_id,
            &config.instrument_mode,
        )?;
        // ⑥⑦ 对账 + 守卫
        let report = reconcile(&local, &venue, &ReconcileConfig::default());
        if let Err(e) = resume_guard(&report) {
            // 守卫拒绝必须让人工有据可依：把报告（含 local/venue 现金对比）落盘
            // 到 journal 旁，错误信息同时带上现金明细；落盘失败只附注，不掩盖
            // 守卫主错误
            let mut reason = e;
            if let Some(c) = &report.cash_break {
                reason.push_str(&format!(
                    ": 现金 本地 {} vs 交易所 {}（venue-本地 {:+}）",
                    c.local, c.venue, c.diff
                ));
            }
            let report_path = journal_path.with_extension("reconcile.json");
            let retry = match report.write_json(&report_path) {
                Ok(p) => format!("（对账报告已落盘: {}）", p.display()),
                Err(io) => format!("（对账报告落盘失败: {io}）"),
            };
            return Err(format!(
                "{RESUME_GUARD_REJECT_PREFIX}，请人工核对持仓与资金后重试 resume: {reason}{retry}"
            ));
        }
        // 成功对账同样落盘（P1-02）：ok 报告按 journal 文件名区分（多 worker
        // 同目录不互踩），供 Python 侧对账读取器/审计消费。落盘失败静默——
        // 报告仍在返回值里，文件缺失即读取器可观测的"未落盘"信号
        let ok_path = journal_path.with_extension("reconcile_last_ok.json");
        let _ = report.write_json(&ok_path);
        Ok((kernel, report, since_ms))
    }

    /// 推进一拍：泵行情 → 断线补齐 → 步进 → 统一事件口 → 尾部拉 WS 消息
    ///
    /// 顺序依据数据通路：WS 消息只在尾部 `poll_external` 被拉取
    /// （行情转 fanout 供下一 tick、回报即时簿记并回流），
    /// 回流的消化发生在下一 tick 的 `step()` 循环里。
    /// 统一事件口（会话重建 / 账户域事件 / 直通回报）在尾部拉取**之前**
    /// 消费：`ExchangeEvent::Order` 直通簿记入两段式暂存后，与通道回报
    /// 一并由本拍尾部 `poll_external` 落 journal 并应用；`SessionRebuilt`
    /// 的排空与对账也必须在尾部拉取前完成，行序才与事件到达序一致。
    pub fn tick(&mut self) -> Result<(), String> {
        let kernel = self
            .kernel
            .as_mut()
            .ok_or_else(|| "内核未启动，请先 start/resume".to_string())?;
        // 1. 泵走 fanout 里攒的行情，转成外部事件入队
        let batch = self.pump.drain();
        for event in batch.events {
            kernel.enqueue_external(event, None).map_err(kerr)?;
        }
        // 泵侧质量计数逐拍同步给内核（绝对值覆盖，幂等）：随 KernelResult 上浮、
        // run 结束时写 quality 侧车。纯观测，不影响事件流。
        kernel.set_quality_report(self.pump.quality());
        // 2. 断线补齐：行情断流期间的缺口由泵记录，REST 拉回历史 bar 灌进
        //    同一条管道（EventQueue 按收市时刻插到正确历史位置）
        for gap in self.pump.gaps().to_vec() {
            backfill_gap(
                &mut self.pump,
                &self.rest_gateway,
                kernel,
                &self.by_instrument,
                &gap,
            )?;
        }
        // 3. 步进消化（含上一 tick 回流的回报事件）
        // 3.05 取样完整簿注入 ctx（try_read 失败不阻塞）；录制仅在 seq 推进时写。
        self.book_sampler.sync_to_kernel(
            kernel,
            &self.books,
            std::time::Instant::now(),
            self.book_recorder.as_mut(),
        );
        while kernel.step().map_err(kerr)? {}
        // 3.5 统一事件口：SessionRebuilt 触发排空 + 全量对账，账户域事件上
        //    缓存，Order 回报直通簿记（自由函数：调用点把 self 拆成不相交字段借用）
        consume_session_events(
            self.event_rx.as_mut(),
            kernel,
            &self.rest_gateway,
            &self.symbols,
            &self.config.instruments_by_id,
            &self.config.instrument_mode,
            self.reconcile_since_ms,
            &mut self.events,
        );
        // 3.75 衍生数据轮询（M5）：OI 定期拉取，funding 从推流事件落缓存
        //    （自由函数：同 3.5 的借用拆分模式）
        poll_open_interest(
            &self.rest_gateway,
            &self.symbols,
            Utc::now().timestamp_millis(),
            &mut self.events,
        );
        // 4. 尾部拉取：WS 回报入 OMS 簿记 + 行情转 fanout
        kernel.poll_external().map_err(kerr)
    }

    /// 本地账面快照（钱包口径）
    pub fn snapshot(&self) -> Result<LocalSnapshot, String> {
        let kernel = self
            .kernel
            .as_ref()
            .ok_or_else(|| "内核未启动，请先 start/resume".to_string())?;
        Self::local_snapshot(kernel)
    }

    /// M5 衍生数据最近值视图（独立通道，不并入 reconcile 快照）：
    /// OI 轮询池 + 推流资金费（仅受管品种）。宿主 Python 经 py `deri_view()`
    /// 读取；两缓存都与账务无关，只作前端表格列与诊断。
    pub fn deri_view(
        &self,
    ) -> (
        &BTreeMap<String, OpenInterest>,
        &BTreeMap<String, FundingRecord>,
    ) {
        (&self.events.open_interest, &self.events.funding)
    }

    fn local_snapshot(kernel: &Kernel) -> Result<LocalSnapshot, String> {
        let sink = kernel
            .sink()
            .as_any()
            .downcast_ref::<LiveSink>()
            .expect("LiveDriver 的 sink 必为 LiveSink");
        Ok(LocalSnapshot::from_sink(sink))
    }

    /// 收尾：撤单并禁用后续下单（内核保留可继续 snapshot 审计）
    ///
    /// 停机收口顺带把泵的末拍质量计数收进内核并落观测：有 journal 路径写
    /// `<stem>.quality.json` 侧车（resume 路径未 attach journal 则退化为日志）。
    /// 观测落盘与 sink 停机互不阻断：即使 `sink.shutdown()` 失败也先把计数收口。
    pub fn shutdown(&mut self) -> Result<(), String> {
        let kernel = self
            .kernel
            .as_mut()
            .ok_or_else(|| "内核未启动，请先 start/resume".to_string())?;
        let shutdown_result = {
            let sink = kernel
                .sink_mut()
                .as_any_mut()
                .downcast_mut::<LiveSink>()
                .expect("LiveDriver 的 sink 必为 LiveSink");
            sink.shutdown()
        };
        // 末拍计数绝对值覆盖（幂等），随后按 journal 可用性落侧车 / 日志
        kernel.set_quality_report(self.pump.quality());
        kernel.flush_quality_sidecar();
        shutdown_result
    }
}

/// `KernelError` → `String` 的统一映射
fn kerr(e: KernelError) -> String {
    e.to_string()
}

/// 把一个缺口的最新历史 bar 拉回来灌进内核（`tick` 第 2 步的落点）
///
/// 自由函数而非 `LiveDriver` 方法：调用点同时借出 kernel / pump /
/// rest_gateway / by_instrument 四个字段，self 方法会立刻撞借用检查。
/// 与 `paper_driver::backfill_gap` 同构，差别只在 REST 走专用网关
/// （下单主网关已 move 进 sink，无法从此处借出）。品种不在反查表里
/// 只告警跳过——缺口理论不该来自未声明品种，兜底不炸 tick。
fn backfill_gap(
    pump: &mut KernelPump,
    gateway: &ExchangeGateway,
    kernel: &mut Kernel,
    by_instrument: &[(String, Instrument, ExchangeSymbol)],
    gap: &Gap,
) -> Result<(), String> {
    let Some((_, _, symbol)) = by_instrument
        .iter()
        .find(|(instrument_id, _, _)| *instrument_id == gap.instrument_id)
    else {
        tracing::warn!(instrument = ?gap.instrument, "kernel live: 缺口品种不在声明表里，跳过补灌");
        return Ok(());
    };
    let Some(interval_ns) = interval_to_nanos(&gap.interval) else {
        return Ok(());
    };
    // ponytail: naive heuristic — fetch_ohlcv 只能拉「最近 N 根」（无 since 参数），
    // limit 按缺失根数 +2 根余量；缺口跨度超 MAX_GAP_FETCH 时只覆盖最近一段，
    // 剩余缺口保留待后续 tick 继续补。升级路径 = fetch_ohlcv 加 since 按区间拉
    let missing = (((gap.end.nanos - gap.start.nanos) / interval_ns).clamp(1, MAX_GAP_FETCH as i64)
        as usize)
        + 2;
    let bars = gateway.fetch_ohlcv(symbol, &gap.interval, missing)?;
    if bars.is_empty() {
        return Ok(());
    }
    let batch = pump.replay_bars(symbol, &gap.interval, &bars);
    for event in batch.events {
        kernel.enqueue_external(event, None).map_err(kerr)?;
    }
    Ok(())
}

/// 拉取交易所钱包口径现金（`total_balance - unrealized_pnl`）
///
/// 与 `fetch_venue_snapshot` 的 cash 口径一致，start 用它钉影子基线
/// （Decimal 全程无 f64 往返，`to_string` 落 manifest 保精度）。
fn venue_cash(gateway: &ExchangeGateway) -> Result<Decimal, String> {
    let account = gateway.account_info()?;
    Ok(account.total_balance - account.unrealized_pnl)
}

/// 干净起点守卫：start 时交易所不应有任何持仓
///
/// 过滤口径与 `fetch_venue_snapshot` 一致（近零视为空仓），残留持仓进入
/// 报错清单供人工核对——影子 OMS 从零记仓，带仓起跑必然埋下对账断裂。
fn check_no_positions(gateway: &ExchangeGateway) -> Result<(), String> {
    let leftovers: Vec<String> = gateway
        .positions()?
        .iter()
        .filter(|p| p.quantity.abs().to_f64().unwrap_or(0.0) > f64::EPSILON)
        .map(|p| {
            let side = match p.side {
                ExchangeSide::Buy => "long",
                ExchangeSide::Sell => "short",
            };
            format!("{} {} {}", p.symbol.0, side, p.quantity)
        })
        .collect();
    if leftovers.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "start 要求干净起点，但交易所已有持仓（影子账本从零记仓，带仓起跑会让 resume 对账必然失败，请先人工处理持仓）: {leftovers:?}"
        ))
    }
}

/// 读取交易所残留持仓，折算成 adopt 接管的 manifest 单元
///
/// Buy 为正 / Sell 为负、同品种互抵取净额、近零过滤——口径与
/// `fetch_venue_snapshot` 严格一致（对账恒等式靠这个一致性成立）。
/// ponytail: 双向持仓互抵后均价取最后一腿，属启发式；单向真实持仓（常态）
/// 该值即交易所 avg_entry_price，精确。
fn collect_positions(
    gateway: &ExchangeGateway,
    registry: &axon_kernel::InstrumentRegistry,
) -> Result<Vec<ManifestPosition>, String> {
    // key → (带符号净额, 均价)
    let mut net: BTreeMap<String, (Decimal, Decimal)> = BTreeMap::new();
    for position in gateway.positions()? {
        let signed = match position.side {
            ExchangeSide::Buy => position.quantity,
            ExchangeSide::Sell => -position.quantity,
        };
        // manifest 存 BASE/QUOTE（非 registry 路径）：`with_initial_positions`
        // 播种时会按 instrument_mode 重新派生 `legacy_routing_id()` 作为 OMS
        // 持仓 key，这里若直接写 legacy_routing_id 会被二次加后缀
        let key = if registry.is_empty() {
            instrument_key_for(&position.symbol.0)
        } else {
            registry
                .id_for_raw_symbol(&position.symbol.0)
                .map_err(|err| format!("交易所持仓无法映射：{err}"))?
                .to_string()
        };
        let entry = net
            .entry(key)
            .or_insert((Decimal::ZERO, position.avg_entry_price));
        entry.0 += signed;
        entry.1 = position.avg_entry_price;
    }
    Ok(net
        .into_iter()
        .filter(|(_, (quantity, _))| quantity.abs().to_f64().unwrap_or(0.0) > f64::EPSILON)
        .map(|(instrument_id, (quantity, avg_price))| ManifestPosition {
            instrument_id,
            quantity: quantity.to_string(),
            avg_price: avg_price.to_string(),
        })
        .collect())
}

/// manifest 持仓单元 → OMS 持仓（String 解析 Decimal，不经 f64 往返）
///
/// 同一转换在 start 首跑与 resume 重演两个路径复用，保证两边账本口径一致。
fn seed_positions(manifest_positions: &[ManifestPosition]) -> Result<Vec<OmsPosition>, String> {
    manifest_positions
        .iter()
        .map(|p| {
            let quantity = p.quantity.parse::<Decimal>().map_err(|_| {
                format!(
                    "manifest 持仓数量不是合法十进制数: {} {}",
                    p.instrument_id, p.quantity
                )
            })?;
            let avg_price = p.avg_price.parse::<Decimal>().map_err(|_| {
                format!(
                    "manifest 持仓均价不是合法十进制数: {} {}",
                    p.instrument_id, p.avg_price
                )
            })?;
            Ok(OmsPosition {
                // 旧 journal 的 raw/legacy 值仅用于恢复；新 manifest 已写完整 ID。
                instrument_id: p.instrument_id.clone(),
                quantity,
                avg_price,
                realized_pnl: Decimal::ZERO,
                updated_at: Utc::now(),
            })
        })
        .collect()
}

/// 拉取交易所侧快照：带符号持仓 + 钱包现金 + 成交流水 id 集合
///
/// 口径与 `LocalSnapshot::from_sink` 严格对齐（|q| 过滤、BASE/QUOTE 键、
/// 现金扣除未实现盈亏），否则对账必然假阳性。
///
/// `since_ms`：本 run 的对账窗口起点（journal 首条记录时间，毫秒）。
/// `None` = 窗口未知，全量拉最近 `TRADES_PAGE_LIMIT` 笔（旧行为）。
fn fetch_venue_snapshot(
    gateway: &ExchangeGateway,
    symbols: &[ExchangeSymbol],
    since_ms: Option<i64>,
    registry: &axon_kernel::InstrumentRegistry,
    instrument_mode: &InstrumentMode,
) -> Result<VenueSnapshot, String> {
    // 持仓：Buy 为正、Sell 为负，同品种双向互抵后取净额
    let mut positions: BTreeMap<String, f64> = BTreeMap::new();
    for position in gateway.positions()? {
        let signed = match position.side {
            ExchangeSide::Buy => position.quantity,
            ExchangeSide::Sell => -position.quantity,
        };
        // 键口径必须与本地 OMS 侧一致：本地持仓 key 是内核 leg 的
        // `legacy_routing_id()`（区分 Spot/Swap/settle），旧路径若退回
        // `instrument_key_for` 的 BASE/QUOTE 就会与本地对不上，对账必然假阳性。
        let key = if registry.is_empty() {
            instrument_mode
                .instrument(&instrument_key_for(&position.symbol.0))
                .legacy_routing_id()
        } else {
            registry
                .id_for_raw_symbol(&position.symbol.0)
                .map_err(|err| format!("交易所持仓无法对账：{err}"))?
                .to_string()
        };
        *positions.entry(key).or_insert(0.0) += signed.to_f64().unwrap_or(0.0);
    }
    // 与 LocalSnapshot 同样的近零过滤，避免 round-trip 残差干扰对账
    positions.retain(|_, quantity| quantity.abs() > f64::EPSILON);

    // 现金：total_balance 含未实现盈亏，钱包口径要扣回去
    let account = gateway.account_info()?;
    let cash = (account.total_balance - account.unrealized_pnl)
        .to_f64()
        .ok_or_else(|| "交易所现金快照不是有效数字".to_string())?;

    // 成交流水 id：重启窗口内疑似丢账的成交，交给 reconcile 按 fill_id 对齐
    let mut fill_ids = BTreeSet::new();
    for symbol in symbols {
        for trade in gateway.fetch_my_trades(symbol, since_ms, TRADES_PAGE_LIMIT)? {
            fill_ids.insert(trade.trade_id);
        }
    }
    Ok(VenueSnapshot {
        positions,
        cash,
        fill_ids,
        // 交易所网关暂无 fetch_open_orders 接口，venue 侧在挂单集合不可验证：
        // 填空集合并声明 verified=false，让 reconcile 跳过挂单差集比对——否则
        // 本地真实在挂单会整表误报为孤儿单（worker_3 32 个误报的根因）
        open_order_ids: BTreeSet::new(),
        open_orders_verified: false,
    })
}

/// 用户流账户域事件的最近值缓存（Balance / Position / MarginCall）
///
/// ponytail: M1 无消费方，只留存「最近真相」供诊断与后续前端标注接线；
/// SessionRebuilt 的对账本体不读它——重建对账走 REST 全量快照，刻意不信任
/// 重连间隙的增量事件。消费方出现时再考虑历史环形缓冲。持仓键用
/// `instrument_key_for`（BASE/QUOTE），与本地/venue 快照同一口径。
#[derive(Debug, Default)]
struct AccountEventCache {
    /// asset → 最近钱包余额（Balance 事件的 wallet 全量值，非增量）
    balances: BTreeMap<String, Decimal>,
    /// 统一 instrument_id → 最近持仓数量（旧 Rust 空 registry 才用 BASE/QUOTE）
    positions: BTreeMap<String, Decimal>,
    /// 最近一次追加保证金告警（全量持仓列表）
    last_margin_call: Option<MarginCallAlert>,
}

impl AccountEventCache {
    fn on_balance(&mut self, update: BalanceUpdate) {
        self.balances.insert(update.asset, update.wallet);
    }

    fn on_position(
        &mut self,
        update: PositionUpdate,
        registry: &axon_kernel::InstrumentRegistry,
    ) -> Result<(), String> {
        let instrument_id = if registry.is_empty() {
            instrument_key_for(&update.symbol.0)
        } else {
            registry
                .id_for_raw_symbol(&update.symbol.0)
                .map_err(|err| format!("WS 持仓无法映射统一身份：{err}"))?
                .to_string()
        };
        self.positions.insert(
            instrument_id,
            match update.side {
                ExchangeSide::Buy => update.quantity,
                ExchangeSide::Sell => -update.quantity,
            },
        );
        Ok(())
    }

    fn on_margin_call(&mut self, alert: MarginCallAlert) {
        self.last_margin_call = Some(alert);
    }
}

/// 统一事件口的滚动状态（tick 第 3.5 步的读写集；打包成结构让消费函数签名收敛）
#[derive(Debug, Default)]
struct SessionEventState {
    /// 账户域事件最近值缓存
    account_cache: AccountEventCache,
    /// SessionRebuilt 实际完成全量对账的次数（单测断言：每次 rebuilt 恰一次）
    reconcile_count: usize,
    /// 最近一次重建对账报告（诊断可读；None = 尚未对账）
    last_reconcile: Option<ReconcileReport>,
    /// M5 OI 轮询池（symbol → 最近一次 REST 拉到的未平仓量;tick 第 3.75 步
    /// 按 5min 间隔刷新,轮询失败的品种保留上一轮值）
    open_interest: BTreeMap<String, OpenInterest>,
    /// M5 推流资金费最近值（仅受管品种;MarkPrice 消费分支从 payload 的
    /// r/T 字段提取。FundingRate 变体同源不产出,信息已在 payload 内）
    funding: BTreeMap<String, FundingRecord>,
    /// M5 上次 OI 轮询时刻（Unix 毫秒;0 = 起跑后首拍即拉）
    last_oi_poll_ms: i64,
}

/// 推流资金费快照（M5,funding 记录）：symbol 为 Map 键不再重复存字段。
/// rate/next_funding_ms 取自 markPriceUpdate 报文的 r/T 字段,ts_ms 为观测
/// 时刻（事件进 tick 的 Unix 毫秒）。随 `LiveDriver::deri_view` 对外公布。
#[derive(Debug, Clone, serde::Serialize)]
pub struct FundingRecord {
    pub rate: Decimal,
    pub next_funding_ms: i64,
    pub ts_ms: i64,
}

/// 悬单并入对账报告的「孤儿本地单」
///
/// 悬单（ACK 超时且交易所按 cid 查无此单，见 `exchange_gateway`）与
/// [`ReconcileReport::orphan_local_orders`] 同义——本地在挂、交易所不存在。但运行期
/// 的 venue 快照拿不到在挂单全集（`open_orders_verified = false`），[`reconcile`]
/// 会跳过挂单差集，悬单只能在这里并入，复用「会话重建对账发现差异」的既有告警
/// 出口。只并入本地仍在挂（非终态）的悬单：本地已终态的订单不算孤儿。
fn with_dangling_orders(
    mut report: ReconcileReport,
    local: &LocalSnapshot,
    dangling: Vec<String>,
) -> ReconcileReport {
    for cid in dangling {
        if local.open_order_ids.contains(&cid) && !report.orphan_local_orders.contains(&cid) {
            report.orphan_local_orders.push(cid);
        }
    }
    report.orphan_local_orders.sort();
    report
}

/// 消费统一事件口（tick 第 3.5 步）
///
/// 自由函数而非 `LiveDriver` 方法：调用点同时借出 event_rx / kernel /
/// events 三个可变字段与 rest_gateway / symbols 两个共享字段，self 方法
/// 会立刻撞借用检查（与 `backfill_gap` 同一模式）。事件在本拍尾部
/// `poll_external` 之前消费，使直通簿记与排空对账的行序与事件到达序一致。
#[allow(clippy::too_many_arguments)]
fn consume_session_events(
    event_rx: Option<&mut mpsc::Receiver<ExchangeEvent>>,
    kernel: &mut Kernel,
    rest_gateway: &ExchangeGateway,
    symbols: &[ExchangeSymbol],
    registry: &axon_kernel::InstrumentRegistry,
    instrument_mode: &InstrumentMode,
    since_ms: Option<i64>,
    state: &mut SessionEventState,
) {
    let Some(event_rx) = event_rx else {
        return; // 会话未提供事件口（理论不发生：BinanceSession 均有）
    };
    // ponytail: 同步 try_recv 只拉当前就绪事件——统一事件口与 WS 消息同源
    // 同节奏（会话侧异步任务生产、tick 拉取），不需要额外容量参数；升级路径
    // = 事件改为带水位通知或拆专拍
    while let Ok(event) = event_rx.try_recv() {
        match event {
            ExchangeEvent::SessionRebuilt { timestamp_ms } => {
                // 重连可能丢事件（会话侧注释），对账触发器在此兑现。
                // ① 先排空网关挂起的回报（防旧累计基准在重建后继续驱动增量
                //    记账），缺口不补、交 ② 全量对账兜底（missing_fills 告警）；
                //    注意本地快照取在排空之后：本拍 pending 未应用的回报不计入
                //    本地口径，它们会在同拍尾部 poll_external 落账，下一轮对账
                //    自愈，宁可瞬时假阳性也不丢「以交易所为准」的口径。
                tracing::warn!(timestamp_ms, "会话重建：排空挂起回报并触发全量快照对账");
                {
                    let sink = kernel
                        .sink_mut()
                        .as_any_mut()
                        .downcast_mut::<LiveSink>()
                        .expect("LiveDriver 的 sink 必为 LiveSink");
                    sink.drain_gateway_updates();
                }
                // ② 全量快照对账：本地账面 vs 交易所现拉（持仓 / 现金 / 成交
                //    流水窗口从 run 起点起），口径与 resume 对账完全一致
                let attempt = LiveDriver::local_snapshot(kernel).and_then(|local| {
                    fetch_venue_snapshot(rest_gateway, symbols, since_ms, registry, instrument_mode)
                        .map(|venue| (local, venue))
                });
                match attempt {
                    Ok((local, venue)) => {
                        // 悬单（ACK 超时且交易所查无此单）并入孤儿本地单：运行期 venue
                        // 快照拉不到在挂单全集，reconcile 会跳过挂单差集，只能在此并入
                        let dangling = kernel
                            .sink()
                            .as_any()
                            .downcast_ref::<LiveSink>()
                            .expect("LiveDriver 的 sink 必为 LiveSink")
                            .dangling_orders();
                        let report = with_dangling_orders(
                            reconcile(&local, &venue, &ReconcileConfig::default()),
                            &local,
                            dangling,
                        );
                        if report.is_clean() {
                            tracing::info!(
                                fill_ids = local.fill_ids.len(),
                                "会话重建对账 clean（现金 {} / 持仓 {} 项）",
                                local.cash,
                                local.positions.len()
                            );
                        } else {
                            // 运行中对账差异只告警不改账不拒跑：账目变更永远以
                            // 回报为准，对账报告是人工核读信号（与 resume 的
                            // resume_guard 拒绝口径区分开：那个属于启动期闸门）
                            tracing::warn!("会话重建对账发现差异: {report:?}");
                            if let Some(breakdown) = &report.cash_break {
                                tracing::warn!(
                                    "现金差异 本地 {} vs 交易所 {}（venue-本地 {:+}）",
                                    breakdown.local,
                                    breakdown.venue,
                                    breakdown.diff
                                );
                            }
                            for breakdown in &report.position_breaks {
                                tracing::warn!(
                                    "持仓差异 {} 本地 {} vs 交易所 {}",
                                    breakdown.instrument,
                                    breakdown.local,
                                    breakdown.venue
                                );
                            }
                            let missing: Vec<_> =
                                report.missing_fills.iter().take(10).cloned().collect();
                            if !missing.is_empty() {
                                tracing::warn!(
                                    missing_count = report.missing_fills.len(),
                                    "交易所流水缺失成交（仅展示前 10 条）: {missing:?}"
                                );
                            }
                        }
                        state.reconcile_count += 1;
                        state.last_reconcile = Some(report);
                    }
                    Err(e) => {
                        // 拉不到 venue 快照（网络抖动等）：不动账，等下一次 rebuild
                        // 或人工对账。不计数——reconcile_count 只统计实际完成的对账
                        tracing::warn!("会话重建但对账快照拉取失败（账面不受影响）: {e}");
                    }
                }
            }
            ExchangeEvent::Order(update) => {
                // 直接消费：经网关「累计→增量」转换后立即入两段式暂存，落盘与
                // 应用由本拍尾部 poll_external 统一完成——不再等下一轮通道轮询。
                // （当前无产生方沿事件口发回报，链路为统一事件面预留。）
                let sink = kernel
                    .sink_mut()
                    .as_any_mut()
                    .downcast_mut::<LiveSink>()
                    .expect("LiveDriver 的 sink 必为 LiveSink");
                sink.ingest_order_update(update);
            }
            ExchangeEvent::Balance(update) => state.account_cache.on_balance(update),
            ExchangeEvent::Position(update) => {
                if let Err(err) = state.account_cache.on_position(update, registry) {
                    // 缓存只用于诊断；无法唯一映射时禁止写入猜测键，避免污染对账视图。
                    tracing::error!("{err}");
                }
            }
            ExchangeEvent::MarginCall(alert) => state.account_cache.on_margin_call(alert),
            ExchangeEvent::DepthDepleted { symbol, reason } => {
                // M3 消费：深度耗尽时暂停该品种下单并告警；M1 只留占位分支
                tracing::debug!(
                    symbol = %symbol.0,
                    %reason,
                    "DepthDepleted 事件（M3 消费，暂不处理）"
                );
            }
            ExchangeEvent::MarkPrice {
                payload,
                timestamp_ms,
            } => {
                // M5 消费：为受管品种从推流水线抽取最新资金费（r/T 字段）。
                // payload 为数组（全市场流）或对象（单品种流），统一按条目遍历；
                // 只记受管品种，其他品种的条目过一遍就丢（ponytail: 最近值缓存的
                // 语义已覆盖诊断/E2E 判据，时序回放需求出现时再上环形缓冲）
                let items: Vec<&serde_json::Value> = match &payload {
                    serde_json::Value::Array(arr) => arr.iter().collect(),
                    v => vec![v],
                };
                for item in items {
                    let Some(sym) = item["s"].as_str() else {
                        continue;
                    };
                    if !symbols.iter().any(|s| s.0 == sym) {
                        continue;
                    }
                    let Some(rate) = item["r"].as_str().and_then(|r| r.parse::<Decimal>().ok())
                    else {
                        continue;
                    };
                    state.funding.insert(
                        sym.to_string(),
                        FundingRecord {
                            rate,
                            next_funding_ms: item["T"].as_i64().unwrap_or(0),
                            ts_ms: timestamp_ms,
                        },
                    );
                }
            }
            ExchangeEvent::FundingRate { .. } => {
                // 与 MarkPrice 同源（markPriceUpdate 的 r 字段），无独立 WS 流，
                // 当前无产生方；变体为未来独立 funding 流预留
            }
        }
    }
}

/// OI 轮询间隔（M5,计划口径 5min）:间隔不足时本拍跳过
const OI_POLL_INTERVAL_MS: i64 = 5 * 60 * 1000;

/// OI 定期轮询池（tick 第 3.75 步的自由函数,借用拆分模式同 `consume_session_events`）
///
/// 每 5min 对受管品种逐个拉一次未平仓量,落 `open_interest` 最近值缓存;
/// 单品种失败仅告警并保留上一轮值（OI 时效粒度为分钟级,丢一轮无碍）。
/// 间隔容忍 tick 粒度的漂移（1m tick 下实际间隔 5~6min）,不追帧补拉。
/// 逐品种串行请求。ponytail: 受管品种 v1 为个位数,串行 REST 足够;多品种
/// 规模化时升级为并发 + 交易所速率门控。
fn poll_open_interest(
    rest_gateway: &ExchangeGateway,
    symbols: &[ExchangeSymbol],
    now_ms: i64,
    state: &mut SessionEventState,
) {
    if now_ms < state.last_oi_poll_ms + OI_POLL_INTERVAL_MS {
        return;
    }
    state.last_oi_poll_ms = now_ms;
    for symbol in symbols {
        match rest_gateway.open_interest(symbol) {
            Ok(oi) => {
                state.open_interest.insert(symbol.0.clone(), oi);
            }
            Err(e) => tracing::warn!(symbol = %symbol.0, "OI 轮询失败（保留上一轮值）: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use axon_core::types::SwapSettle;
    use axon_exchange::types::{
        ExchangeId, Kline, OrderId as ExchangeOrderId, OrderStatus as ExchangeOrderStatus,
        OrderUpdate as ExchangeOrderUpdate, Position, UserTrade, WsMessage,
    };
    use axon_kernel::{BarClosedEvent, HostCtx, OrderIntent};
    use axon_oms::Side as OmsSide;

    use crate::test_support::{MockHandle, mock_session};

    const START: i64 = 1_700_000_000_000_000_000;
    const ONE_MIN: i64 = 60_000_000_000;
    const SYMBOL: &str = "BTCUSDT";
    /// 周期目标仓位比例序列：建仓 → 加仓 → 清零
    const CYCLE_RATIOS: [f64; 3] = [0.3, 0.6, 0.0];

    fn live_config() -> KernelConfig {
        KernelConfig {
            initial_cash: 10_000.0,
            interval: "1m".into(),
            instrument_mode: InstrumentMode::Swap {
                settle: SwapSettle::UsdMargin,
                contract_size: 1.0,
            },
            ..KernelConfig::default()
        }
    }

    /// 收市 K 线消息（pump 契约：timestamp_ms 为 bar 起始时间）
    fn kline_closed(idx: i64) -> WsMessage {
        WsMessage::Kline(Kline {
            symbol: ExchangeSymbol(SYMBOL.into()),
            interval: "1m".into(),
            open: Decimal::from(100),
            high: Decimal::from(101),
            low: Decimal::from(99),
            close: Decimal::from(100),
            volume: Decimal::from(10),
            // 测试常量按纳秒书写（内核口径），wire 契约是毫秒，换算后直填
            timestamp_ms: (START + idx * ONE_MIN) / 1_000_000,
            is_closed: true,
        })
    }

    /// 第 idx 根 bar 的收市后时刻（毫秒，回报时间戳用）
    fn bar_close_ms(idx: i64) -> i64 {
        (START + (idx + 1) * ONE_MIN + ONE_MIN / 2) / 1_000_000
    }

    /// 推两拍：第一拍尾部 poll 才把 WS 消息拉进来，第二拍消化
    fn two_ticks(driver: &mut LiveDriver) {
        driver.tick().expect("tick 应成功");
        driver.tick().expect("tick 应成功");
    }

    /// 交替加/减仓的测试宿主（蓝本：crash_recovery.rs）
    struct CycleHost {
        idx: usize,
    }

    impl CycleHost {
        fn new() -> Self {
            Self { idx: 0 }
        }
    }

    impl StrategyHost for CycleHost {
        fn name(&self) -> &str {
            "cycle"
        }

        fn on_event(&mut self, ev: &BarClosedEvent<'_>, _ctx: &HostCtx) -> Vec<OrderIntent> {
            let ratio = CYCLE_RATIOS[self.idx.min(CYCLE_RATIOS.len() - 1)];
            self.idx += 1;
            vec![OrderIntent::SetTarget {
                instrument_id: ev.instrument_id.to_string(),
                instrument: ev.instrument.clone(),
                target_ratio: ratio,
            }]
        }
    }

    /// 从 OMS 拿最近一笔订单记录（成交回报注入的公共前置）
    fn last_order_record(driver: &LiveDriver) -> axon_oms::OrderRecord {
        let kernel = driver.kernel.as_ref().expect("内核已启动");
        let sink = kernel
            .sink()
            .as_any()
            .downcast_ref::<LiveSink>()
            .expect("sink 必为 LiveSink");
        sink.oms()
            .snapshot()
            .order_history
            .last()
            .expect("已下单")
            .clone()
    }

    /// 把一笔成交（trade + 带符号持仓 + 钱包扣费）同步进 mock 交易所真相；
    /// WS 回报（`drive_fill`）与统一事件口直通回报（事件口测试）共用，
    /// 保证任一注入路径下对账都能按同一口径对齐
    fn record_venue_fill(
        handle: &MockHandle,
        trade_id: &str,
        side: ExchangeSide,
        quantity: Decimal,
        timestamp_ms: i64,
    ) {
        let mut state = handle.state();
        state.account.total_balance -= Decimal::from(1);
        state.trades.push(UserTrade {
            trade_id: trade_id.into(),
            symbol: SYMBOL.into(),
            order_id: "venue-1".into(),
            side,
            price: Decimal::from(100),
            qty: quantity,
            quote_qty: quantity * Decimal::from(100),
            commission: Decimal::from(1),
            commission_asset: "USDT".into(),
            realized_pnl: Decimal::ZERO,
            client_order_id: String::new(),
            position_side: None,
            order_type: None,
            time_ms: timestamp_ms,
        });

        // 单向持仓：现有净额 + 本笔带符号数量，归零即清空
        let signed = match side {
            ExchangeSide::Buy => quantity,
            ExchangeSide::Sell => -quantity,
        };
        let existing: Decimal = state
            .positions
            .iter()
            .filter(|p| p.symbol.0 == SYMBOL)
            .map(|p| match p.side {
                ExchangeSide::Buy => p.quantity,
                ExchangeSide::Sell => -p.quantity,
            })
            .sum();
        state.positions.retain(|p| p.symbol.0 != SYMBOL);
        let net = existing + signed;
        // 钱包口径下各仓合并（测试里同一品种只有一笔净持仓）
        if net != Decimal::ZERO {
            state.positions.push(Position {
                symbol: ExchangeSymbol(SYMBOL.into()),
                side: if net > Decimal::ZERO {
                    ExchangeSide::Buy
                } else {
                    ExchangeSide::Sell
                },
                quantity: net.abs(),
                avg_entry_price: Decimal::from(100),
                unrealized_pnl: Decimal::ZERO,
                leverage: None,
                mark_price: None,
                liquidation_price: None,
                break_even_price: None,
                initial_margin: None,
            });
        }
    }

    /// 从 OMS 拿最近一笔订单，伪造交易所 WS 成交回报 + 同步 mock 真相
    fn drive_fill(driver: &mut LiveDriver, handle: &MockHandle, trade_id: &str, bar_idx: i64) {
        let record = last_order_record(driver);
        let timestamp_ms = bar_close_ms(bar_idx);
        let (side, quantity) = match record.order.side {
            OmsSide::Buy => (ExchangeSide::Buy, record.order.quantity),
            OmsSide::Sell => (ExchangeSide::Sell, record.order.quantity),
        };
        handle.push_message(WsMessage::OrderUpdate(ExchangeOrderUpdate {
            order_id: "venue-1".into(),
            // OMS 与 exchange 的 OrderId 同形状（.0 都是 Uuid），直接搬运
            client_order_id: ExchangeOrderId(record.order.id.0),
            status: ExchangeOrderStatus::Filled {
                filled_qty: quantity,
                avg_price: Decimal::from(100),
            },
            filled_qty: quantity,
            avg_price: Some(Decimal::from(100)),
            fee: Decimal::from(1),
            // WS 回报与 REST 流水用同一个 trade id：对账按 fill_id 对齐
            trade_id: Some(trade_id.into()),
            timestamp_ms,
        }));
        record_venue_fill(handle, trade_id, side, quantity, timestamp_ms);
    }

    /// 合成交易所侧快照（网关已 move 进内核，从 mock 状态直接按
    /// `fetch_venue_snapshot` 同口径合成）
    fn manual_venue(handle: &MockHandle, instrument_mode: &InstrumentMode) -> VenueSnapshot {
        let state = handle.state();
        let mut positions: BTreeMap<String, f64> = BTreeMap::new();
        for position in &state.positions {
            let signed = match position.side {
                ExchangeSide::Buy => position.quantity,
                ExchangeSide::Sell => -position.quantity,
            };
            // 键口径与 `fetch_venue_snapshot` / `LocalSnapshot` 一致：
            // 用 `legacy_routing_id()`（区分 Spot/Swap/settle），否则对账假阳性
            *positions
                .entry(
                    instrument_mode
                        .instrument(&instrument_key_for(&position.symbol.0))
                        .legacy_routing_id(),
                )
                .or_insert(0.0) += signed.to_f64().unwrap_or(0.0);
        }
        positions.retain(|_, q| q.abs() > f64::EPSILON);
        VenueSnapshot {
            positions,
            cash: (state.account.total_balance - state.account.unrealized_pnl)
                .to_f64()
                .unwrap_or(0.0),
            fill_ids: state.trades.iter().map(|t| t.trade_id.clone()).collect(),
            // 与 fetch_venue_snapshot 同口径：mock 状态也没有在挂单查询，
            // 声明不可验证而不是拿空集合当真值
            open_order_ids: BTreeSet::new(),
            open_orders_verified: false,
        }
    }

    /// T1：起跑 → 行情 → 下单 → 成交 → 对账 clean
    #[test]
    fn live_start_roundtrip_reconciles() {
        let (session, handle) = mock_session(ExchangeId::Binance);
        let mut driver = LiveDriver::new(
            session,
            live_config(),
            AccountingMode::Wallet,
            10_000.0,
            vec![SYMBOL.into()],
            ExistingPositions::default(),
        )
        .expect("构造应成功");

        let dir = tempfile::tempdir().expect("tempdir");
        let journal = dir.path().join("live.journal");
        driver.connect().expect("connect");
        driver
            .start(&journal, vec![Box::new(CycleHost::new())])
            .expect("start");

        // bar0（0.3 目标）→ 成交回报
        handle.push_message(kline_closed(0));
        two_ticks(&mut driver);
        drive_fill(&mut driver, &handle, "t-0", 0);
        two_ticks(&mut driver);

        // 钱包口径：建仓不动现金、只扣 fee；目标 0.3×10000/100 = 30 张
        let local = driver.snapshot().expect("snapshot");
        assert!((local.cash - 9_999.0).abs() < 1e-6, "cash = {}", local.cash);
        assert_eq!(local.fill_ids.len(), 1);
        let position = local.positions.values().next().expect("应持多头");
        assert!((position - 30.0).abs() < 1e-9, "position = {position}");

        // 本地对账：终态一致即 clean
        let venue = manual_venue(&handle, &live_config().instrument_mode);
        let report = reconcile(&local, &venue, &ReconcileConfig::default());
        assert!(report.is_clean(), "对账应 clean: {report:?}");
        resume_guard(&report).expect("守卫应放行");

        driver.shutdown().expect("shutdown");
    }

    /// T2：kill -9 → resume 重演对账 → 网关接线 → 续跑到清零
    #[test]
    fn resume_replays_reconciles_and_wires_gateway() {
        // ── 首跑：bar0 建仓 + 成交，然后硬崩 ──
        let (session_a, handle_a) = mock_session(ExchangeId::Binance);
        let mut driver = LiveDriver::new(
            session_a,
            live_config(),
            AccountingMode::Wallet,
            10_000.0,
            vec![SYMBOL.into()],
            ExistingPositions::default(),
        )
        .expect("构造应成功");
        let dir = tempfile::tempdir().expect("tempdir");
        let journal = dir.path().join("live.journal");
        driver.connect().expect("connect");
        driver
            .start(&journal, vec![Box::new(CycleHost::new())])
            .expect("start");
        handle_a.push_message(kline_closed(0));
        two_ticks(&mut driver);
        drive_fill(&mut driver, &handle_a, "t-0", 0);
        two_ticks(&mut driver);
        // 模拟 kill -9：同步线程，plain drop 即崩溃（无 spawn 任务要泄漏）
        drop(driver);

        // ── 新建 mock：行情通道只能 take 一次，必须换新 session ──
        let (session_b, handle_b) = mock_session(ExchangeId::Binance);
        {
            // 搬运交易所持久状态（订单簿记忆不搬：sent_orders 从零开始）
            let src = handle_a.state();
            let mut dst = handle_b.state();
            dst.positions = src.positions.clone();
            dst.account = src.account.clone();
            dst.trades = src.trades.clone();
        }

        // ── 恢复：重演 + 对账 + 守卫 ──
        let mut driver = LiveDriver::new(
            session_b.clone(),
            live_config(),
            AccountingMode::Wallet,
            10_000.0,
            vec![SYMBOL.into()],
            ExistingPositions::default(),
        )
        .expect("构造应成功");
        driver.connect().expect("connect");
        let report = driver
            .resume(&journal, vec![Box::new(CycleHost::new())])
            .expect("resume 应守卫放行");
        assert!(report.is_clean(), "恢复对账应 clean: {report:?}");

        // P1-02：resume 成功也落盘 ok 报告（与 journal 同名区分、多 worker 不互踩）
        let ok_path = journal.with_extension("reconcile_last_ok.json");
        let ok_json = std::fs::read_to_string(&ok_path)
            .unwrap_or_else(|e| panic!("ok 报告应落盘 {}: {e}", ok_path.display()));
        let parsed: ReconcileReport = serde_json::from_str(&ok_json).expect("ok 报告应为合法 JSON");
        assert!(parsed.is_clean(), "落盘的 ok 报告应 clean: {parsed:?}");

        // ── 续跑：bar1 加仓 0.6 → bar2 清零 ──
        handle_b.push_message(kline_closed(1));
        two_ticks(&mut driver);
        drive_fill(&mut driver, &handle_b, "t-1", 1);
        handle_b.push_message(kline_closed(2));
        two_ticks(&mut driver);
        drive_fill(&mut driver, &handle_b, "t-2", 2);
        two_ticks(&mut driver);

        // 终态：三笔各扣 1手续费；清零后持仓归零（round-trip 残差容忍）
        let local = driver.snapshot().expect("snapshot");
        assert!((local.cash - 9_997.0).abs() < 1e-6, "cash = {}", local.cash);
        assert!(
            local.positions.values().all(|q| q.abs() < 1e-9),
            "持仓应已清零: {local:?}"
        );
        let venue = manual_venue(&handle_b, &live_config().instrument_mode);
        let report = reconcile(&local, &venue, &ReconcileConfig::default());
        assert!(report.is_clean(), "终态对账应 clean: {report:?}");

        // bar0 重演走 ReplayGateway 不打 mock，bar1/bar2 走真实网关
        assert_eq!(handle_b.state().sent_orders.len(), 2);
        driver.shutdown().expect("shutdown");
    }

    /// T3：start 基线自动钉到交易所钱包余额（≠ initial_cash 兜底值），且
    /// resume 从 journal manifest 读回同一基线——兜底值错也不影响对账放行
    #[test]
    fn start_pins_shadow_baseline_to_venue_cash() {
        let (session, handle) = mock_session(ExchangeId::Binance);
        // 交易所真实余额 4881.9，明显 ≠ 构造传入的兜底 10_000
        handle.state().account.total_balance = Decimal::new(48819, 1);
        let mut driver = LiveDriver::new(
            session,
            live_config(),
            AccountingMode::Wallet,
            10_000.0,
            vec![SYMBOL.into()],
            ExistingPositions::default(),
        )
        .expect("构造应成功");
        let dir = tempfile::tempdir().expect("tempdir");
        let journal = dir.path().join("live.journal");
        driver.connect().expect("connect");
        driver
            .start(&journal, vec![Box::new(CycleHost::new())])
            .expect("start");

        // 未成交时影子现金 = 交易所钱包余额，而非 initial_cash
        let local = driver.snapshot().expect("snapshot");
        assert!((local.cash - 4881.9).abs() < 1e-6, "cash = {}", local.cash);

        // 一笔成交只扣手续费，与交易所真相同步
        handle.push_message(kline_closed(0));
        two_ticks(&mut driver);
        drive_fill(&mut driver, &handle, "t-0", 0);
        two_ticks(&mut driver);
        let local = driver.snapshot().expect("snapshot");
        assert!((local.cash - 4880.9).abs() < 1e-6, "cash = {}", local.cash);

        // 硬崩 → 新驱动（兜底基线仍是错的 10_000）→ resume 从 manifest 首行
        // 读回首跑基线 4881.9 → 对账 clean；若按兜底值重演必然 cash_break
        drop(driver);
        let (session_b, handle_b) = mock_session(ExchangeId::Binance);
        {
            let src = handle.state();
            let mut dst = handle_b.state();
            dst.positions = src.positions.clone();
            dst.account = src.account.clone();
            dst.trades = src.trades.clone();
        }
        let mut driver = LiveDriver::new(
            session_b,
            live_config(),
            AccountingMode::Wallet,
            10_000.0,
            vec![SYMBOL.into()],
            ExistingPositions::default(),
        )
        .expect("构造应成功");
        driver.connect().expect("connect");
        let report = driver
            .resume(&journal, vec![Box::new(CycleHost::new())])
            .expect("resume 应守卫放行");
        assert!(report.is_clean(), "恢复对账应 clean: {report:?}");
        driver.shutdown().expect("shutdown");
    }

    /// T4：start 前交易所已有持仓 → 干净起点守卫拒绝，网关放回后清仓可整体重试
    #[test]
    fn start_rejects_leftover_positions() {
        let (session, handle) = mock_session(ExchangeId::Binance);
        handle.state().positions.push(Position {
            symbol: ExchangeSymbol(SYMBOL.into()),
            side: ExchangeSide::Buy,
            quantity: Decimal::from(30),
            avg_entry_price: Decimal::from(100),
            unrealized_pnl: Decimal::ZERO,
            leverage: None,
            mark_price: None,
            liquidation_price: None,
            break_even_price: None,
            initial_margin: None,
        });
        let mut driver = LiveDriver::new(
            session,
            live_config(),
            AccountingMode::Wallet,
            10_000.0,
            vec![SYMBOL.into()],
            ExistingPositions::Reject,
        )
        .expect("构造应成功");
        let dir = tempfile::tempdir().expect("tempdir");
        let journal = dir.path().join("live.journal");
        driver.connect().expect("connect");
        let err = driver
            .start(&journal, vec![Box::new(CycleHost::new())])
            .expect_err("带仓起跑应被拒绝");
        assert!(err.contains("干净起点"), "报错应说明原因: {err}");

        // 清掉持仓后整体重试成功（网关确实放回了）
        handle.state().positions.clear();
        driver
            .start(&journal, vec![Box::new(CycleHost::new())])
            .expect("清仓后重试应成功");
        driver.shutdown().expect("shutdown");
    }

    /// T5：adopt 模式起跑 → 接管交易所残留持仓进影子账本 → manifest 落盘 → 对账 clean
    #[test]
    fn start_adopt_leftover_positions() {
        let (session, handle) = mock_session(ExchangeId::Binance);
        handle.state().positions.push(Position {
            symbol: ExchangeSymbol(SYMBOL.into()),
            side: ExchangeSide::Buy,
            quantity: Decimal::from(30),
            avg_entry_price: Decimal::from(100),
            unrealized_pnl: Decimal::ZERO,
            leverage: None,
            mark_price: None,
            liquidation_price: None,
            break_even_price: None,
            initial_margin: None,
        });
        let mut driver = LiveDriver::new(
            session,
            live_config(),
            AccountingMode::Wallet,
            10_000.0,
            vec![SYMBOL.into()],
            ExistingPositions::Adopt,
        )
        .expect("构造应成功");
        let dir = tempfile::tempdir().expect("tempdir");
        let journal = dir.path().join("live.journal");
        driver.connect().expect("connect");
        driver
            .start(&journal, vec![Box::new(CycleHost::new())])
            .expect("adopt 应允许带仓起跑");

        // 影子账本已接管持仓（无成交不动现金）
        let local = driver.snapshot().expect("snapshot");
        let position = local.positions.values().next().expect("应接管到持仓");
        assert!((position - 30.0).abs() < 1e-9, "position = {position}");
        let venue = manual_venue(&handle, &live_config().instrument_mode);
        let report = reconcile(&local, &venue, &ReconcileConfig::default());
        assert!(report.is_clean(), "带仓起点对账应 clean: {report:?}");
        resume_guard(&report).expect("守卫应放行");

        // manifest 首行应记录初始持仓（resume 播种的数据源）
        let (manifest, _) = Journal::open(&journal).expect("journal 可读");
        let initial = manifest.initial_positions.expect("应记录初始持仓");
        assert_eq!(initial.len(), 1);
        // manifest 存 BASE/QUOTE（非 registry 路径），播种时再派生 legacy_routing_id
        assert_eq!(initial[0].instrument_id, "BTC/USDT");
        assert_eq!(initial[0].quantity, "30");
        assert_eq!(initial[0].avg_price, "100");

        driver.shutdown().expect("shutdown");
    }

    /// T6：adopt 带仓起跑 → 策略加仓成交 → kill -9 → resume 从 manifest 播种
    /// 初始持仓 + 重演成交 → 对账 clean 放行（核心等式：初始 30 + 成交 30 = 交易所 60）
    #[test]
    fn resume_after_adopt_seeds_initial_positions() {
        // ── 首跑：mock 残留 30 张多头 → adopt 起跑 → bar1 加仓成交 → 硬崩 ──
        let (session_a, handle_a) = mock_session(ExchangeId::Binance);
        handle_a.state().positions.push(Position {
            symbol: ExchangeSymbol(SYMBOL.into()),
            side: ExchangeSide::Buy,
            quantity: Decimal::from(30),
            avg_entry_price: Decimal::from(100),
            unrealized_pnl: Decimal::ZERO,
            leverage: None,
            mark_price: None,
            liquidation_price: None,
            break_even_price: None,
            initial_margin: None,
        });
        let mut driver = LiveDriver::new(
            session_a,
            live_config(),
            AccountingMode::Wallet,
            10_000.0,
            vec![SYMBOL.into()],
            ExistingPositions::Adopt,
        )
        .expect("构造应成功");
        let dir = tempfile::tempdir().expect("tempdir");
        let journal = dir.path().join("live.journal");
        driver.connect().expect("connect");
        driver
            .start(&journal, vec![Box::new(CycleHost::new())])
            .expect("adopt 起跑应成功");
        // bar0（target 0.3 = 30 张）与接管持仓一致 → 不应产生任何订单，
        // 这条断言同时守护「seed 持仓参与 SetTarget 差额计算」这个前提
        handle_a.push_message(kline_closed(0));
        two_ticks(&mut driver);
        assert!(
            handle_a.state().sent_orders.is_empty(),
            "bar0 目标与接管持仓一致，不应下单"
        );
        // bar1（target 0.6 = 60 张）→ 差额 +30 买单 → 成交
        handle_a.push_message(kline_closed(1));
        two_ticks(&mut driver);
        drive_fill(&mut driver, &handle_a, "t-1", 1);
        two_ticks(&mut driver);
        let local = driver.snapshot().expect("snapshot");
        let position = local.positions.values().next().expect("应持 60 张");
        assert!((position - 60.0).abs() < 1e-9, "position = {position}");
        assert!((local.cash - 9_999.0).abs() < 1e-6, "cash = {}", local.cash);
        // 模拟 kill -9：同步线程，plain drop 即崩溃
        drop(driver);

        // ── 新建 mock 搬运状态 → resume：重演 manifest 播种 30 + journal 成交 +30 ──
        let (session_b, handle_b) = mock_session(ExchangeId::Binance);
        {
            let src = handle_a.state();
            let mut dst = handle_b.state();
            dst.positions = src.positions.clone();
            dst.account = src.account.clone();
            dst.trades = src.trades.clone();
        }
        let mut driver = LiveDriver::new(
            session_b,
            live_config(),
            AccountingMode::Wallet,
            10_000.0,
            vec![SYMBOL.into()],
            ExistingPositions::Adopt,
        )
        .expect("构造应成功");
        driver.connect().expect("connect");
        let report = driver
            .resume(&journal, vec![Box::new(CycleHost::new())])
            .expect("resume 应守卫放行");
        assert!(report.is_clean(), "恢复对账应 clean: {report:?}");
        let local = driver.snapshot().expect("snapshot");
        let position = local.positions.values().next().expect("重演后应持 60 张");
        assert!((position - 60.0).abs() < 1e-9, "position = {position}");
        assert!((local.cash - 9_999.0).abs() < 1e-6, "cash = {}", local.cash);
        driver.shutdown().expect("shutdown");
    }

    /// T7：SessionRebuilt → 每次重建恰好触发一次全量快照对账（REST 口径），
    /// 账户域事件（Balance/MarginCall）上最近值缓存；重建前不触发对账。
    #[test]
    fn session_rebuilt_triggers_reconcile_once_per_event() {
        let (session, handle) = mock_session(ExchangeId::Binance);
        let mut driver = LiveDriver::new(
            session,
            live_config(),
            AccountingMode::Wallet,
            10_000.0,
            vec![SYMBOL.into()],
            ExistingPositions::default(),
        )
        .expect("构造应成功");
        let dir = tempfile::tempdir().expect("tempdir");
        let journal = dir.path().join("live.journal");
        driver.connect().expect("connect");
        driver
            .start(&journal, vec![Box::new(CycleHost::new())])
            .expect("start");

        // 建仓成交：本地与 mock 真相同步，保证对账基数对齐
        handle.push_message(kline_closed(0));
        two_ticks(&mut driver);
        drive_fill(&mut driver, &handle, "t-0", 0);
        two_ticks(&mut driver);
        assert_eq!(
            driver.events.reconcile_count, 0,
            "未收到 SessionRebuilt 不应触发对账"
        );

        // 注入账户域事件 + 重建事件（同一通道，先账户域后重建：消费方收到的
        // 顺序即注入顺序，对账在重建后发生——「先刷挂起再对账」）
        handle.push_event(ExchangeEvent::Balance(BalanceUpdate {
            asset: "USDT".into(),
            wallet: Decimal::from(9999),
            change: Decimal::ZERO,
            timestamp_ms: bar_close_ms(0),
        }));
        handle.push_event(ExchangeEvent::MarginCall(MarginCallAlert {
            positions: Vec::new(),
            timestamp_ms: bar_close_ms(0),
        }));
        handle.push_event(ExchangeEvent::SessionRebuilt {
            timestamp_ms: bar_close_ms(1),
        });
        driver.tick().expect("消费事件的 tick");

        // 一次 rebuilt 恰好一次对账，且报告对影子的 clean（mock 真相与之同步）
        assert_eq!(
            driver.events.reconcile_count, 1,
            "一次 rebuilt 应恰好触发一次对账"
        );
        let last = driver
            .events
            .last_reconcile
            .as_ref()
            .expect("对账报告应留存");
        assert!(last.is_clean(), "重建对账应 clean: {last:?}");

        // 账户域事件上了缓存（最近值口径）
        assert_eq!(
            driver.events.account_cache.balances.get("USDT"),
            Some(&Decimal::from(9999)),
            "Balance 事件应上缓存"
        );
        assert!(
            driver.events.account_cache.last_margin_call.is_some(),
            "MarginCall 事件应上缓存"
        );

        // 再来一条 rebuilt → 再对账一次（1 → 2，逐次触发）
        handle.push_event(ExchangeEvent::SessionRebuilt {
            timestamp_ms: bar_close_ms(2),
        });
        driver.tick().expect("第二个重建事件的 tick");
        assert_eq!(driver.events.reconcile_count, 2);

        driver.shutdown().expect("shutdown");
    }

    /// T8：统一事件口 `ExchangeEvent::Order` 直通簿记——不经过通道轮询，
    /// 收到即转换入两段式暂存，同拍尾部 poll_external 落 journal 并应用；
    /// 与 WS 回报共用 last_filled 基准（叠加成交不互相踩）。
    #[test]
    fn event_order_fill_books_directly() {
        let (session, handle) = mock_session(ExchangeId::Binance);
        let mut driver = LiveDriver::new(
            session,
            live_config(),
            AccountingMode::Wallet,
            10_000.0,
            vec![SYMBOL.into()],
            ExistingPositions::default(),
        )
        .expect("构造应成功");
        let dir = tempfile::tempdir().expect("tempdir");
        let journal = dir.path().join("live.journal");
        driver.connect().expect("connect");
        driver
            .start(&journal, vec![Box::new(CycleHost::new())])
            .expect("start");

        // 首单走 WS 通道（与 M0 相同路径）：bar0 → 0.3 目标 = 30 张
        handle.push_message(kline_closed(0));
        two_ticks(&mut driver);
        drive_fill(&mut driver, &handle, "t-0", 0);
        two_ticks(&mut driver);

        // 第二单（bar1 → 0.6 = 60 张，加仓 30）成交走统一事件口直通
        handle.push_message(kline_closed(1));
        two_ticks(&mut driver);
        let record = last_order_record(&driver);
        let timestamp_ms = bar_close_ms(1);
        let (side, quantity) = match record.order.side {
            OmsSide::Buy => (ExchangeSide::Buy, record.order.quantity),
            OmsSide::Sell => (ExchangeSide::Sell, record.order.quantity),
        };
        handle.push_event(ExchangeEvent::Order(ExchangeOrderUpdate {
            order_id: "venue-2".into(),
            client_order_id: ExchangeOrderId(record.order.id.0),
            status: ExchangeOrderStatus::Filled {
                filled_qty: quantity,
                avg_price: Decimal::from(100),
            },
            filled_qty: quantity,
            avg_price: Some(Decimal::from(100)),
            fee: Decimal::from(1),
            trade_id: Some("t-1".into()),
            timestamp_ms,
        }));
        // 同拍即落账：最新 fill 在本拍尾部 poll_external 应用，无需等待轮询
        driver.tick().expect("直通回报的 tick");
        driver.tick().expect("step 消化回流的 tick");

        // 两笔成交都进了本地账：事件口回报与 WS 回报完全同簿记口径
        let local = driver.snapshot().expect("snapshot");
        assert_eq!(local.fill_ids.len(), 2, "事件口成交应已落账");
        let position = local.positions.values().next().expect("应持 60 张");
        assert!((position - 60.0).abs() < 1e-9, "position = {position}");
        assert!((local.cash - 9_998.0).abs() < 1e-6, "cash = {}", local.cash);

        // mock 真相同步后整体对账 clean：两条路径共用 last_filled 增量基准
        record_venue_fill(&handle, "t-1", side, quantity, timestamp_ms);
        let venue = manual_venue(&handle, &live_config().instrument_mode);
        let report = reconcile(&local, &venue, &ReconcileConfig::default());
        assert!(report.is_clean(), "对账应 clean: {report:?}");

        // journal 里应有两笔回报状态（直通也落盘，重演不缺账）：回报状态行的
        // event 槽是占位 Heartbeat、state 槽存回报现场，Kline 外部输入 state 为 null
        let (manifest_entries, entries) = Journal::open(&journal).expect("journal 可读");
        let _ = manifest_entries;
        let stashed_updates = entries.iter().filter(|entry| entry.state.is_some()).count();
        assert_eq!(
            stashed_updates, 2,
            "两笔回报（WS + 事件口直通）都应落 journal: {entries:?}"
        );

        driver.shutdown().expect("shutdown");
    }

    /// T9：悬单并入对账报告的孤儿本地单——venue 侧挂单不可验证（reconcile 跳过
    /// 挂单差集）时，ACK 超时查无此单的订单仍要经「会话重建对账发现差异」的
    /// 既有告警出口暴露；本地已不在挂的悬单不并入
    #[test]
    fn dangling_orders_surface_as_orphans_in_reconcile_report() {
        let local = LocalSnapshot {
            open_order_ids: BTreeSet::from(["a".to_string(), "b".to_string()]),
            ..LocalSnapshot::default()
        };
        let report = reconcile(
            &local,
            &VenueSnapshot::default(),
            &ReconcileConfig::default(),
        );
        assert!(
            report.is_clean(),
            "挂单不可验证时 reconcile 自身不报孤儿单: {report:?}"
        );

        let merged = with_dangling_orders(report, &local, vec!["c".into(), "a".into()]);
        assert_eq!(
            merged.orphan_local_orders,
            vec!["a".to_string()],
            "只并入本地仍在挂的悬单，且保持升序"
        );
        assert!(
            !merged.is_clean(),
            "悬单必须让报告非 clean，才能走既有差异告警"
        );
    }

    use super::RESUME_GUARD_REJECT_PREFIX;

    /// 锁定跨语言弱契约：Python worker/resume_auto_recovery.py 的
    /// RESUME_GUARD_PREFIX 必须与该值一致（自动恢复的触发开关）。
    #[test]
    fn resume_guard_reject_prefix_is_stable() {
        assert_eq!(RESUME_GUARD_REJECT_PREFIX, "恢复守卫拒绝继续交易");
    }
}
