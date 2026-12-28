//! 纸面驱动：统一内核 × 纯内存虚拟撮合的接线层
//!
//! [`LiveDriver` 驱动](crate::live_driver::LiveDriver) 的孪生：行情侧同构（gateway 模式用 [`KernelPump`] 泵实时 WS
//! 行情），执行侧换成 `PaperSink`（虚拟撮合，不下真实单），无 journal / resume——
//! paper 账面纯内存，重启即重置（对齐应用层 paper 语义）。
//!
//! # 两种行情通道
//!
//! - `new(session = Some)`：接能力会话（testnet 实测用），`connect` 走
//!   WS 握手 + 订阅，`tick` 泵实时行情；
//! - `new(session = None)`：无网关，上层用 [`PaperDriver::feed_bar`] 直接构造
//!   收市 bar 事件灌入内核（pytest / 自动化验证用）。品种全集写进
//!   `KernelConfig::expected_instruments`——正好落在栅栏「手工灌事件的全局
//!   兜底」的设计用途上。
//!
//! # 与 [`LiveDriver` 驱动](crate::live_driver::LiveDriver) 的差异
//!
//! | 环节 | LiveDriver | PaperDriver |
//! |------|-----------|-------------|
//! | sink | `LiveSink`（真实下单） | `PaperSink`（内存撮合，`poll` 恒空） |
//! | journal / resume | 必挂 / 守卫对账 | 无（重启即重置） |
//! | gateway 归属 | start 时 move 进 sink | 常驻 self（sink 不下单，直连无意义） |

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use serde::Serialize;
use tokio::sync::mpsc;

use axon_core::portfolio::{FillRecord, TradeRecord};
use axon_core::{
    Bar, Event, Instrument, MarketDataEvent, MarketDataPayload, Price, Quantity, Timestamp,
};
use axon_exchange::ability::session::ExchangeSession;
use axon_exchange::types::Symbol as ExchangeSymbol;
use axon_kernel::{
    Kernel, KernelConfig, KernelError, PaperSink, RunManifest, StrategyHost, close_time,
    interval_to_nanos,
};

use axon_risk::RiskConfig;

use crate::backtest::instrument_key_for;
use crate::book_sampler::{BookRecorder, BookSampler, SharedBook};
use crate::exchange_gateway::ExchangeGateway;
use crate::live_sink::LiveOrderGateway;
use crate::pump::{Gap, KernelPump};
use crate::risk_check::{EngineRiskCheck, EventRiskLimits, RiskHandle};

/// 行情 fan-out 通道容量（与 `live_driver` 同值：tick 节奏下不会触顶）
const FANOUT_CHANNEL_CAPACITY: usize = 4096;

/// 单次缺口补灌的最大拉取根数（`fetch_ohlcv` 无 since 参数、只能取最近 N 根）
const MAX_GAP_FETCH: usize = 1000;

/// paper 账面快照（全部虚拟，无需交易所对账）
#[derive(Debug, Clone, Serialize)]
pub struct PaperSnapshot {
    /// 当前权益（NAV：现金 + 持仓按最近价盯市）
    pub equity: f64,
    /// 非零持仓（key = `"BASE/QUOTE"`，值 = 净持仓数量）
    pub positions: BTreeMap<String, f64>,
}

/// 回放簿过期品种：超过 [`crate::book_sampler::BOOK_TTL`] 没有新记录注入。
fn stale_replay_instruments(
    progress: &HashMap<String, std::time::Instant>,
    now: std::time::Instant,
) -> Vec<String> {
    progress
        .iter()
        .filter(|(_, last)| now.duration_since(**last) > crate::book_sampler::BOOK_TTL)
        .map(|(instrument, _)| instrument.clone())
        .collect()
}

/// 统一内核的纸面驱动器
///
/// gateway 可选：`Some` 泵实时行情，`None` 走 [`Self::feed_bar`] 手工灌 bar。
pub struct PaperDriver {
    /// 内核配置（含栅栏品种全集兜底）
    config: KernelConfig,
    /// 品种口径表（key = 完整 instrument_id；旧 Rust 路径为 `"BASE/QUOTE"`）。
    instruments: BTreeMap<String, Instrument>,
    /// instrument → 交易所 symbol 反查表，缺口补灌按 `gap.instrument` 找 fetch 入参
    by_instrument: Vec<(String, Instrument, ExchangeSymbol)>,
    /// 订阅品种（gateway 模式 connect 用）
    symbols: Vec<ExchangeSymbol>,
    /// 交易所网关；PaperSink 不下单，无需 move 进 sink，常驻 self 即可
    gateway: Option<ExchangeGateway>,
    /// 行情泵（仅 gateway 模式存在）
    pump: Option<KernelPump>,
    /// 统一内核；`tick` / `feed_bar` / `snapshot` 要求已启动
    kernel: Option<Kernel>,
    /// `feed_bar` 事件的递增序列号
    next_seq: u64,
    /// B3 风控：start 时注入 PaperSink 的配置（None = 默认 AllowAllRisk，
    /// 行为同接线前）；`f64` 是单品种仓名义额上限，`None` 表示不做名义额检查
    risk: Option<(RiskConfig, Option<f64>)>,
    /// 事件驱动额外限制（频率/价格带）；仅在注入 risk 时生效
    event_risk_limits: Option<EventRiskLimits>,
    /// 各品种完整簿句柄（gateway 模式订阅；失败的品种不在表中）
    books: HashMap<String, SharedBook>,
    /// 簿取样与 TTL
    book_sampler: BookSampler,
    /// 可选 JSONL 录制器
    book_recorder: Option<BookRecorder>,
    /// true = REST feed_bar 是唯一 K 线来源，pump 忽略 WS Kline/缺口；
    /// 默认 false，保留 Rust gateway 调用方原有的 WS K 线主源语义。
    rest_bar_source: bool,
    /// 可选文件簿回放（与 gateway 互斥；feed_bar 模式可同时使用）
    book_replay: Option<crate::book_replay::FileBookReplay>,
    /// 回放各品种最后一次注入的墙钟时刻，用于 EOF/停滞后的 TTL 清理
    replay_last_progress: HashMap<String, std::time::Instant>,
    /// start 成功后的引擎句柄，上层经它回灌当日盈亏（联动熔断）/ 跨日清零
    risk_handle: Option<RiskHandle>,
}

impl PaperDriver {
    /// 构造驱动器：解析品种口径，gateway 模式接好行情 fan-out
    ///
    /// session 传 `None` 进入 feed_bar 驱动模式（`connect` 直接 Ok）。
    pub fn new(
        session: Option<Arc<tokio::sync::Mutex<Box<dyn ExchangeSession>>>>,
        config: KernelConfig,
        symbols: Vec<String>,
    ) -> Result<Self, String> {
        let resolved = symbols
            .into_iter()
            .map(|raw| {
                let key = instrument_key_for(&raw);
                let instrument = config.instrument_mode.instrument(&key);
                let id = key.clone();
                (id, instrument, raw)
            })
            .collect();
        Self::from_resolved(session, config, resolved)
    }

    /// 新 Python 入口：完整 instrument_id + 显式 raw 交易所代码。
    pub fn new_with_instrument_ids(
        session: Option<Arc<tokio::sync::Mutex<Box<dyn ExchangeSession>>>>,
        config: KernelConfig,
        instrument_ids: Vec<String>,
        raw_symbols: Option<Vec<String>>,
    ) -> Result<Self, String> {
        if instrument_ids.is_empty() {
            return Err("至少需要一个 instrument_id".to_string());
        }
        let mut resolved = Vec::with_capacity(instrument_ids.len());
        for (index, id) in instrument_ids.into_iter().enumerate() {
            let instrument = config
                .instruments_by_id
                .instrument(&id)
                .cloned()
                .ok_or_else(|| {
                    format!("缺少市场适配器/Instrument 规格：instrument_id {id} 未注册")
                })?;
            let raw = match raw_symbols.as_ref() {
                Some(raws) => raws
                    .get(index)
                    .cloned()
                    .ok_or_else(|| "raw_symbols 数量必须与 instrument_ids 一致".to_string())?,
                None => config
                    .instruments_by_id
                    .raw_symbol(&id)
                    .map(str::to_string)
                    .ok_or_else(|| format!("instrument_id {id} 缺少 raw symbol 映射"))?,
            };
            resolved.push((id, instrument, raw));
        }
        Self::from_resolved(session, config, resolved)
    }

    fn from_resolved(
        session: Option<Arc<tokio::sync::Mutex<Box<dyn ExchangeSession>>>>,
        mut config: KernelConfig,
        resolved: Vec<(String, Instrument, String)>,
    ) -> Result<Self, String> {
        if resolved.is_empty() {
            return Err("至少需要一个交易品种".to_string());
        }
        // 品种口径表 + 栅栏全局兜底（feed_bar 手工灌事件时依赖它放行步进）
        let mut instruments = BTreeMap::new();
        let mut expected = HashSet::new();
        let mut exchange_symbols = Vec::with_capacity(resolved.len());
        let mut by_instrument = Vec::with_capacity(resolved.len());
        for (id, instrument, raw) in resolved {
            expected.insert(id.clone());
            by_instrument.push((id.clone(), instrument.clone(), ExchangeSymbol(raw.clone())));
            instruments.insert(id, instrument);
            exchange_symbols.push(ExchangeSymbol(raw));
        }
        config.expected_instruments = expected;

        let pump_routes = by_instrument
            .iter()
            .map(|(instrument_id, instrument, raw)| {
                (instrument_id.clone(), instrument.clone(), raw.0.clone())
            });
        let (gateway, pump) = match session {
            Some(session) => {
                // fan-out 接收端交给 pump，发送端交给网关（与 LiveDriver 同构）
                let (fanout_tx, fanout_rx) = mpsc::channel(FANOUT_CHANNEL_CAPACITY);
                let gateway = ExchangeGateway::shared(session)?.with_market_data_fanout(fanout_tx);
                let pump =
                    KernelPump::with_instrument_mode(fanout_rx, config.instrument_mode.clone())
                        .with_instrument_routes(pump_routes);
                (Some(gateway), Some(pump))
            }
            None => (None, None),
        };
        Ok(Self {
            config,
            instruments,
            by_instrument,
            symbols: exchange_symbols,
            gateway,
            pump,
            kernel: None,
            next_seq: 0,
            risk: None,
            risk_handle: None,
            event_risk_limits: None,
            books: HashMap::new(),
            book_sampler: BookSampler::default(),
            book_recorder: None,
            rest_bar_source: false,
            book_replay: None,
            replay_last_progress: HashMap::new(),
        })
    }

    /// 注入 pre-trade 风控（B3）：start 时装配进 PaperSink
    ///
    /// `max_position_value` 是单品种目标净仓的金额上限（金额口径；None = 不查）。
    /// 不调用此方法时 PaperSink 用默认 `AllowAllRisk`，行为同接线前。
    pub fn with_risk(mut self, config: RiskConfig, max_position_value: Option<f64>) -> Self {
        self.set_risk(config, max_position_value);
        self
    }

    /// 非消耗版装配（pyo3 绑定层复用）：driver 已在锁里，无法走 consuming builder
    pub fn set_risk(&mut self, config: RiskConfig, max_position_value: Option<f64>) {
        self.risk = Some((config, max_position_value));
    }

    /// 设置事件驱动额外限制（频率/价格带）；需先 `with_risk`/`set_risk`。
    /// 不调用时这些规则全部关闭，保持既有行为。
    pub fn set_event_risk_limits(&mut self, limits: EventRiskLimits) {
        self.event_risk_limits = Some(limits);
    }

    /// start 成功后的风控引擎句柄（未注入风控时为 None）
    pub fn risk_handle(&self) -> Option<&RiskHandle> {
        self.risk_handle.as_ref()
    }

    /// 连接交易所并订阅品种（gateway 模式；失败时网关保留可重试）
    pub fn connect(&mut self) -> Result<(), String> {
        let outcome = match self.gateway.as_mut() {
            Some(gateway) => gateway
                .connect_sync()
                .and_then(|()| gateway.subscribe(&self.symbols, &self.config.interval)),
            // feed_bar 模式无外部资源
            None => return Ok(()),
        };
        if outcome.is_ok()
            && let Some(gateway) = self.gateway.as_ref()
        {
            // 簿订阅是增强项：失败只告警，不影响 bar 主流程。
            for symbol in &self.symbols {
                match gateway.subscribe_book(symbol) {
                    Ok(book) => {
                        let Some((instrument_id, _, _)) =
                            self.by_instrument.iter().find(|(_, _, raw)| raw == symbol)
                        else {
                            continue;
                        };
                        self.books.insert(instrument_id.clone(), book);
                    }
                    Err(err) => tracing::warn!(
                        %err, symbol = %symbol.0,
                        "paper 簿订阅失败，策略簿视图不可用"
                    ),
                }
            }
        }
        outcome
    }

    /// 声明 REST `feed_bar` 是唯一 K 线来源；仅 gateway + REST 混合模式使用。
    /// 必须在 start 前调用，避免运行中切换泵的输入语义。
    pub fn set_rest_bar_source(&mut self, enabled: bool) {
        self.rest_bar_source = enabled;
        if let Some(pump) = self.pump.as_mut() {
            pump.set_accept_klines(!enabled);
        }
    }

    /// 启用盘口 JSONL 录制（追加写；仅 seq 推进时记录）。
    pub fn with_book_recording(
        mut self,
        path: impl AsRef<std::path::Path>,
    ) -> Result<Self, String> {
        let recorder = BookRecorder::open(path).map_err(|e| format!("打开簿录制文件失败: {e}"))?;
        self.book_recorder = Some(recorder);
        Ok(self)
    }

    /// 启用 JSONL 簿文件回放。与 gateway 实时行情互斥（同时设置返回 Err）；
    /// `rows_per_tick` 为每拍推进的最大有效记录数，0 表示暂停推进。
    pub fn with_book_replay(
        mut self,
        path: impl AsRef<std::path::Path>,
        rows_per_tick: usize,
    ) -> Result<Self, String> {
        if self.gateway.is_some() {
            return Err("簿文件回放不能与 gateway 实时行情同时使用".to_string());
        }
        let replay = if self.config.instruments_by_id.is_empty() {
            crate::book_replay::FileBookReplay::open(
                path,
                self.config.instrument_mode.clone(),
                rows_per_tick,
            )?
        } else {
            crate::book_replay::FileBookReplay::open_with_registry(
                path,
                self.config.instrument_mode.clone(),
                self.config.instruments_by_id.clone(),
                rows_per_tick,
            )?
        };
        self.book_replay = Some(replay);
        Ok(self)
    }

    /// 起跑：建内核（PaperSink 虚拟撮合）、注册策略宿主
    pub fn start(&mut self, hosts: Vec<Box<dyn StrategyHost>>) -> Result<(), String> {
        if self.kernel.is_some() {
            return Err("内核已启动，不可重复 start".to_string());
        }
        if hosts.is_empty() {
            return Err("至少需要一个策略宿主".to_string());
        }
        // B3：有风控配置则装配 EngineRiskCheck 进 PaperSink，并把句柄留出供
        // 上层回灌当日盈亏；无配置保持 AllowAllRisk（opt-in，行为不变）
        let mut sink = PaperSink::new();
        if let Some((risk_config, max_position_value)) = self.risk.take() {
            let (mut check, handle) = EngineRiskCheck::new(risk_config, max_position_value);
            if let Some(limits) = self.event_risk_limits.take() {
                check = check.with_event_limits(limits);
            }
            sink = sink.with_risk(Box::new(check));
            self.risk_handle = Some(handle);
        }
        let mut kernel = Kernel::new(self.config.clone(), Box::new(sink));
        kernel.set_manifest(RunManifest::default());
        for host in hosts {
            kernel.add_host(host);
        }
        self.kernel = Some(kernel);
        Ok(())
    }

    /// 手工灌一根收市 bar（feed_bar 驱动模式）
    ///
    /// 事件时间戳 = 收市时刻（`bar.timestamp + interval`，防前视）；
    /// `instrument_id` 必须是 `new` 时声明过的统一身份，未知 ID 直接报错。
    /// 旧 Rust 测试仍可传 raw/legacy symbol；完整 ID 不会被当作交易所代码。
    #[allow(clippy::too_many_arguments)]
    pub fn feed_bar(
        &mut self,
        instrument_id: &str,
        start_ts_nanos: i64,
        open: f64,
        high: f64,
        low: f64,
        close: f64,
        volume: f64,
    ) -> Result<(), String> {
        let kernel = self
            .kernel
            .as_mut()
            .ok_or_else(|| "内核未启动，请先 start".to_string())?;
        let resolved_id = if self.instruments.contains_key(instrument_id) {
            instrument_id.to_string()
        } else if !instrument_id.contains('.') {
            // 仅无 '.' 的旧 raw/legacy 输入允许归一化回退。
            instrument_key_for(instrument_id)
        } else {
            instrument_id.to_string()
        };
        let instrument =
            self.instruments.get(&resolved_id).cloned().ok_or_else(|| {
                format!("instrument_id {instrument_id} 未在 new 时声明，无法灌 bar")
            })?;
        let bar_ts = Timestamp::from_nanos(start_ts_nanos);
        let close_ts = close_time(bar_ts, &self.config.interval)
            .ok_or_else(|| format!("无效的 K 线周期: {}", self.config.interval))?;
        let mut market_event = MarketDataEvent::new(
            self.next_seq,
            close_ts,
            MarketDataPayload::BarClosed {
                instrument,
                interval: self.config.interval.clone(),
                bar: Bar {
                    timestamp: bar_ts,
                    open: Price::from_f64(open),
                    high: Price::from_f64(high),
                    low: Price::from_f64(low),
                    close: Price::from_f64(close),
                    volume: Quantity::from_f64(volume),
                },
            },
        );
        market_event.instrument_id = Some(resolved_id);
        self.next_seq += 1;
        kernel
            .enqueue_external(Event::MarketData(market_event), None)
            .map_err(kerr)
    }

    /// 推进一拍：排空交易所回报 → 泵行情 → 断线补齐 → 步进消化
    pub fn tick(&mut self) -> Result<(), String> {
        self.tick_with_now(std::time::Instant::now())
    }

    /// `now` 可注入的 tick：生产用墙钟，测试用它确定性验证簿 TTL。
    fn tick_with_now(&mut self, now: std::time::Instant) -> Result<(), String> {
        let kernel = self
            .kernel
            .as_mut()
            .ok_or_else(|| "内核未启动，请先 start".to_string())?;
        // 1. 排空交易所回报；poll_updates 同时负责把行情搬进 fan-out 通道
        //    （行情 → pump 只从这里驱动，不排它 gateway 模式行情就断流）
        if let Some(gateway) = self.gateway.as_mut() {
            gateway.poll_updates()?;
        }
        // 2. 泵走 fanout 里攒的行情（feed_bar 模式无 pump，事件已直接入队）
        if let Some(pump) = self.pump.as_mut() {
            for event in pump.drain().events {
                kernel.enqueue_external(event, None).map_err(kerr)?;
            }
            // 泵侧质量计数逐拍同步给内核（绝对值覆盖，幂等）：纯观测，不影响事件流
            kernel.set_quality_report(pump.quality());
        }
        // 3. 断线补齐：缺口快照 → 反查品种 → fetch 历史 bar → 灌回同一条管道
        if !self.rest_bar_source
            && let (Some(pump), Some(gateway)) = (self.pump.as_mut(), self.gateway.as_ref())
        {
            for gap in pump.gaps().to_vec() {
                backfill_gap(pump, gateway, kernel, &self.by_instrument, &gap)?;
            }
        }
        // 4. 步进消化（补灌事件按收市时刻入队，EventQueue 天然把它们插到正确
        //    历史位置；多品种时栅栏未齐则本轮空转，等待后续 bar）
        // 3.5 先取样完整簿注入（live/paper 共用逻辑），再步进。
        self.book_sampler
            .sync_to_kernel(kernel, &self.books, now, self.book_recorder.as_mut());
        // 3.6 文件回放：每拍推进 N 条，注入完整簿并构造 quote 触发事件。
        // TTL 与实时路径同值（30s 墙钟）：EOF/暂停后不再有新记录，簿到期移除；
        // 持续快进时每拍都有注入，视为鲜活。
        if let Some(replay) = self.book_replay.as_mut() {
            // 先清理过期簿，避免本拍回调还能读到已停滞的品种。
            for instrument_id in stale_replay_instruments(&self.replay_last_progress, now) {
                kernel.remove_book_for_id(&instrument_id);
                self.replay_last_progress.remove(&instrument_id);
            }
            let batch = replay.poll_batch();
            for (instrument_id, instrument, snapshot) in batch {
                self.replay_last_progress.insert(instrument_id.clone(), now);
                if !self.instruments.contains_key(&instrument_id) {
                    self.instruments
                        .insert(instrument_id.clone(), instrument.clone());
                }
                kernel.set_book_snapshot_for_id(
                    instrument_id.clone(),
                    instrument.clone(),
                    snapshot.clone(),
                );
                let event =
                    crate::book_sampler::quote_trigger_event(instrument_id, instrument, &snapshot);
                // 回放事件可由文件重建，不写 journal，避免污染崩溃恢复输入。
                kernel.enqueue_in_memory(event);
                // 必须立即消化到队列空：kernel 的 quote 视图取自 ctx.books，
                // 若同品种多行先整批 set 再统一 step，前面的 quote 会读到最后
                // 一条快照（中间行被静默覆盖）。逐条注入、逐条分发保证一一对应。
                while kernel.step().map_err(kerr)? {}
            }
        }
        while kernel.step().map_err(kerr)? {}
        // 5. PaperSink::poll 恒空，保持与 LiveDriver 相同的 tick 收尾节奏
        kernel.poll_external().map_err(kerr)
    }

    /// 运行中账面快照（虚拟撮合，可直接读内核账务）
    pub fn snapshot(&self) -> Result<PaperSnapshot, String> {
        let kernel = self
            .kernel
            .as_ref()
            .ok_or_else(|| "内核未启动，请先 start".to_string())?;
        Ok(PaperSnapshot {
            equity: kernel.equity_snapshot(),
            positions: kernel.positions_snapshot(),
        })
    }

    /// 运行期成交增量读取：自游标 `cursor` 起的新成交（append-only、不消费）
    ///
    /// 游标语义 = `fills_detail` 下标（`fill_id` 全局唯一且单调递增）：调用方
    /// 拉走后把游标推进 `returned.len()` 即可增量拉新；越界游标安全为空。
    /// paper 账面纯内存，重启即清零，游标随之从 0 重新开始。
    pub fn fills_since(&self, cursor: usize) -> Result<Vec<FillRecord>, String> {
        let kernel = self
            .kernel
            .as_ref()
            .ok_or_else(|| "内核未启动，请先 start".to_string())?;
        Ok(kernel.fills_since(cursor).to_vec())
    }

    /// 运行期已配对交易增量读取：自游标 `cursor` 起的新配对交易（append-only、不消费）
    ///
    /// 游标语义 = 引擎 `bt_state.trades` 下标（只在完全平仓/反手时 append，
    /// 顺序与配对完成时间一致）：调用方拉走后把游标推进 `returned.len()` 即可。
    /// 与 trades 配套的 `entry_fill_ids`/`exit_fill_ids` 直接引用 fill_id，
    /// 可与 [`Self::fills_since`] 的游标各自独立推进、互不影响。
    pub fn trades_since(&self, cursor: usize) -> Result<Vec<TradeRecord>, String> {
        let kernel = self
            .kernel
            .as_ref()
            .ok_or_else(|| "内核未启动，请先 start".to_string())?;
        Ok(kernel.trades_since(cursor).to_vec())
    }

    /// 收尾：paper 账纯内存、无外部挂起资源；停机时把泵的末拍质量计数收进
    /// 内核并落观测（paper 不挂 journal → 计数仅落 `info` 日志，不发明新路径）。
    pub fn shutdown(&mut self) -> Result<(), String> {
        // gateway 持有行情 WS/簿维护任务；paper 停止时必须显式断开。
        // feed_bar/replay 模式为 None，保持原 no-op；重复 disconnect 由会话保证幂等。
        if let Some(gateway) = self.gateway.as_mut() {
            gateway.disconnect()?;
        }
        if let Some(kernel) = self.kernel.as_mut() {
            if let Some(pump) = self.pump.as_ref() {
                kernel.set_quality_report(pump.quality());
            }
            kernel.flush_quality_sidecar();
        }
        Ok(())
    }
}

/// `KernelError` → `String` 的统一映射（与 `live_driver` 同款）
fn kerr(e: KernelError) -> String {
    e.to_string()
}

/// 把一个缺口的最新历史 bar 拉回来灌进内核（`tick` 第 3 步的落点）
///
/// 自由函数而非 `PaperDriver` 方法：调用点同时借出 kernel / pump / gateway /
/// by_instrument 四个字段，self 方法会立刻撞借用检查。品种不在反查表里只告警
/// 跳过——缺口理论不该来自未声明品种，兜底不炸 tick。
fn backfill_gap(
    pump: &mut KernelPump,
    gateway: &ExchangeGateway,
    kernel: &mut Kernel,
    by_instrument: &[(String, Instrument, ExchangeSymbol)],
    gap: &Gap,
) -> Result<(), String> {
    let Some((_, _, symbol)) = by_instrument
        .iter()
        .find(|(id, _, _)| *id == gap.instrument_id)
    else {
        tracing::warn!(instrument = ?gap.instrument, "kernel paper: 缺口品种不在声明表里，跳过补灌");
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use axon_core::types::SwapSettle;
    use axon_exchange::types::{ExchangeId, Kline, WsMessage};
    use axon_kernel::{BarClosedEvent, HostCtx, InstrumentMode, OrderIntent, SeedLiquidity};
    use rust_decimal::Decimal;

    const START: i64 = 1_700_000_000_000_000_000;
    const ONE_MIN: i64 = 60_000_000_000;

    /// 近零摩擦配置：fee=0；half_spread 必须为正——引擎把 `<=0` 视为不种
    /// 盘口（matching/engine.rs seed_liquidity 守卫），盘口为空时市价单零成交，
    /// paper 账面会恒空仓。取 0.05 让成交价（mid±0.05）断言数字整洁
    fn paper_config() -> KernelConfig {
        KernelConfig {
            initial_cash: 10_000.0,
            fee_rate: 0.0,
            interval: "1m".into(),
            seed: SeedLiquidity {
                half_spread: 0.05,
                ..SeedLiquidity::default()
            },
            ..KernelConfig::default()
        }
    }

    /// 按预设比例序列逐 bar 下 `SetTarget` 的测试宿主（蓝本：live_driver 的 CycleHost）
    struct RatioHost {
        ratios: Vec<f64>,
        idx: usize,
    }

    impl RatioHost {
        fn new(ratios: Vec<f64>) -> Self {
            Self { ratios, idx: 0 }
        }
    }

    impl StrategyHost for RatioHost {
        fn name(&self) -> &str {
            "ratio"
        }

        fn on_event(&mut self, ev: &BarClosedEvent<'_>, _ctx: &HostCtx) -> Vec<OrderIntent> {
            let ratio = self.ratios[self.idx.min(self.ratios.len() - 1)];
            self.idx += 1;
            vec![OrderIntent::SetTarget {
                instrument_id: ev.instrument_id.to_string(),
                instrument: ev.instrument.clone(),
                target_ratio: ratio,
            }]
        }
    }

    /// 灌一根 OHLC 相同的平价 bar 便捷函数
    fn feed_flat(driver: &mut PaperDriver, symbol: &str, idx: i64, price: f64) {
        driver
            .feed_bar(
                symbol,
                START + idx * ONE_MIN,
                price,
                price,
                price,
                price,
                10.0,
            )
            .expect("灌 bar 应成功");
    }

    /// T1：feed_bar 全链路——建仓 → 盯市 → 清仓，虚拟撮合亏盈全部落在内核账务
    #[test]
    fn feed_bar_roundtrip_matches_paper_ledger() {
        let mut driver =
            PaperDriver::new(None, paper_config(), vec!["BTCUSDT".into()]).expect("构造成功");
        driver.connect().expect("feed_bar 模式 connect 直接 Ok");
        driver
            .start(vec![Box::new(RatioHost::new(vec![0.3, 0.0]))])
            .expect("start 成功");

        // bar0 close=100：SetTarget 0.3 → 目标 30 股；买单价 = mid+0.05 = 100.05，
        // 现金 = 10000 − 30×100.05 = 6998.5；盯市 equity = 现金 + 30×100 = 9998.5
        feed_flat(&mut driver, "BTCUSDT", 0, 100.0);
        driver.tick().expect("tick 应成功");
        let snap = driver.snapshot().expect("snapshot 成功");
        let qty = snap.positions.get("BTC/USDT").copied().unwrap_or(0.0);
        assert!((qty - 30.0).abs() < 1e-6, "目标仓位 30 股: {qty}");
        assert!(
            (snap.equity - 9_998.5).abs() < 1e-6,
            "建仓后权益 =现金 6998.5 + 持仓盯市 3000: {}",
            snap.equity
        );

        // bar1 close=110：SetTarget 0.0 → 清仓卖单吃 bid = 110−0.05 = 109.95，
        // 现金 = 6998.5 + 30×109.95 = 10297.0
        feed_flat(&mut driver, "BTCUSDT", 1, 110.0);
        driver.tick().expect("tick 应成功");
        let snap = driver.snapshot().expect("snapshot 成功");
        assert!(
            snap.positions.is_empty(),
            "清仓后持仓应为空: {:?}",
            snap.positions
        );
        assert!(
            (snap.equity - 10_297.0).abs() < 1e-6,
            "清仓后权益 = 全部落袋(含 0.05 价差成本): {}",
            snap.equity
        );
    }

    /// T1b：fills_since 增量游标——fill_id 单调递增、游标推进增量拉新、越界安全为空
    #[test]
    fn fills_since_incremental_cursor() {
        let mut driver =
            PaperDriver::new(None, paper_config(), vec!["BTCUSDT".into()]).expect("构造成功");
        // 未启动即拉取：明确报错，不静默给空
        let err = driver.fills_since(0).unwrap_err();
        assert!(err.contains("内核未启动"), "未启动报错: {err}");

        driver.connect().expect("feed_bar 模式 connect 直接 Ok");
        driver
            .start(vec![Box::new(RatioHost::new(vec![0.3, 0.0]))])
            .expect("start 成功");

        // bar0 close=100：建仓 30 股 @ mid+0.05 = 100.05
        feed_flat(&mut driver, "BTCUSDT", 0, 100.0);
        driver.tick().expect("tick 应成功");
        let fills = driver.fills_since(0).expect("拉取成功");
        assert_eq!(fills.len(), 1, "建仓应产出 1 笔成交");
        assert_eq!(fills[0].fill_id, 0);
        assert_eq!(fills[0].quantity.as_f64(), 30.0);
        assert!((fills[0].price.as_f64() - 100.05).abs() < 1e-6);
        assert!(matches!(fills[0].taker_side, axon_core::market::Side::Buy));
        // 游标推进到返回 len 后重拉：无新增（append-only、不消费）
        assert!(driver.fills_since(1).expect("重拉成功").is_empty());

        // bar1 close=110：清仓 30 股 @ 110−0.05 = 109.95
        feed_flat(&mut driver, "BTCUSDT", 1, 110.0);
        driver.tick().expect("tick 应成功");
        let fills = driver.fills_since(1).expect("增量拉取成功");
        assert_eq!(fills.len(), 1, "清仓只新增 1 笔");
        assert_eq!(fills[0].fill_id, 1, "fill_id 单调递增");
        assert!(matches!(fills[0].taker_side, axon_core::market::Side::Sell));
        assert_eq!(fills[0].quantity.as_f64(), 30.0, "quantity 为正数绝对量");
        assert!((fills[0].price.as_f64() - 109.95).abs() < 1e-6);

        // 越界游标安全为空
        assert!(driver.fills_since(999).expect("越界游标返回空").is_empty());
    }

    /// 只交易 BTC 的宿主（T2 多品种栅栏用）
    struct BtcOnlyHost;

    impl StrategyHost for BtcOnlyHost {
        fn name(&self) -> &str {
            "btc_only"
        }

        fn on_event(&mut self, ev: &BarClosedEvent<'_>, _ctx: &HostCtx) -> Vec<OrderIntent> {
            if ev.instrument.base().as_str() == "BTC" {
                vec![OrderIntent::SetTarget {
                    instrument_id: ev.instrument_id.to_string(),
                    instrument: ev.instrument.clone(),
                    target_ratio: 0.3,
                }]
            } else {
                vec![]
            }
        }
    }

    /// T2：多品种栅栏——品种全集有 BTC/ETH 时，单灌一根 bar 不触发决策，
    /// 两根都到齐才放行步进（`expected_instruments` 兜底口径）。
    #[test]
    fn multi_symbol_barrier_gates_decisions() {
        let mut driver = PaperDriver::new(
            None,
            paper_config(),
            vec!["BTCUSDT".into(), "ETHUSDT".into()],
        )
        .expect("构造成功");
        driver.connect().expect("feed_bar 模式 connect 直接 Ok");
        driver
            .start(vec![Box::new(BtcOnlyHost)])
            .expect("start 成功");

        // 只灌 BTC：全局栅栏等 ETH，step 不推进，不应产生持仓
        feed_flat(&mut driver, "BTCUSDT", 0, 100.0);
        driver.tick().expect("栅栏等待不算失败");
        let snap = driver.snapshot().expect("snapshot 成功");
        assert!(
            snap.positions.is_empty(),
            "栅栏未放行前不应有决策: {:?}",
            snap.positions
        );

        // ETH 到齐：栅栏放行，BTC 建仓 30 股
        feed_flat(&mut driver, "ETHUSDT", 0, 50.0);
        driver.tick().expect("tick 应成功");
        let snap = driver.snapshot().expect("snapshot 成功");
        let btc_qty = snap.positions.get("BTC/USDT").copied().unwrap_or(0.0);
        assert!(
            (btc_qty - 30.0).abs() < 1e-6,
            "BTC 目标仓位 30 股: {btc_qty}"
        );
        assert!(
            !snap.positions.contains_key("ETH/USDT"),
            "ETH 无决策不应有仓: {:?}",
            snap.positions
        );
    }

    /// T3：Swap 模式下品种口径表应产出 Swap instrument（永续 paper 的账务前提）
    #[test]
    fn swap_mode_resolves_swap_instrument() {
        let config = KernelConfig {
            instrument_mode: InstrumentMode::Swap {
                settle: SwapSettle::UsdMargin,
                contract_size: 1.0,
            },
            ..paper_config()
        };
        let driver = PaperDriver::new(None, config, vec!["BTCUSDT".into()]).expect("构造成功");
        let instrument = driver
            .instruments
            .get("BTC/USDT")
            .expect("品种表按 BASE/QUOTE 建");
        assert!(
            matches!(instrument, Instrument::Swap(_)),
            "Swap 模式必须解析为 Swap instrument: {instrument:?}"
        );
    }

    /// T4：断线重连补齐——WS 漏推中间一根 bar，tick 的缺口补灌从 REST 拉回重放
    /// （决策次数不变）；重推同一根 bar 被去重。账面语义与 T1 同源：
    /// equity = 10000 − half_spread × Σ|调仓量|
    #[test]
    fn gateway_gap_backfill_replays_missing_bars() {
        use axon_exchange::types::{ExchangeId, Kline, WsMessage};
        use rust_decimal::Decimal;
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};

        // 按到达序计数 + 记录见过的 bar 起点：决策 4 次（不因补灌翻倍）、
        // 补灌 bar 插到正确历史位置
        #[derive(Default)]
        struct CountHost {
            calls: Arc<AtomicUsize>,
            seen: Arc<Mutex<Vec<i64>>>,
        }

        impl StrategyHost for CountHost {
            fn name(&self) -> &str {
                "count"
            }

            fn on_event(&mut self, ev: &BarClosedEvent<'_>, _ctx: &HostCtx) -> Vec<OrderIntent> {
                let idx = self.calls.fetch_add(1, Ordering::SeqCst);
                if let Ok(mut seen) = self.seen.lock() {
                    seen.push(ev.bar.timestamp.nanos);
                }
                // 首根建仓 0.3、随后全平：固定数字让滑点损耗可手算
                let ratios = [0.3, 0.0, 0.0, 0.0];
                vec![OrderIntent::SetTarget {
                    instrument_id: ev.instrument_id.to_string(),
                    instrument: ev.instrument.clone(),
                    target_ratio: ratios[idx.min(ratios.len() - 1)],
                }]
            }
        }

        // 收市 bar 形状的 WS kline（OHLC 同价 100）
        fn ws_kline(start_ns: i64) -> WsMessage {
            WsMessage::Kline(Kline {
                symbol: ExchangeSymbol("BTCUSDT".to_string()),
                interval: "1m".to_string(),
                open: Decimal::from(100),
                high: Decimal::from(100),
                low: Decimal::from(100),
                close: Decimal::from(100),
                volume: Decimal::from(10),
                // 测试常量按纳秒书写（内核口径），wire 契约是毫秒，换算后直填
                timestamp_ms: start_ns / 1_000_000,
                is_closed: true,
            })
        }

        let (session, handle) = crate::test_support::mock_session(ExchangeId::Binance);
        let mut driver = PaperDriver::new(Some(session), paper_config(), vec!["BTCUSDT".into()])
            .expect("构造成功");
        driver.connect().expect("mock connect 成功");
        let host = CountHost::default();
        let calls = Arc::clone(&host.calls);
        let seen = Arc::clone(&host.seen);
        driver.start(vec![Box::new(host)]).expect("start 成功");

        // WS 推 t0/t1/t3（漏 t2），REST 历史里备好 t2
        for offset in [0, ONE_MIN, 3 * ONE_MIN] {
            handle.push_message(ws_kline(START + offset));
        }
        handle.state().ohlcv = vec![Bar {
            timestamp: Timestamp::from_nanos(START + 2 * ONE_MIN),
            open: Price::from_f64(100.0),
            high: Price::from_f64(100.0),
            low: Price::from_f64(100.0),
            close: Price::from_f64(100.0),
            volume: Quantity::from_f64(10.0),
        }];
        driver.tick().expect("tick 应成功");

        assert_eq!(calls.load(Ordering::SeqCst), 4, "4 根 bar 各决策一次");
        let mut seen_sorted = seen.lock().unwrap().clone();
        seen_sorted.sort();
        seen_sorted.dedup();
        assert_eq!(
            seen_sorted,
            vec![
                START,
                START + ONE_MIN,
                START + 2 * ONE_MIN,
                START + 3 * ONE_MIN
            ],
            "补灌的 t2 必须插到正确历史位置: {seen_sorted:?}"
        );

        // 全平后账面 = 10000 − 0.05 × (30 + 30)
        let snap = driver.snapshot().expect("snapshot 成功");
        assert!(
            snap.positions.is_empty(),
            "全平后持仓应为空: {:?}",
            snap.positions
        );
        assert!(
            (snap.equity - 9_997.0).abs() < 1e-6,
            "权益 = 10000 − 3.0 价差损耗: {}",
            snap.equity
        );

        // 重推 t2（模拟交易所乱序补发）：必须被去重，不再触发决策 / 补灌
        handle.push_message(ws_kline(START + 2 * ONE_MIN));
        driver.tick().expect("tick 应成功");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            4,
            "重复 bar 不得触发第二次决策"
        );
    }

    #[test]
    fn rest_bar_source_ignores_ws_klines_but_keeps_trades() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Default)]
        struct EventCountHost {
            bars: Arc<AtomicUsize>,
            trades: Arc<Mutex<Vec<f64>>>,
        }

        impl StrategyHost for EventCountHost {
            fn name(&self) -> &str {
                "rest-source-count"
            }

            fn on_event(&mut self, _ev: &BarClosedEvent<'_>, _ctx: &HostCtx) -> Vec<OrderIntent> {
                self.bars.fetch_add(1, Ordering::SeqCst);
                Vec::new()
            }

            fn on_trade(
                &mut self,
                ev: &axon_kernel::TradeEvent<'_>,
                ctx: &HostCtx,
            ) -> Vec<OrderIntent> {
                assert_eq!(ctx.price(ev.instrument_id), Some(101.0));
                self.trades.lock().unwrap().push(ev.price);
                Vec::new()
            }
        }

        let (session, handle) = crate::test_support::mock_session(ExchangeId::Binance);
        let mut driver = PaperDriver::new(Some(session), paper_config(), vec!["BTCUSDT".into()])
            .expect("构造成功");
        driver.set_rest_bar_source(true);
        driver.connect().expect("mock connect 成功");
        let host = EventCountHost::default();
        let bars = Arc::clone(&host.bars);
        let trades = Arc::clone(&host.trades);
        driver.start(vec![Box::new(host)]).expect("start 成功");

        handle.push_message(ws_kline_for_rest_test(START));
        handle.push_message(WsMessage::Trade(axon_exchange::types::Trade {
            symbol: ExchangeSymbol("BTCUSDT".into()),
            price: Decimal::from(101),
            quantity: Decimal::from(2),
            side: axon_exchange::types::Side::Buy,
            timestamp_ms: START / 1_000_000,
        }));
        driver.tick().expect("tick 应成功");
        assert_eq!(bars.load(Ordering::SeqCst), 0, "WS Kline 不得触发 on_bar");
        assert_eq!(*trades.lock().unwrap(), vec![101.0]);

        feed_flat(&mut driver, "BTCUSDT", 0, 100.0);
        driver.tick().expect("REST bar tick 应成功");
        assert_eq!(bars.load(Ordering::SeqCst), 1, "只有 REST bar 触发一次决策");
        driver.shutdown().expect("gateway shutdown 应断连");
    }

    fn ws_kline_for_rest_test(start_ns: i64) -> WsMessage {
        WsMessage::Kline(Kline {
            symbol: ExchangeSymbol("BTCUSDT".to_string()),
            interval: "1m".to_string(),
            open: Decimal::from(100),
            high: Decimal::from(100),
            low: Decimal::from(100),
            close: Decimal::from(100),
            volume: Decimal::from(10),
            timestamp_ms: start_ns / 1_000_000,
            is_closed: true,
        })
    }

    #[test]
    fn trade_events_are_isolated_by_instrument_and_update_ctx_prices() {
        #[derive(Debug, PartialEq)]
        struct ObservedTrade {
            instrument: String,
            ts: i64,
            price: f64,
            quantity: f64,
            is_buy: bool,
            own_last_price: Option<f64>,
            other_last_price: Option<f64>,
            ctx_event_time_ns: i64,
        }

        struct SymbolTradeHost {
            instrument: Instrument,
            other: Instrument,
            observed: Arc<Mutex<Vec<ObservedTrade>>>,
        }

        impl StrategyHost for SymbolTradeHost {
            fn name(&self) -> &str {
                "symbol-trade-probe"
            }

            fn on_event(&mut self, _ev: &BarClosedEvent<'_>, _ctx: &HostCtx) -> Vec<OrderIntent> {
                Vec::new()
            }

            fn on_trade(
                &mut self,
                ev: &axon_kernel::TradeEvent<'_>,
                ctx: &HostCtx,
            ) -> Vec<OrderIntent> {
                // 与 PythonEventHost 相同的按品种过滤：策略不得收到其他品种成交。
                if ev.instrument != &self.instrument {
                    return Vec::new();
                }
                self.observed.lock().unwrap().push(ObservedTrade {
                    instrument: ev.instrument.label(),
                    ts: ev.ts,
                    price: ev.price,
                    quantity: ev.quantity,
                    is_buy: ev.is_buy,
                    own_last_price: ctx.price_for(&self.instrument),
                    other_last_price: ctx.price_for(&self.other),
                    ctx_event_time_ns: ctx.event_time_ns,
                });
                Vec::new()
            }
        }

        fn ws_trade(symbol: &str, price: i64, quantity: i64, timestamp_ms: i64) -> WsMessage {
            WsMessage::Trade(axon_exchange::types::Trade {
                symbol: ExchangeSymbol(symbol.to_string()),
                price: Decimal::from(price),
                quantity: Decimal::from(quantity),
                side: axon_exchange::types::Side::Buy,
                timestamp_ms,
            })
        }

        let (session, handle) = crate::test_support::mock_session(ExchangeId::Binance);
        let mut driver = PaperDriver::new(
            Some(session),
            paper_config(),
            vec!["BTCUSDT".into(), "ETHUSDT".into()],
        )
        .expect("构造成功");
        let btc = driver.config.instrument_mode.instrument("BTC/USDT");
        let eth = driver.config.instrument_mode.instrument("ETH/USDT");
        driver.connect().expect("mock connect 成功");

        let btc_trades = Arc::new(Mutex::new(Vec::new()));
        let eth_trades = Arc::new(Mutex::new(Vec::new()));
        driver
            .start(vec![
                Box::new(SymbolTradeHost {
                    instrument: btc.clone(),
                    other: eth.clone(),
                    observed: Arc::clone(&btc_trades),
                }),
                Box::new(SymbolTradeHost {
                    instrument: eth.clone(),
                    other: btc.clone(),
                    observed: Arc::clone(&eth_trades),
                }),
            ])
            .expect("start 成功");

        let btc_ts_ms = 1_700_000_000_123_i64;
        handle.push_message(ws_trade("BTCUSDT", 101, 2, btc_ts_ms));
        driver.tick().expect("BTC trade tick 应成功");

        let eth_ts_ms = 1_700_000_000_456_i64;
        handle.push_message(ws_trade("ETHUSDT", 2_001, 3, eth_ts_ms));
        driver.tick().expect("ETH trade tick 应成功");

        assert_eq!(
            *btc_trades.lock().unwrap(),
            vec![ObservedTrade {
                instrument: "BTC/USDT".into(),
                ts: btc_ts_ms * 1_000_000,
                price: 101.0,
                quantity: 2.0,
                is_buy: true,
                own_last_price: Some(101.0),
                // BTC 先于 ETH 到达：第一拍不能被尚未注入的 ETH 价格污染。
                other_last_price: None,
                ctx_event_time_ns: btc_ts_ms * 1_000_000,
            }]
        );
        assert_eq!(
            *eth_trades.lock().unwrap(),
            vec![ObservedTrade {
                instrument: "ETH/USDT".into(),
                ts: eth_ts_ms * 1_000_000,
                price: 2_001.0,
                quantity: 3.0,
                is_buy: true,
                own_last_price: Some(2_001.0),
                // ETH 不得覆盖 BTC 的最新价；第二拍仍能读到 BTC 上一笔价格。
                other_last_price: Some(101.0),
                ctx_event_time_ns: eth_ts_ms * 1_000_000,
            }]
        );
        driver.shutdown().expect("gateway shutdown 应断连");
    }

    /// T5（B3）：风控注入全链路——扩仓超名义额被拒（拒单 = tick 报 risk rejected
    /// Err、账面零副作用），减仓 / 平仓放行
    #[test]
    fn risk_injection_blocks_expansion_allows_reduce() {
        // 名义额上限 2000：0.5 目标 = 50 股 × 100 = 5000 超限拒；0.1 = 1000 放行
        let mut driver = PaperDriver::new(None, paper_config(), vec!["BTCUSDT".into()])
            .expect("构造成功")
            .with_risk(RiskConfig::default(), Some(2_000.0));
        driver.connect().expect("feed_bar 模式 connect 直接 Ok");
        driver
            .start(vec![Box::new(RatioHost::new(vec![0.5, 0.1, 0.0]))])
            .expect("start 成功");
        assert!(driver.risk_handle().is_some(), "注入后应有引擎句柄");

        // bar0：扩仓 0.5 超名义额 → 拒单（lifecycle 经 `?` 上传播为 tick Err）
        feed_flat(&mut driver, "BTCUSDT", 0, 100.0);
        let err = driver.tick().expect_err("扩仓超名义额必须拒单");
        assert!(err.contains("risk rejected"), "拒单错误: {err}");
        let snap = driver.snapshot().expect("snapshot 成功");
        assert!(
            snap.positions.is_empty(),
            "拒单不得产生持仓: {:?}",
            snap.positions
        );

        // bar1：0.1 名义额 1000 限内 → 建仓 10 股（0.1 × 10000 / 100）
        feed_flat(&mut driver, "BTCUSDT", 1, 100.0);
        driver.tick().expect("限内建仓应成功");
        let qty = driver
            .snapshot()
            .expect("snapshot 成功")
            .positions
            .get("BTC/USDT")
            .copied()
            .unwrap_or(0.0);
        assert!((qty - 10.0).abs() < 1e-2, "建仓 10 股（盯市比例）: {qty}");

        // bar2：0.0 平仓 → 减仓通道无条件放行
        feed_flat(&mut driver, "BTCUSDT", 2, 100.0);
        driver.tick().expect("平仓放行");
        assert!(
            driver
                .snapshot()
                .expect("snapshot 成功")
                .positions
                .is_empty(),
            "平仓后应空仓"
        );
    }

    /// T5b（B3）：pnl 回灌触达当日限额 → 熔断拒扩仓，但平仓（减仓分支在引擎
    /// 熔断检查之前）仍是止损出场通道
    #[test]
    fn circuit_breaker_via_pnl_backfill_blocks_expansion_allows_exit() {
        // 名义额放宽，专测熔断联动
        let mut driver = PaperDriver::new(None, paper_config(), vec!["BTCUSDT".into()])
            .expect("构造成功")
            .with_risk(RiskConfig::default(), Some(100_000.0));
        driver.connect().expect("feed_bar 模式 connect 直接 Ok");
        driver
            .start(vec![Box::new(RatioHost::new(vec![0.1, 0.5, 0.0]))])
            .expect("start 成功");

        // bar0：建仓 10 股（0.1 × 10000 / 100）
        feed_flat(&mut driver, "BTCUSDT", 0, 100.0);
        driver.tick().expect("初始建仓应成功");

        // 回灌当日亏损 −10000（= 默认 max_daily_loss）→ 引擎内部触发熔断
        driver
            .risk_handle()
            .expect("句柄存在")
            .update_daily_pnl(-10_000.0);

        // bar1：0.5 扩仓 → 熔断拒单
        feed_flat(&mut driver, "BTCUSDT", 1, 100.0);
        let err = driver.tick().expect_err("熔断后扩仓必须拒");
        assert!(err.contains("risk rejected"), "拒单错误: {err}");

        // bar2：0.0 平仓 → 减仓放行分支在引擎链之前，出场通道畅通
        feed_flat(&mut driver, "BTCUSDT", 2, 100.0);
        driver.tick().expect("熔断后平仓必须放行");
        assert!(
            driver
                .snapshot()
                .expect("snapshot 成功")
                .positions
                .is_empty(),
            "止损后应空仓"
        );
    }

    #[test]
    fn replay_ttl_uses_last_injection_time() {
        let instrument = Instrument::from_symbol(&axon_core::types::Symbol::from("BTC/USDT"));
        let instrument_id = instrument.legacy_routing_id();
        let t0 = std::time::Instant::now();
        let mut progress = HashMap::new();
        progress.insert(instrument_id.clone(), t0);
        assert!(
            stale_replay_instruments(&progress, t0 + crate::book_sampler::BOOK_TTL).is_empty(),
            "恰好在 TTL 边界内仍有效"
        );
        let expired = stale_replay_instruments(
            &progress,
            t0 + crate::book_sampler::BOOK_TTL + std::time::Duration::from_nanos(1),
        );
        assert_eq!(expired, vec![instrument_id]);
    }

    /// 簿订阅失败只告警：paper 仍能连接并处理 bar，策略只是没有簿视图。
    #[test]
    fn book_subscribe_failure_does_not_block_paper_flow() {
        let (session, handle) =
            crate::test_support::mock_session(axon_exchange::ExchangeId::Binance);
        handle.state().fail_book_subscribe = true;
        let mut driver = PaperDriver::new(Some(session), paper_config(), vec!["BTCUSDT".into()])
            .expect("构造成功");
        driver.connect().expect("簿失败不得阻断 connect");
        driver
            .start(vec![Box::new(RatioHost::new(vec![0.0]))])
            .expect("start 成功");
        feed_flat(&mut driver, "BTCUSDT", 0, 100.0);
        driver.tick().expect("bar 主流程应正常");
        assert!(driver.snapshot().expect("snapshot").positions.is_empty());
    }

    /// 回放的完整链路：JSONL → ctx.books 注入 → on_quote 回调。
    #[test]
    fn book_replay_drives_quote_callback() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct QuoteCount(Arc<AtomicUsize>);
        impl StrategyHost for QuoteCount {
            fn name(&self) -> &str {
                "quote-count"
            }
            fn on_event(&mut self, _ev: &BarClosedEvent<'_>, _ctx: &HostCtx) -> Vec<OrderIntent> {
                Vec::new()
            }
            fn on_quote(
                &mut self,
                ev: &axon_kernel::QuoteEvent<'_>,
                ctx: &HostCtx,
            ) -> Vec<OrderIntent> {
                self.0.fetch_add(1, Ordering::SeqCst);
                assert_eq!(ev.book.best_bid(), Some(99.0));
                assert!(ctx.book(ev.instrument_id).is_some());
                Vec::new()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("books.jsonl");
        let line = serde_json::json!({
            "version": 1,
            "instrument": "BTC/USDT",
            "ts_ns": START,
            "sequence": 5,
            "bids": [{"price": 99.0, "quantity": 3.0}],
            "asks": [{"price": 101.0, "quantity": 4.0}]
        });
        std::fs::write(&path, format!("{line}\n")).unwrap();

        let mut driver = PaperDriver::new(None, paper_config(), vec!["BTCUSDT".into()])
            .expect("构造")
            .with_book_replay(&path, 1)
            .expect("回放");
        let count = Arc::new(AtomicUsize::new(0));
        driver
            .start(vec![Box::new(QuoteCount(count.clone()))])
            .expect("start");
        driver.tick().expect("tick 应成功");
        assert_eq!(count.load(Ordering::SeqCst), 1, "每行记录触发一次 quote");
        // EOF 后再 tick 不产生新回调
        driver.tick().expect("EOF 后 tick 仍成功");
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    /// rows_per_tick>1 且同品种多行：每次 on_quote 必须看到与该事件同行的快照，
    /// 不能被同批最后一条覆盖。
    #[test]
    fn replay_batch_same_symbol_keeps_each_quote_view() {
        struct BidSequence(Arc<Mutex<Vec<f64>>>);
        impl StrategyHost for BidSequence {
            fn name(&self) -> &str {
                "bid-sequence"
            }
            fn on_event(&mut self, _ev: &BarClosedEvent<'_>, _ctx: &HostCtx) -> Vec<OrderIntent> {
                Vec::new()
            }
            fn on_quote(
                &mut self,
                ev: &axon_kernel::QuoteEvent<'_>,
                ctx: &HostCtx,
            ) -> Vec<OrderIntent> {
                self.0
                    .lock()
                    .unwrap()
                    .push(ev.book.best_bid().unwrap_or(f64::NAN));
                let ctx_bid = ctx.book(ev.instrument_id).and_then(|book| book.best_bid());
                assert_eq!(ctx_bid, ev.book.best_bid(), "ctx 与事件必须是同一快照");
                Vec::new()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("books-batch.jsonl");
        let lines: Vec<String> = [99.0f64, 98.0, 97.0]
            .into_iter()
            .enumerate()
            .map(|(i, bid)| {
                serde_json::json!({
                    "version": 1,
                    "instrument": "BTC/USDT",
                    "ts_ns": START + i as i64,
                    "sequence": i as u64 + 1,
                    "bids": [{"price": bid, "quantity": 1.0}],
                    "asks": [{"price": bid + 2.0, "quantity": 1.0}]
                })
                .to_string()
            })
            .collect();
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();

        let mut driver = PaperDriver::new(None, paper_config(), vec!["BTCUSDT".into()])
            .expect("构造")
            .with_book_replay(&path, 10)
            .expect("回放");
        let seen = Arc::new(Mutex::new(Vec::new()));
        driver
            .start(vec![Box::new(BidSequence(seen.clone()))])
            .expect("start");
        driver.tick().expect("tick 应成功");
        assert_eq!(*seen.lock().unwrap(), vec![99.0, 98.0, 97.0]);
    }

    /// EOF 后不再有注入：超过 TTL 的下一拍必须真正从 ctx.books 移除。
    #[test]
    fn replay_book_expires_from_ctx_after_ttl() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct QuoteProbe {
            quotes: Arc<AtomicUsize>,
            book_present: Arc<Mutex<Option<bool>>>,
            bar_books: Arc<Mutex<Vec<bool>>>,
        }
        impl StrategyHost for QuoteProbe {
            fn name(&self) -> &str {
                "quote-probe"
            }
            fn on_event(&mut self, _ev: &BarClosedEvent<'_>, ctx: &HostCtx) -> Vec<OrderIntent> {
                self.bar_books.lock().unwrap().push(!ctx.books.is_empty());
                Vec::new()
            }
            fn on_quote(
                &mut self,
                ev: &axon_kernel::QuoteEvent<'_>,
                ctx: &HostCtx,
            ) -> Vec<OrderIntent> {
                self.quotes.fetch_add(1, Ordering::SeqCst);
                *self.book_present.lock().unwrap() = Some(ctx.book(ev.instrument_id).is_some());
                Vec::new()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("books-ttl.jsonl");
        let line = serde_json::json!({
            "version": 1,
            "instrument": "BTC/USDT",
            "ts_ns": START,
            "sequence": 1,
            "bids": [{"price": 99.0, "quantity": 1.0}],
            "asks": [{"price": 101.0, "quantity": 1.0}]
        });
        std::fs::write(&path, format!("{line}\n")).unwrap();

        let mut driver = PaperDriver::new(None, paper_config(), vec!["BTCUSDT".into()])
            .expect("构造")
            .with_book_replay(&path, 1)
            .expect("回放");
        let quotes = Arc::new(AtomicUsize::new(0));
        let present = Arc::new(Mutex::new(None));
        let bar_books = Arc::new(Mutex::new(Vec::new()));
        driver
            .start(vec![Box::new(QuoteProbe {
                quotes: quotes.clone(),
                book_present: present.clone(),
                bar_books: bar_books.clone(),
            })])
            .expect("start");
        let t0 = std::time::Instant::now();
        feed_flat(&mut driver, "BTCUSDT", 0, 100.0);
        driver.tick_with_now(t0).expect("首拍注入");
        assert_eq!(quotes.load(Ordering::SeqCst), 1);
        assert_eq!(*present.lock().unwrap(), Some(true));
        assert_eq!(*bar_books.lock().unwrap(), vec![true], "首根 bar 应看到簿");

        feed_flat(&mut driver, "BTCUSDT", 1, 100.0);
        driver
            .tick_with_now(t0 + crate::book_sampler::BOOK_TTL + std::time::Duration::from_nanos(1))
            .expect("TTL 清理拍");
        assert!(
            driver.replay_last_progress.is_empty(),
            "过期后应移除进展记录"
        );
        assert_eq!(quotes.load(Ordering::SeqCst), 1, "EOF 后不得再触发 quote");
        assert_eq!(
            *bar_books.lock().unwrap(),
            vec![true, false],
            "过期后的 bar 回调不得再读到旧簿"
        );
    }
}
