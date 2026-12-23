//! 唯一主回路
//!
//! 回测 / paper / live 共用同一段循环，没有 mode 分支：差异只在装配时的
//! 数据泵与 sink 实现（设计文档 4.3）。模块名用 `kernel_loop`，因为 `loop`
//! 是 Rust 关键字。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// 进度回调签名：(已处理帧数, 总帧数)
///
/// 用 `Arc<dyn Fn>` 是因为 PyO3 侧需要把 Python callable 包装成 Send+Sync 的
/// Rust 闭包（跨线程安全），而 Kernel 本身不依赖 pyo3。
pub type ProgressCb = Arc<dyn Fn(u64, u64) + Send + Sync>;

/// 进度回调时间节流间隔：前端轮询是秒级，逐帧跨 FFI 回调纯属开销；
/// 启动帧与末帧必报，中间上报每 200ms 最多一次
const PROGRESS_CB_MIN_INTERVAL: Duration = Duration::from_millis(200);

use axon_backtest::engine::RunResult;
use axon_core::portfolio::{FillRecord, TradeRecord};
use axon_core::{
    Event, EventQueue, Instrument, MarketDataEvent, MarketDataPayload, SystemAction, SystemEvent,
    Timestamp,
};

use crate::KernelError;
use crate::core::{KernelConfig, KernelCore};
use crate::event::{close_time, interval_to_nanos};
use crate::host::{
    BookSnapshot, FillEventView, HostCtx, OrderEventView, OrderIntent, QuoteEvent, StrategyHost,
    TradeEvent,
};
use crate::journal::{Journal, JournalEntry};
use crate::lifecycle::BarLifecycle;
use crate::persist::{JOURNAL_FORMAT_VERSION, RunManifest};
use crate::pump::{BarGridBarrier, GridFrame};
use crate::quality::QualityReport;
use crate::sink::ExecutionSink;

/// 一次运行的完整结果
///
/// `run` 是账务引擎的聚合结果（PnL / 成交 / NAV / 回撤 / 持仓），字段口径与
/// `axon_worker::BacktestResult` 一致；`duration` 由内核自己的墙钟起点重算
/// （引擎 `run()` 内部的 `started.elapsed()` 只覆盖收尾瞬间）。
///
/// `Serialize` 供 golden 指纹基础设施（`axon-integration-tests::canonical`）导出；
/// 墙钟 `duration` 非确定性，`#[serde(skip)]` 不进指纹。
#[derive(Debug, Clone, serde::Serialize)]
pub struct KernelResult {
    /// 账务引擎的完整运行结果
    pub run: RunResult,
    /// 整跑墙钟耗时（内核起点 → finalize）
    ///
    /// 非确定性字段：序列化时跳过（不进 golden 指纹）。
    #[serde(skip)]
    pub duration: Duration,
    /// 已处理的网格帧数
    pub bars_processed: u64,
    /// 提交给 sink 的意图总数（不是成交数）
    pub orders_submitted: u64,
    /// 数据质量计数（全 0 = 输入干净）
    ///
    /// 历史路径 OHLC 非法直接 fail-fast（不产生报告）；实时路径的拒收 / 丢弃 /
    /// 漏判计数由装配方经 `Kernel::set_quality_report` 注入。**不进**
    /// `RunManifest`：统计字段随运行变化会破坏 manifest 的等值语义。
    pub quality: QualityReport,
}

/// 交易内核
pub struct Kernel {
    config: KernelConfig,
    queue: EventQueue,
    core: KernelCore,
    barrier: BarGridBarrier,
    hosts: Vec<Box<dyn StrategyHost>>,
    sink: Box<dyn ExecutionSink>,
    journal: Journal,
    /// journal 落盘路径（`attach_journal` 记录；run 结束时把质量侧车写到同目录）
    journal_path: Option<PathBuf>,
    lifecycle: BarLifecycle,
    manifest: RunManifest,
    /// 装配方注入的数据质量计数（live / paper 从 `KernelPump` 取；回测为默认 0）
    quality: QualityReport,
    /// 每帧逐品种 state 预注册表(key = 网格时间戳纳秒)
    ///
    /// state 不进 `MarketDataPayload`(市场数据契约),屏障攒齐后由 [`Self::dispatch`]
    /// 按 `(帧时间戳, 品种)` 回填到 `BarClosedEvent.state`。
    frame_states: BTreeMap<i64, HashMap<String, serde_json::Value>>,
    ctx: HostCtx,
    started: Instant,
    next_seq: u64,
    /// 重演进行中：`enqueue_external` / `drain_external` 由此抑制 journal 写入
    replaying: bool,
    /// 可选进度回调，每处理完一帧触发一次 `(已处理帧数, 总帧数)`
    progress_cb: Option<ProgressCb>,
    /// 本次 run 的总帧数（load_frames 时设定，用于百分比计算）
    total_frames: u64,
    /// 上次已上报的帧数，避免同帧重复触发
    last_reported_processed: u64,
    /// 上次进度上报时刻（时间节流用，见 [`Self::maybe_report_progress`]）
    last_report_at: Option<Instant>,
    /// 已派发的账务成交下标。目标调仓与 Submit 的即时成交只写
    /// `fills_detail`，不会重新进入队列；游标保证每条只通知一次。
    ledger_fill_cursor: usize,
    /// 内核显式订单号 → 品种/方向，供 Order/Fill 事件精确路由。
    order_metadata: HashMap<u64, (String, Instrument, axon_core::Side)>,
    /// IF：完整 ID → bar 时间戳 → 官方 settle。仅日终结算消费。
    future_bars: BTreeMap<String, BTreeMap<i64, f64>>,
    /// 可选取消令牌：置 true 后在本条事件处理完的边界停止，不进入 finalize。
    cancel: Option<Arc<AtomicBool>>,
}

impl Kernel {
    /// 用给定配置与执行出口创建内核
    ///
    /// 内核自己建队列与账务核心；调用方只需装配 Host 与 sink。
    pub fn new(config: KernelConfig, sink: Box<dyn ExecutionSink>) -> Self {
        let barrier = BarGridBarrier::new(config.expected_instruments.clone());
        let core = KernelCore::new(&config);
        Self {
            config,
            queue: EventQueue::new(),
            core,
            barrier,
            hosts: Vec::new(),
            sink,
            journal: Journal::new(),
            journal_path: None,
            lifecycle: BarLifecycle::new(),
            manifest: RunManifest::default(),
            quality: QualityReport::default(),
            frame_states: Default::default(),
            ctx: HostCtx::default(),
            started: Instant::now(),
            next_seq: 0,
            replaying: false,
            progress_cb: None,
            total_frames: 0,
            last_reported_processed: 0,
            last_report_at: None,
            ledger_fill_cursor: 0,
            order_metadata: HashMap::new(),
            future_bars: BTreeMap::new(),
            cancel: None,
        }
    }

    /// 注入取消令牌；`run_history` / `run` 在每处理完一个队列事件后检查，
    /// 命中即返回 [`KernelError::Cancelled`]，不执行 finalize/EOD 平仓。
    ///
    /// 同一令牌可跨多次运行复用：取消后重新跑之前需自行 `store(false)` 并重建
    /// 内核（本内核在取消后处于未 finalize 状态，不保证可继续增量运行）。
    pub fn set_cancel_token(&mut self, token: Arc<AtomicBool>) {
        self.cancel = Some(token);
    }

    #[inline]
    fn check_cancelled(&self) -> Result<(), KernelError> {
        if self
            .cancel
            .as_ref()
            .is_some_and(|token| token.load(Ordering::Relaxed))
        {
            return Err(KernelError::Cancelled {
                bars_processed: self.lifecycle.bars_processed,
            });
        }
        Ok(())
    }

    /// 注册一个策略 Host（多个 Host 按注册顺序依次决策）
    pub fn add_host(&mut self, host: Box<dyn StrategyHost>) {
        self.hosts.push(host);
    }

    /// 设置进度回调（可选）。每处理完一帧触发一次，回调参数是 `(已处理, 总量)`；
    /// `load_frames` 时先报一次 `(0, 总量)`，让调用方立即看到总帧数。
    ///
    /// 不设置则静默执行（默认 None，零开销）。重演模式也支持进度上报。
    pub fn set_progress_cb(&mut self, cb: ProgressCb) {
        self.progress_cb = Some(cb);
    }

    /// 内部辅助：每处理完一帧触发一次回调（同帧数不重复上报）
    ///
    /// 时间节流见 [`PROGRESS_CB_MIN_INTERVAL`]：末帧必报保证进度到 100%，
    /// 中间帧距上次上报不足 200ms 直接跳过。
    #[inline]
    fn maybe_report_progress(&mut self) {
        let Some(cb) = &self.progress_cb else {
            return;
        };
        if self.total_frames == 0 {
            return;
        }
        let processed = self.lifecycle.bars_processed;
        if processed > self.last_reported_processed {
            // 末帧必报；中间帧按时间节流
            if processed < self.total_frames {
                let now = Instant::now();
                match self.last_report_at {
                    Some(last) if now.duration_since(last) < PROGRESS_CB_MIN_INTERVAL => return,
                    _ => self.last_report_at = Some(now),
                }
            }
            self.last_reported_processed = processed;
            cb(processed, self.total_frames);
        }
    }

    /// 构造本内核时固化的配置（只读）
    ///
    /// 内核配置在 [`Self::new`] 时就固定，之后的装配（网格帧的品种类型、资金费表、
    /// 预算）都必须与它一致。`axon-worker` 的 shadow 双跑需要读
    /// [`KernelConfig::instrument_mode`] 才能把同一份网格展平成帧，因此提供本访问器。
    pub fn config(&self) -> &KernelConfig {
        &self.config
    }

    /// 设置本次运行的重演凭证
    pub fn set_manifest(&mut self, manifest: RunManifest) {
        self.manifest = manifest;
    }

    /// 当前重演凭证
    pub fn manifest(&self) -> &RunManifest {
        &self.manifest
    }

    /// 事件日志
    pub fn journal(&self) -> &Journal {
        &self.journal
    }

    /// 把 journal 落盘到 `path`（截断并写入首行 manifest）
    ///
    /// 必须在 [`Self::set_manifest`] 之后调用：首行记的是调用时刻的 manifest，
    /// 之后再改 manifest 会让文件头与内核指纹不一致，重演必然被拒绝。
    pub fn attach_journal(&mut self, path: &Path) -> Result<(), KernelError> {
        // 格式版本以本次实际写出的为准，同步回内存 manifest：
        // 否则调用方传入旧版本时，文件头（v1）与内核指纹（v0）不一致，
        // 重演会因逐字段比对失败被误拒
        self.manifest.journal_format = JOURNAL_FORMAT_VERSION;
        self.journal = Journal::create(path, &self.manifest)?;
        self.journal_path = Some(path.to_path_buf());
        Ok(())
    }

    /// 注入数据质量计数（live / paper 装配方从 `KernelPump` 取绝对值推入）
    ///
    /// 计数是累计值而非增量：每次调用**替换**当前报告，因此重复推同一份报告
    /// 是幂等的。报告随 [`KernelResult::quality`] 上浮，并在 run 结束时写成
    /// journal 同目录的 `<stem>.quality.json` 侧车。
    pub fn set_quality_report(&mut self, report: QualityReport) {
        self.quality = report;
    }

    /// 当前数据质量计数（只读观测口）
    pub fn quality(&self) -> &QualityReport {
        &self.quality
    }

    /// 停机收口：把当前质量计数落盘（或至少落日志）
    ///
    /// 与 `finalize` 的侧车命名一致：有 journal 路径时写
    /// `<stem>.quality.json`（`QualityReport::write_sidecar`）；resume 路径刻意
    /// 不 attach journal（避免截断既有文件），此时没有落盘路径可依，退化为
    /// `info` 日志输出最终三计数——不发明新路径约定，但保证计数不随进程消失。
    ///
    /// 侧车是旁路观测，写失败只告警，不影响调用方的停机流程。
    pub fn flush_quality_sidecar(&mut self) {
        if let Some(path) = &self.journal_path {
            match self.quality.write_sidecar(path) {
                Ok(sidecar) => {
                    tracing::debug!(path = %sidecar.display(), "kernel: quality 侧车已写出")
                }
                Err(e) => tracing::warn!(error = %e, "kernel: quality 侧车写出失败"),
            }
        } else {
            tracing::info!(
                ohlc_rejected = self.quality.ohlc_rejected,
                invalid_qty_dropped = self.quality.invalid_qty_dropped,
                duplicates_missed = self.quality.duplicates_missed,
                "kernel: 无 journal 路径，数据质量计数仅落日志"
            );
        }
    }

    /// 记录一条**外部输入**（含当帧逐 bar state）并压入主队列
    ///
    /// 这是 journal 的唯一写入入口。只有内核**收到**的输入才走这里：
    /// 行情（`BarClosed` / tick）与 live 的交易所回报。sink 派生出来的
    /// 订单 / 成交事件一律用 `queue.push` 直接入队，**不要**经过本方法——
    /// 它们重演时会被同一段逻辑再派生一次，落盘就会让重演重复计数。
    ///
    /// `state` 是 `BarClosed` 在当帧的逐 bar state（无状态传 `None`）。它是
    /// 编排层注入的策略输入、不在 `MarketDataPayload` 里，因此必须随事件一起
    /// 落盘：否则依赖 state 决策的策略重演时只能拿到 `Value::Null`，结果静默改变。
    pub fn enqueue_external(
        &mut self,
        ev: Event,
        state: Option<serde_json::Value>,
    ) -> Result<(), KernelError> {
        // 重演期间输入本来就来自 journal，不能写回去：否则同一条输入在文件与
        // 内存里翻倍，崩溃恢复接管的续写 journal 会记重复条目
        if !self.replaying {
            self.journal.append(&ev, state)?;
        }
        self.queue.push(ev);
        Ok(())
    }

    /// 入队但不写 journal。仅用于本地文件回放等"可随时重建、不属于崩溃恢复
    /// 输入"的事件；真实交易所/历史 bar 输入仍必须走 [`Self::enqueue_external`]。
    #[doc(hidden)]
    pub fn enqueue_in_memory(&mut self, ev: Event) {
        self.queue.push(ev);
    }

    /// 把历史帧展开成收市 `BarClosed` 事件压入队列
    ///
    /// 事件时间戳 = 帧时间戳 + 周期（**收市时刻**，防前视）；生命周期再把引擎
    /// 时钟回退到 `ev.ts - interval`（即网格时间戳），与
    /// `BacktestRunner::set_clock(grid_ts)` 逐字对齐，`final_time_ns` 等时间戳
    /// 字段的 parity 依赖这条。
    ///
    /// 屏障期望集合为空时用本批帧的品种并集补齐。
    pub fn load_frames(&mut self, frames: Vec<GridFrame>) -> Result<(), KernelError> {
        // 记录总量供进度百分比计算；每 run 开头重置上报游标与节流时刻
        self.total_frames = frames.len() as u64;
        self.last_reported_processed = 0;
        // 启动即报 (0, total)：慢决策场景下第一帧可能要数秒，
        // 调用方不应等到第一帧结束才能看到总帧数
        if let Some(cb) = &self.progress_cb {
            self.last_report_at = Some(Instant::now());
            cb(0, self.total_frames);
        }

        let interval_ns = interval_to_nanos(&self.config.interval)
            .ok_or_else(|| KernelError::Pump(format!("非法 interval: {}", self.config.interval)))?;
        if let Some(first) = frames.first() {
            // 与引擎构造时的 first_ts 对齐（空跑时 final_time 才有意义）
            self.core.set_clock(first.ts);
        }
        let instruments: HashSet<_> = frames
            .iter()
            .flat_map(|frame| frame.bars.iter().map(|(id, _, _)| id.clone()))
            .collect();
        self.barrier.set_expected_if_empty(instruments);

        for frame in frames {
            // 每帧的期望品种集合在灌数据时就精确已知:缺口(None)的品种
            // 本帧不出现,但这一帧仍然要触发一次生命周期(价格前向填充)。
            let frame_instruments = frame.bars.iter().map(|(id, _, _)| id.clone()).collect();
            self.barrier.register_frame(frame.ts, frame_instruments);
            // state 是编排层注入的策略输入,不进 MarketDataPayload(市场数据契约)。
            // 预注册到本表,屏障攒齐后按 (帧时间戳, 品种) 回填到 BarClosedEvent;
            // 同时随事件一起落 journal,重演才能复现同一份输入。
            let states = frame.states;
            if !states.is_empty() {
                self.frame_states.insert(frame.ts.nanos, states.clone());
            }

            let close_ts = Timestamp::from_nanos(frame.ts.nanos + interval_ns);
            for (instrument_id, instrument, bar) in frame.bars {
                // 逐 bar state 跟着事件落盘:空 map 里查不到 / 显式 null 都当作无 state
                let state = states
                    .get(&instrument_id)
                    .filter(|value| !value.is_null())
                    .cloned();
                let event = Event::MarketData(MarketDataEvent::with_instrument_id(
                    self.next_seq,
                    close_ts,
                    instrument_id,
                    instrument.clone(),
                    MarketDataPayload::BarClosed {
                        instrument,
                        interval: self.config.interval.clone(),
                        bar,
                    },
                ));
                self.next_seq += 1;
                self.enqueue_external(event, state)?;
            }
        }
        Ok(())
    }

    /// 跑完整队列
    ///
    /// `Paused` 模式下队列 `next()` 直接返回 `None`，本次调用立即返回且不消费
    /// 任何事件；`StepOnce` 模式下每轮只前进一个事件（天然的单步调试钩子）。
    pub fn run(&mut self) -> Result<KernelResult, KernelError> {
        self.drain_queue()?;
        Ok(self.finalize())
    }

    /// 排空主队列（`run` 的循环体，重演逐条驱动共用）
    fn drain_queue(&mut self) -> Result<(), KernelError> {
        while let Some(ev) = self.queue.next() {
            self.check_cancelled()?;
            self.dispatch(ev)?;
            self.notify_ledger_fills()?;
            self.drain_external()?;
            // dispatch 内部 lifecycle.on_bar_closed 会递增 bars_processed，
            // 每帧触发一次进度回调（同帧数 fast path 直接跳过）
            self.maybe_report_progress();
            // 进度回调里置 token 时也必须在 finalize 之前停下。
            self.check_cancelled()?;
        }
        // 取消后不补报 100%（本次运行未完成）；正常跑完才补终点进度。
        self.check_cancelled()?;
        // drain_queue 跑完必定是 100%，最后补一枪确保回调拿到终点值（已报过则跳过）
        self.maybe_report_progress();
        Ok(())
    }

    /// 注入 IF 官方 settle 序列；必须在 `run_history` 前设置。
    pub fn set_future_bars(&mut self, bars: BTreeMap<String, BTreeMap<i64, f64>>) {
        self.future_bars = bars;
    }

    /// 期货账户、逐日结算与强平/交割报告。
    pub fn future_report(&self) -> Option<axon_backtest::future::FutureReport> {
        self.core.future_report()
    }

    /// 历史回测入口：灌帧 + 跑完 + 收尾
    pub fn run_history(&mut self, frames: Vec<GridFrame>) -> Result<KernelResult, KernelError> {
        if self.config.future_account_config.is_some() {
            if self.config.instruments_by_id.is_empty() {
                return Err(KernelError::Pump(
                    "IF 回测缺少逐 ID Future 合约规格".to_string(),
                ));
            }
            for (id, instrument) in self.config.instruments_by_id.all() {
                if !matches!(instrument, Instrument::Future(_)) {
                    return Err(KernelError::Pump(format!(
                        "IF 独立账本不能与非 Future 合约 {id} 混跑"
                    )));
                }
            }
        }
        self.load_frames(frames)?;
        self.run()
    }

    /// 从 journal 重演：校验 manifest 后把外部输入重新入队并跑完
    ///
    /// 语义边界（设计文档 4.7）：
    /// - journal 只含外部输入，派生事件在重演时由同一段逻辑重新产生；
    /// - manifest 与 `self.manifest` **逐字段相等**才允许重演，任一字段不同直接
    ///   报错，不做"尽力恢复"（配置 / 数据 / 种子变了，重演结果本就不可信）；
    /// - 每条事件自带当帧逐 bar state，重演按 `(帧时间戳, 品种)` 重建
    ///   `frame_states`，带 state 决策的策略也能逐字复现；
    /// - 缺 `state` 键的旧格式 journal 由 [`Journal::open`] 直接报错，这里不做
    ///   二次兜底；
    /// - 重演期间 `replaying` 标志抑制 journal 写入（输入本来就是从 journal 读出
    ///   的，不能写回去）；调用方应使用**未跑过任何输入的内核**。
    pub fn replay_from(&mut self, path: &Path) -> Result<KernelResult, KernelError> {
        let (manifest, entries) = Journal::open(path)?;
        self.ensure_manifest_match(&manifest)?;
        self.restore_frame_metadata(&entries)?;
        self.replay_entries(entries)?;
        Ok(self.finalize())
    }

    /// 崩溃恢复：读回 journal（容忍尾半行）→ 重放到断点 → 接管续写
    ///
    /// 与 [`Self::replay_from`] 的差异：
    /// - 用 [`Journal::resume`] 读回：崩溃时没收尾的尾半行被截掉，那条输入不重演
    ///   （它是否已被交易所处理由上层三路对账兜底，这里不猜）；
    /// - 恢复出的 journal **接管续写**：重演完成后内核照常收新输入，继续追加到
    ///   同一文件，内存计数从已恢复条数连续增长；
    /// - **不做 finalize**：恢复要停在「可继续跑」的状态，收尾由调用方续跑后统一做。
    ///
    /// 返回后调用方（live driver）的职责：对 sink 做三路对账（positions / fills /
    /// cash 快照 vs 交易所），对账干净、恢复护栏通过后才允许继续下单——重演只是
    /// 「把 journal 记过的输入再喂一遍」，交易所侧在崩溃窗口内可能已发生 journal
    /// 之外的状态变化。
    pub fn resume_replay(&mut self, path: &Path) -> Result<(), KernelError> {
        let (manifest, entries, journal) = Journal::resume(path)?;
        self.ensure_manifest_match(&manifest)?;
        self.journal = journal;
        self.restore_frame_metadata(&entries)?;
        self.replay_entries(entries)
    }

    /// manifest 逐字段比对，任一字段不同直接拒绝
    fn ensure_manifest_match(&self, manifest: &RunManifest) -> Result<(), KernelError> {
        if *manifest != self.manifest {
            return Err(KernelError::Journal(format!(
                "manifest 不一致，拒绝重演: journal={manifest:?} kernel={:?}",
                self.manifest
            )));
        }
        Ok(())
    }

    /// 逐条重演 journal 条目（`replay_from` / `resume_replay` 共用的内层）
    ///
    /// 每条处理完立即排空一次队列再进下一条（`dispatch` 又会在每个事件后跑
    /// [`Self::drain_external`]），与首跑 live 的「到达即驱动」节奏一致。分类：
    /// - 行情条目：走 [`Self::enqueue_external`]，屏障攒帧 / state 回填照常发生，
    ///   `replaying` 标志保证不再写 journal；
    /// - live 回报条目（`state` 槽非空）：`event` 是落盘占位 Heartbeat，不使用；
    ///   把记录的回报状态经 `sink.replay_external` 注回 sink 重建 OMS 状态；
    /// - 非行情且无 `state` 槽：格式不可信，直接拒绝——正常 journal 只有前两种行。
    ///
    /// 重演中途出错不复位 `replaying`：实例已半新半旧，只能整体放弃。
    fn replay_entries(&mut self, entries: Vec<JournalEntry>) -> Result<(), KernelError> {
        self.replaying = true;
        for JournalEntry { event, state } in entries {
            if matches!(event, Event::MarketData(_)) {
                self.enqueue_external(event, state)?;
            } else if let Some(state) = state {
                let out = self.sink.replay_external(&state)?;
                self.queue.push_batch(out);
            } else {
                return Err(KernelError::Journal(
                    "journal 含非行情条目且缺回报 state，格式不可信，拒绝重演".to_string(),
                ));
            }
            self.drain_queue()?;
        }
        self.replaying = false;
        Ok(())
    }

    /// 从 journal 重建网格屏障期望与逐 bar state
    ///
    /// 两者都是编排元数据（不在 `MarketDataPayload` 里）：屏障期望不落 journal，
    /// 重演若拿不到它，多品种回测会退化成"每个品种各自触发一次生命周期"，与首次
    /// 运行不同；逐 bar state 随每条事件落盘，重演时按同一口径回填到
    /// `frame_states`，`dispatch` 才能把同一份 state 交给 Host。
    ///
    /// 时间口径与 `dispatch` 一致：收市时刻 − 周期 = 网格时间戳。
    fn restore_frame_metadata(&mut self, entries: &[JournalEntry]) -> Result<(), KernelError> {
        let interval = self.config.interval.clone();
        let interval_ns = interval_to_nanos(&interval)
            .ok_or_else(|| KernelError::Pump(format!("非法 interval: {interval}")))?;
        let mut per_frame: BTreeMap<i64, HashSet<String>> = BTreeMap::new();
        for entry in entries {
            if let Event::MarketData(md) = &entry.event
                && let MarketDataPayload::BarClosed {
                    instrument, bar, ..
                } = &md.payload
            {
                let instrument_id = md
                    .instrument_id
                    .clone()
                    .unwrap_or_else(|| instrument.legacy_routing_id());
                let close_ts = close_time(bar.timestamp, &interval).unwrap_or(bar.timestamp);
                let grid_ts = close_ts
                    .nanos
                    .checked_sub(interval_ns)
                    .unwrap_or(bar.timestamp.nanos);
                per_frame
                    .entry(grid_ts)
                    .or_default()
                    .insert(instrument_id.clone());
                if let Some(state) = &entry.state {
                    self.frame_states
                        .entry(grid_ts)
                        .or_default()
                        .insert(instrument_id, state.clone());
                }
            }
        }
        let instruments: HashSet<String> = per_frame.values().flatten().cloned().collect();
        self.barrier.set_expected_if_empty(instruments);
        for (ts, frame_instruments) in per_frame {
            self.barrier
                .register_frame(Timestamp::from_nanos(ts), frame_instruments);
        }
        Ok(())
    }

    /// 单步：处理一个事件后返回
    ///
    /// 内部用 `EventQueue::step()`，出队一个事件后队列自动转 `Paused`。
    /// 返回是否消费了事件：崩溃恢复编排用 `while step()? {}` 驱动到队列耗尽
    /// （`run()` / `result()` 会做 EOD 强平，bar 间不能调）。
    pub fn step(&mut self) -> Result<bool, KernelError> {
        if let Some(ev) = self.queue.step() {
            self.dispatch(ev)?;
            self.notify_ledger_fills()?;
            self.drain_external()?;
            return Ok(true);
        }
        Ok(false)
    }

    /// 读取执行出口（崩溃恢复对账用）
    ///
    /// 借用具体 sink 做本地快照（如 `LiveSink` 的 OMS 状态），主回路不转移
    /// 所有权——journal 已由内核持有，sink 的生命周期归内核。
    pub fn sink(&self) -> &dyn ExecutionSink {
        self.sink.as_ref()
    }

    /// 可变借用执行出口（恢复编排用）
    ///
    /// 恢复护栏通过后要把重演期的假网关换成真实网关，可变 downcast 需要经由
    /// trait object，规则与 [`Self::sink`] 一致：不转移所有权。
    pub fn sink_mut(&mut self) -> &mut dyn ExecutionSink {
        self.sink.as_mut()
    }

    /// 主动拉取一次 sink 外部回报并回流主队列
    ///
    /// [`Self::step`] 只在队列有事件时才排空回报——live 驱动循环的节奏是
    /// 「注入行情 → `while step` → 交易所回报陆续到达」，队列耗尽后到达的
    /// 回报不会自己被 poll。调度间隔（bar 间等待）由调用方控制，这里只
    /// 负责「拉一次 + 落 journal + 回流」，与 `drain_external` 同一套语义。
    pub fn poll_external(&mut self) -> Result<(), KernelError> {
        self.drain_external()
    }

    /// 收尾快照（幂等）
    ///
    /// 会执行与 `run()` 相同的 finalize（残余事件消费 + EOD 强平 + 结果构造），
    /// 因此只应在队列耗尽后调用。
    pub fn result(&mut self) -> KernelResult {
        self.finalize()
    }

    /// 运行中账务快照：当前权益（NAV，只读不推进账务）
    ///
    /// paper 循环的外部观察口：按 tick 轮询 NAV 而不必等 `result()` 收尾。
    pub fn equity_snapshot(&self) -> f64 {
        self.core.equity()
    }

    /// 运行中账务快照：非零持仓，键为完整 `instrument_id`。
    pub fn positions_snapshot(&self) -> BTreeMap<String, f64> {
        self.core.positions().into_iter().collect()
    }

    /// 运行中成交明细累计条数（增量读取的游标锚点）
    pub fn fills_len(&self) -> usize {
        self.core.fills_len()
    }

    /// 运行中自游标起的成交明细（append-only、不消费；paper 循环推成交落库用）
    pub fn fills_since(&self, cursor: usize) -> &[FillRecord] {
        self.core.fills_since(cursor)
    }

    /// 运行中已配对交易累计条数（增量读取的游标锚点）
    pub fn trades_len(&self) -> usize {
        self.core.trades_len()
    }

    /// 运行中自游标起的已配对交易（append-only、不消费；paper 循环推配对盈亏落库用）
    pub fn trades_since(&self, cursor: usize) -> &[TradeRecord] {
        self.core.trades_since(cursor)
    }

    /// 队列耗尽后的收尾
    ///
    /// `BacktestEngine::step()` 从不置 `finished`，EOD 强平与 `RunResult`
    /// 构造都在 `run()` 内（设计文档 4.6），所以这里必须显式调一次。
    fn finalize(&mut self) -> KernelResult {
        // EOD 强平可能直接写账务成交。finalize 会推进引擎状态，但这些收尾
        // 成交不属于策略可交易时点：只前进游标，不补发 on_fill 副作用。
        self.ledger_fill_cursor = self.core.fills_len();
        let run = self.core.run();
        self.ledger_fill_cursor = self.core.fills_len();
        // run 结束把数据质量计数写到 journal 旁的 `<stem>.quality.json` 侧车。
        // 质量报告是旁路观测，落盘失败只告警，不影响账务结果的返回。
        if let Some(path) = &self.journal_path {
            match self.quality.write_sidecar(path) {
                Ok(sidecar) => {
                    tracing::debug!(path = %sidecar.display(), "kernel: quality 侧车已写出")
                }
                Err(e) => tracing::warn!(error = %e, "kernel: quality 侧车写出失败"),
            }
        }
        KernelResult {
            run,
            quality: self.quality.clone(),
            duration: self.started.elapsed(),
            bars_processed: self.lifecycle.bars_processed,
            orders_submitted: self.lifecycle.orders_submitted(),
        }
    }

    /// 排空 sink 的外部回报队列并回流主队列
    ///
    /// live 档 sink（`records_external_responses()`）走两段式：`poll_staged`
    /// 只拉取不应用 → 回报状态逐条落盘（sink trait 约定：每条回报对应一条
    /// 状态，含被丢弃的）→ `apply_staged` 再应用。**落盘必须插在应用之前**：
    /// 回报是外部输入，先应用后落盘的话，中间崩溃的重演会永久丢掉那批回报；
    /// 先落盘最多多重演一次丢弃判定，幂等。journal 行的 event 槽是占位
    /// Heartbeat——一条回报可能产出 0 个内核事件（非法迁移 / 去重），行粒度
    /// 跟回报走而不是跟事件走；重演由 `replay_entries` 调 `sink.replay_external`
    /// 注回。落盘失败向上抛。
    fn drain_external(&mut self) -> Result<(), KernelError> {
        if self.sink.records_external_responses() && !self.replaying {
            self.sink.poll_staged()?;
            let placeholder = Event::System(SystemEvent::new(
                0,
                Timestamp::from_nanos(0),
                SystemAction::Heartbeat,
            ));
            for state in self.sink.take_update_states() {
                self.journal.append(&placeholder, Some(state))?;
            }
            let out = self.sink.apply_staged()?;
            self.queue.push_batch(out);
        } else {
            // 重演 / 非记录 sink：拉取即应用（无 journal 参与）
            let out = self.sink.poll()?;
            self.queue.push_batch(out);
        }
        Ok(())
    }

    /// 注入/更新某品种的完整盘口快照（worker 从 `axon-book` 取样后调用）。
    ///
    /// 与 dispatch 中"不再把 depth 增量当全量"的策略一致：只有完整簿才能
    /// 更新 `ctx.books`。`ts_ns` 为源簿事件时间；调用方负责过期清理。
    pub fn set_book_snapshot(&mut self, instrument: Instrument, snapshot: BookSnapshot) {
        self.set_book_snapshot_for_id(instrument.legacy_routing_id(), instrument, snapshot);
    }

    /// 查询内核已注册的 ID→合约规格。
    pub fn instrument_spec_for_id(&self, instrument_id: &str) -> Option<&Instrument> {
        self.core.instrument_spec(instrument_id)
    }

    /// 按统一 ID 注入完整盘口；规格仅保存到 KernelCore。
    pub fn set_book_snapshot_for_id(
        &mut self,
        instrument_id: impl Into<String>,
        instrument: Instrument,
        snapshot: BookSnapshot,
    ) {
        let instrument_id = instrument_id.into();
        self.core
            .register_instrument_spec(&instrument_id, instrument);
        self.ctx.books.insert(instrument_id, snapshot);
    }

    /// 移除过期盘口（旧 Rust 规格入口）。
    pub fn remove_book(&mut self, instrument: &Instrument) {
        self.remove_book_for_id(&instrument.legacy_routing_id());
    }

    /// 按统一 ID 移除过期盘口。
    pub fn remove_book_for_id(&mut self, instrument_id: &str) {
        self.ctx.books.remove(instrument_id);
    }

    /// 基准/测试用：直接驱动单个事件的 dispatch，不经过队列、不写 journal、
    /// 不做 finalize。生产代码不应调用。
    #[doc(hidden)]
    pub fn dispatch_for_bench(&mut self, ev: Event) -> Result<(), KernelError> {
        self.dispatch(ev)
    }

    /// 分发单个事件
    ///
    /// **journal 不在这里写**：本方法处理的多是 sink 派生出来的事件（订单 / 成交 /
    /// 资金费），它们重演时会被 `sink` + 引擎重新派生；若也落盘，重演会把同一笔
    /// 成交计两次。外部输入统一由 [`Self::enqueue_external`] 落盘。
    ///
    /// 顺序固定（设计文档 4.3）：
    /// 1. 行情先给 sink（live 更新盘口），产出事件回流队列（普通 push，不记 journal）；
    /// 2. `BarClosed` 进网格屏障，帧齐才走 per-bar 编排；Tick/Depth 在 sink 之后
    ///    触发对应 host 回调（仅非重演期、且品种可可靠归因）；
    /// 3. 订单 / 成交 / 标记 / 资金费转交账务本体（push + step 排空），Order/Fill
    ///    入账后触发 host 回调（重演期不触发，避免恢复时产生策略副作用）；
    /// 4. 系统事件只记录，不决策。
    fn dispatch(&mut self, ev: Event) -> Result<(), KernelError> {
        if let Event::MarketData(md) = &ev {
            let out = self.sink.on_market(&ev)?;
            self.queue.push_batch(out);

            if let MarketDataPayload::BarClosed {
                instrument,
                interval,
                bar,
            } = &md.payload
            {
                // 事件 ts 是收市时刻；生命周期需要的网格时间戳 = 收市时刻 − 周期
                let ts = close_time(bar.timestamp, interval).unwrap_or(bar.timestamp);
                let frame_ts = interval_to_nanos(interval)
                    .and_then(|nanos| ts.nanos.checked_sub(nanos))
                    .map(Timestamp::from_nanos)
                    .unwrap_or(bar.timestamp);
                // 屏障按网格时间戳(bar 起始时间)分组,与 `BacktestRunner`
                // 的 `set_clock(grid_ts)` 对齐
                let instrument_id = md
                    .instrument_id
                    .as_deref()
                    .unwrap_or(&instrument.legacy_routing_id())
                    .to_string();
                if let Some(mut frame) =
                    self.barrier
                        .admit(&instrument_id, instrument.clone(), *bar, frame_ts)?
                {
                    // 屏障只攒 bar;本帧 state 在这里按帧时间戳回填(查不到保持空表,
                    // 下游统一按 `Value::Null` 处理)。用 remove 而不是 get:每帧只
                    // 消费一次,顺便释放本轮不再需要的 state。
                    if let Some(states) = self.frame_states.remove(&frame.ts.nanos) {
                        frame.states = states;
                    }
                    if self.core.has_future_accounting() {
                        // 必须在策略目标与订单守门之前写入真实 bar 时间：
                        // 日线网格时钟早一天，会错误放行最后交易日开仓并混淆今昨仓。
                        for (id, _, bar) in &frame.bars {
                            self.core.set_future_bar_timestamp(id, bar.timestamp.nanos);
                            let trade_date =
                                axon_backtest::future::trade_date_from_ns(bar.timestamp.nanos);
                            self.core
                                .cancel_future_orders_on_last_trade_day(id, &trade_date);
                        }
                    }
                    let positions_override = self.sink.strategy_positions();
                    let prices_override = self.sink.strategy_last_prices();
                    let out = self.lifecycle.on_bar_closed(
                        &frame,
                        &self.config,
                        &mut self.core,
                        &mut self.ctx,
                        &mut self.hosts,
                        self.sink.as_mut(),
                        positions_override.as_ref(),
                        prices_override.as_ref(),
                    )?;
                    if self.core.has_future_accounting() {
                        // 引擎时钟使用网格起始时间，而 Python 原始 bar 时间戳是
                        // 日线收盘时间；按 frame.ts 对应的原始 bar 索引取值。
                        // 首轮 per_symbol 单合约直接取该品种当前帧的 settle。
                        let mut settlements: Vec<(String, f64, String, i64)> = Vec::new();
                        for (id, _, bar) in &frame.bars {
                            // 缺 settle 必须终止，不能 filter_map 后把该账户静默跳过。
                            let settle = self
                                .future_bars
                                .get(id)
                                .and_then(|table| table.get(&bar.timestamp.nanos))
                                .ok_or_else(|| {
                                    KernelError::Pump(format!(
                                        "{id} 缺少 {} 官方 settle，禁止按 close 结算",
                                        bar.timestamp.nanos
                                    ))
                                })?;
                            settlements.push((
                                id.clone(),
                                *settle,
                                axon_backtest::future::trade_date_from_ns(bar.timestamp.nanos),
                                bar.timestamp.nanos,
                            ));
                        }
                        // 默认值仅供旧的单合约直接调用；实际交易日和时间已在
                        // 每条 settlement 中按该 ID 的原始 bar 提供。
                        let trade_date = String::new();
                        let timestamp_ns = frame.ts.nanos;
                        self.core
                            .process_future_day_end(&trade_date, timestamp_ns, &settlements)
                            .map_err(|error| {
                                KernelError::Pump(format!(
                                    "IF 日终结算失败 @ {}: {error}",
                                    frame.ts.nanos
                                ))
                            })?;
                    }
                    self.remember_submitted_orders(&out);
                    self.queue.push_batch(out);
                }
                return Ok(());
            }

            // Tick / Depth：实时策略回调。重演期跳过——这些事件的派生策略意图
            // 未写入 journal，重演无法保证与首跑一致，触发回调反而会在恢复时
            // 产生新的下单副作用。
            if self.replaying {
                return Ok(());
            }
            let Some(instrument) = md.instrument.as_ref() else {
                // 旧 journal / 手工构造的事件没有品种归属：不猜测，维持仅 sink
                // 可见的旧行为（paper 的 active 品种归因仍在 sink 内生效）。
                tracing::debug!(
                    timestamp = md.timestamp.nanos,
                    "kernel: 行情事件缺少 instrument，跳过策略回调"
                );
                return Ok(());
            };
            // 账户视图必须在回调前刷新：paper 的 Submit 可能在 core 内即时
            // 成交且不产生入队 Fill，若沿用上一事件的 positions/equity，
            // 策略决策与风控会基于陈旧仓位。每事件克隆 map 的成本在 µs 级
            // 路径上可接受；后续如需优化应引入账户版本号而非牺牲正确性。
            self.refresh_ctx(md.timestamp.nanos);
            let event_instrument_id = md
                .instrument_id
                .clone()
                .unwrap_or_else(|| instrument.legacy_routing_id());
            match &md.payload {
                MarketDataPayload::Tick(tick) => {
                    let view = TradeEvent {
                        instrument,
                        instrument_id: &event_instrument_id,
                        ts: md.timestamp.nanos,
                        price: tick.price.as_f64(),
                        quantity: tick.quantity.as_f64(),
                        is_buy: tick.side == axon_core::Side::Buy,
                    };
                    let mut intents = Vec::new();
                    for host in &mut self.hosts {
                        intents.extend(host.on_trade(&view, &self.ctx));
                    }
                    self.submit_callback_intents(intents)?;
                }
                MarketDataPayload::OrderBookSnapshot(_) => {
                    // 注意：交易所 depthUpdate 是增量，不能把事件里的档位数组
                    // 当完整簿覆盖 ctx.books。完整快照由 worker 从 axon-book
                    // 维护后经 `set_book_snapshot` 注入。这里仅在已有有效快照
                    // 时发 quote 回调；否则只维持 sink 的旧报价行为。
                    let Some(snapshot) = self.ctx.books.get(&event_instrument_id).cloned() else {
                        return Ok(());
                    };
                    let view = QuoteEvent {
                        instrument,
                        instrument_id: &event_instrument_id,
                        ts: md.timestamp.nanos,
                        book: &snapshot,
                    };
                    let mut intents = Vec::new();
                    for host in &mut self.hosts {
                        intents.extend(host.on_quote(&view, &self.ctx));
                    }
                    self.submit_callback_intents(intents)?;
                }
                _ => {}
            }
            return Ok(());
        }

        if let Event::Order(order_ev) = &ev {
            // Submitted 自带完整订单，是最可靠的归因来源；其他状态只查索引。
            if let axon_core::OrderAction::Submitted(order) = &order_ev.action {
                self.order_metadata.insert(
                    order_ev.order_id,
                    (
                        order.instrument_id.clone(),
                        order.instrument.clone(),
                        order.side,
                    ),
                );
            }
            // push_event 会 move 整个事件：先克隆回调所需数据。订单事件频率低，
            // 克隆一次 OrderAction 的成本可接受。
            let order_metadata = self.resolve_order_metadata(order_ev.order_id);
            let view = OrderEventView {
                order_id: order_ev.order_id,
                ts: order_ev.timestamp.nanos,
                action: order_ev.action.clone(),
                instrument_id: order_metadata.as_ref().map(|(id, _, _)| id.clone()),
                instrument: order_metadata.map(|(_, instrument, _)| instrument),
            };
            self.core.push_event(ev);
            self.core.drain();
            if !self.replaying {
                self.refresh_ctx(view.ts);
                let mut intents = Vec::new();
                for host in &mut self.hosts {
                    intents.extend(host.on_order(&view, &self.ctx));
                }
                self.submit_callback_intents(intents)?;
            }
            return Ok(());
        }

        if let Event::Fill(fill_ev) = &ev {
            let own_metadata = [fill_ev.trade.buyer_order_id, fill_ev.trade.seller_order_id]
                .into_iter()
                .filter(|id| *id != 0)
                .find_map(|id| self.resolve_order_metadata(id));
            // 同上：先拷贝标量视图，再 move 事件入账。
            let view = FillEventView {
                ts: fill_ev.timestamp.nanos,
                price: fill_ev.trade.price.as_f64(),
                quantity: fill_ev.trade.quantity.as_f64(),
                buyer_order_id: fill_ev.trade.buyer_order_id,
                seller_order_id: fill_ev.trade.seller_order_id,
                instrument_id: own_metadata.as_ref().map(|(id, _, _)| id.clone()),
                instrument: own_metadata
                    .as_ref()
                    .map(|(_, instrument, _)| instrument.clone()),
                fill_id: None,
                side: own_metadata.map(|(_, _, side)| side),
                taker_order_id: None,
                maker_order_id: None,
            };
            self.core.push_event(ev);
            self.core.drain();
            if !self.replaying {
                self.refresh_ctx(view.ts);
                let mut intents = Vec::new();
                for host in &mut self.hosts {
                    intents.extend(host.on_fill(&view, &self.ctx));
                }
                self.submit_callback_intents(intents)?;
            }
            return Ok(());
        }

        if matches!(ev, Event::Mark(_) | Event::Funding(_)) {
            self.core.push_event(ev);
            self.core.drain();
        }
        // Event::System / 未来新增变体：记录不决策
        Ok(())
    }

    /// 用账务核心的最新账户视图刷新 ctx（bar / Order / Fill / 行情回调前）
    ///
    /// 持仓优先采用 sink 覆盖：live 的成交进入 OMS 而非 core，只有 OMS 净仓
    /// 才能正确区分减仓与开仓；equity/last_price 仍取 core（影子账/盯市）。
    /// 记录 sink 新产出的 Submitted 事件，供后续订单/成交状态归因。
    fn remember_submitted_orders(&mut self, events: &[Event]) {
        for event in events {
            if let Event::Order(axon_core::OrderEvent {
                order_id,
                action: axon_core::OrderAction::Submitted(order),
                ..
            }) = event
            {
                self.order_metadata.insert(
                    *order_id,
                    (
                        order.instrument_id.clone(),
                        order.instrument.clone(),
                        order.side,
                    ),
                );
            }
        }
    }

    /// 查询内核订单的品种与方向；先查本内核见过的 Submitted，再问 sink。
    fn resolve_order_metadata(
        &self,
        order_id: u64,
    ) -> Option<(String, Instrument, axon_core::Side)> {
        self.order_metadata
            .get(&order_id)
            .cloned()
            .or_else(|| self.sink.order_metadata(order_id))
    }

    /// 把 `fills_detail` 的新增记录派发给 Host。
    ///
    /// 游标在回调前推进：同一成交即使触发了新的即时下单，也不会因重入或
    /// 后续 `tick()` 被重复通知。重演期只推进游标，不产生策略副作用。
    fn notify_ledger_fills(&mut self) -> Result<(), KernelError> {
        while self.ledger_fill_cursor < self.core.fills_len() {
            let end = self.core.fills_len();
            let records = self.core.fills_since(self.ledger_fill_cursor).to_vec();
            self.ledger_fill_cursor = end;
            if self.replaying {
                continue;
            }
            for record in records {
                let (buyer_order_id, seller_order_id) = if record.taker_side == axon_core::Side::Buy
                {
                    (record.taker_order_id, record.maker_order_id)
                } else {
                    (record.maker_order_id, record.taker_order_id)
                };
                let view = FillEventView {
                    ts: record.timestamp.nanos,
                    price: record.price.as_f64(),
                    quantity: record.quantity.as_f64(),
                    buyer_order_id,
                    seller_order_id,
                    instrument_id: Some(record.effective_instrument_id()),
                    instrument: Some(record.instrument.clone()),
                    fill_id: Some(record.fill_id),
                    // 账务记录由本次本方 Submit/rebalance 的方向写入；不能用
                    // 交易所逐笔成交的主动方向替代这个字段。
                    side: Some(record.taker_side),
                    taker_order_id: Some(record.taker_order_id),
                    maker_order_id: Some(record.maker_order_id),
                };
                self.refresh_ctx(view.ts);
                let mut intents = Vec::new();
                for host in &mut self.hosts {
                    intents.extend(host.on_fill(&view, &self.ctx));
                }
                self.submit_callback_intents(intents)?;
            }
        }
        Ok(())
    }

    fn refresh_ctx(&mut self, ts_ns: i64) {
        self.ctx.equity = self.core.equity();
        self.ctx.positions = self
            .sink
            .strategy_positions()
            .unwrap_or_else(|| self.core.positions());
        self.ctx.last_price = self
            .sink
            .strategy_last_prices()
            .unwrap_or_else(|| self.core.last_price_map());
        self.ctx.instrument_specs = self.core.instruments_map();
        self.ctx.event_time_ns = ts_ns;
    }

    /// 回调意图的唯一提交口
    ///
    /// 与 bar 决策共用 [`ExecutionSink::submit`]（因此风控、SetTarget 换算、
    /// 计数口径完全一致）；回调路径不做帧预算分配，也不立即 rebalance。
    fn submit_callback_intents(&mut self, intents: Vec<OrderIntent>) -> Result<(), KernelError> {
        if intents.is_empty() {
            return Ok(());
        }
        for intent in intents {
            self.lifecycle.count_intent();
            let out = self
                .sink
                .submit_from_callback(intent, &mut self.core, &self.ctx)?;
            self.remember_submitted_orders(&out);
            self.queue.push_batch(out);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axon_core::market::Side;
    use axon_core::types::{SpotInstrument, Symbol};
    use axon_core::{Bar, Instrument, Price, Quantity, SystemAction, SystemEvent, Tick};

    use axon_backtest::{Bracket, MarginMode, MarginSpec};
    use proptest::prelude::*;

    use super::*;
    use crate::InstrumentMode;
    use crate::event::BarClosedEvent;
    use crate::host::{HostCtx, OrderIntent, OrderSpec};
    use crate::pump::{GridFrame, build_frames};
    use crate::sink::{BacktestSink, NullSink, PaperSink};

    const START: i64 = 1_700_000_000_000_000_000;
    const ONE_MIN: i64 = 60_000_000_000;

    /// 只记录「被调用了多少次 / 最后一次拿到的 ts」的测试 Host
    struct CountingHost {
        calls: Arc<Mutex<usize>>,
        last_ts: Arc<Mutex<i64>>,
    }

    impl StrategyHost for CountingHost {
        fn name(&self) -> &str {
            "counting"
        }

        fn on_event(&mut self, ev: &BarClosedEvent<'_>, _ctx: &HostCtx) -> Vec<OrderIntent> {
            *self.calls.lock().unwrap() += 1;
            *self.last_ts.lock().unwrap() = ev.ts.nanos;
            // Hold：空 vec = 维持上次目标
            Vec::new()
        }
    }

    /// 恒定给出权益占比目标的 Host
    struct TargetHost {
        ratio: f64,
    }

    impl StrategyHost for TargetHost {
        fn name(&self) -> &str {
            "target"
        }

        fn on_event(&mut self, ev: &BarClosedEvent<'_>, _ctx: &HostCtx) -> Vec<OrderIntent> {
            vec![OrderIntent::SetTarget {
                instrument_id: ev.instrument_id.to_string(),
                instrument: ev.instrument.clone(),
                target_ratio: self.ratio,
            }]
        }
    }

    fn btc() -> Instrument {
        Instrument::Spot(SpotInstrument {
            base: Symbol::from("BTC"),
            quote: Symbol::from("USDT"),
        })
    }

    fn bar(start: i64) -> Bar {
        Bar {
            timestamp: Timestamp::from_nanos(start),
            open: Price::from_f64(100.0),
            high: Price::from_f64(101.0),
            low: Price::from_f64(99.0),
            close: Price::from_f64(100.0),
            volume: Quantity::from_f64(10_000.0),
        }
    }

    fn market(ts: i64, payload: MarketDataPayload) -> Event {
        Event::MarketData(MarketDataEvent::new(0, Timestamp::from_nanos(ts), payload))
    }

    fn bar_closed(start: i64) -> Event {
        // 事件时间戳 = 收市时刻
        market(
            start + ONE_MIN,
            MarketDataPayload::BarClosed {
                instrument: btc(),
                interval: "1m".to_string(),
                bar: bar(start),
            },
        )
    }

    fn empty_kernel() -> Kernel {
        Kernel::new(KernelConfig::default(), Box::new(NullSink))
    }

    #[test]
    fn test_empty_queue_run_is_noop() {
        let mut kernel = empty_kernel();
        let result = kernel.run().expect("空跑不应失败");
        assert_eq!(result.run.events_processed, 0);
        assert_eq!(result.bars_processed, 0);
        assert_eq!(result.orders_submitted, 0);
        assert!(kernel.journal().is_empty());
    }

    #[test]
    fn test_progress_cb_reports_start_and_final() {
        let bars = BTreeMap::from([(
            "BTC/USDT".to_string(),
            vec![
                Some(bar(START)),
                Some(bar(START + ONE_MIN)),
                Some(bar(START + 2 * ONE_MIN)),
            ],
        )]);
        let frames = build_frames(&bars, &InstrumentMode::Spot, None).expect("网格应能展平成帧");

        let reports = Arc::new(Mutex::new(Vec::new()));
        let mut kernel = empty_kernel();
        let sink = reports.clone();
        kernel.set_progress_cb(Arc::new(move |current, total| {
            sink.lock().unwrap().push((current, total));
        }));
        kernel.run_history(frames).expect("回测应跑通");

        // 启动先报 (0, 3) 让前端立即看到总帧数；3 帧瞬间跑完，中间帧被
        // 200ms 时间节流吞掉，末帧必报保证到达 100%
        assert_eq!(*reports.lock().unwrap(), vec![(0, 3), (3, 3)]);
    }

    #[test]
    fn test_progress_cb_dense_frames_time_throttled() {
        // 40 帧瞬间跑完：时间节流下只剩启动帧与末帧，中间逐帧上报全部吞掉
        let bars = BTreeMap::from([(
            "BTC/USDT".to_string(),
            (0..40)
                .map(|i| Some(bar(START + i * ONE_MIN)))
                .collect::<Vec<_>>(),
        )]);
        let frames = build_frames(&bars, &InstrumentMode::Spot, None).expect("网格应能展平成帧");

        let reports = Arc::new(Mutex::new(Vec::new()));
        let mut kernel = empty_kernel();
        let sink = reports.clone();
        kernel.set_progress_cb(Arc::new(move |current, total| {
            sink.lock().unwrap().push((current, total));
        }));
        kernel.run_history(frames).expect("回测应跑通");

        let reports = reports.lock().unwrap();
        assert_eq!(reports.len(), 2, "仅启动帧 + 末帧");
        assert_eq!(reports.first(), Some(&(0, 40)));
        assert_eq!(reports.last(), Some(&(40, 40)));
    }

    #[test]
    fn test_only_bar_closed_triggers_host() {
        let calls = Arc::new(Mutex::new(0));
        let last_ts = Arc::new(Mutex::new(0));

        let mut kernel = Kernel::new(KernelConfig::default(), Box::new(NullSink));
        // bar 内的 tick：不应触发决策
        kernel
            .enqueue_external(
                market(
                    START + 30_000_000_000,
                    MarketDataPayload::Tick(Tick::new(
                        Timestamp::from_nanos(START + 30_000_000_000),
                        Price::from_f64(100.2),
                        Quantity::from_f64(1.0),
                        Side::Buy,
                    )),
                ),
                None,
            )
            .expect("外部输入入队");
        kernel
            .enqueue_external(bar_closed(START), None)
            .expect("外部输入入队");
        kernel.add_host(Box::new(CountingHost {
            calls: calls.clone(),
            last_ts: last_ts.clone(),
        }));

        let result = kernel.run().expect("跑队列不应失败");

        assert_eq!(
            *calls.lock().unwrap(),
            1,
            "只有 BarClosed 触发一次决策，Tick 不触发"
        );
        assert_eq!(
            *last_ts.lock().unwrap(),
            START + ONE_MIN,
            "视图 ts 应是收市时刻"
        );
        assert_eq!(kernel.journal().len(), 2, "两个外部输入都进 journal");
        assert_eq!(result.bars_processed, 1);
        assert_eq!(result.orders_submitted, 0, "Hold 不产生意图");
        assert_eq!(result.run.fills, 0);
    }

    #[test]
    fn test_paused_run_does_not_consume() {
        let mut queue = EventQueue::new();
        queue.push(bar_closed(START));
        queue.pause();

        let calls = Arc::new(Mutex::new(0));
        let last_ts = Arc::new(Mutex::new(0));
        let mut kernel = Kernel::new(KernelConfig::default(), Box::new(NullSink));
        kernel.queue = queue;
        kernel.add_host(Box::new(CountingHost {
            calls: calls.clone(),
            last_ts,
        }));

        let result = kernel.run().expect("暂停模式不应失败");

        assert_eq!(result.bars_processed, 0, "Paused 下不消费任何事件");
        assert!(kernel.journal().is_empty());
        assert_eq!(*calls.lock().unwrap(), 0, "Paused 下不触发决策");
    }

    fn frames_3bars() -> Vec<GridFrame> {
        (0..3)
            .map(|idx| GridFrame {
                ts: Timestamp::from_nanos(START + idx as i64 * ONE_MIN),
                bars: vec![(
                    btc().legacy_routing_id(),
                    btc(),
                    bar(START + idx as i64 * ONE_MIN),
                )],
                states: Default::default(),
            })
            .collect()
    }

    /// 记录每根 bar 拿到的 state 的 Host
    struct StateHost {
        seen: Arc<Mutex<Vec<serde_json::Value>>>,
    }

    impl StrategyHost for StateHost {
        fn name(&self) -> &str {
            "state"
        }

        fn on_event(&mut self, ev: &BarClosedEvent<'_>, _ctx: &HostCtx) -> Vec<OrderIntent> {
            self.seen.lock().unwrap().push(ev.state.clone());
            Vec::new()
        }
    }

    #[test]
    fn test_frame_state_reaches_bar_closed_event() {
        let bars = BTreeMap::from([(
            "BTC/USDT".to_string(),
            vec![Some(bar(START)), Some(bar(START + ONE_MIN))],
        )]);
        let states = BTreeMap::from([(
            "BTC/USDT".to_string(),
            vec![
                serde_json::json!({"features": {"ret_1": 0.1}}),
                serde_json::json!({"features": {"ret_1": -0.1}}),
            ],
        )]);
        let frames =
            build_frames(&bars, &InstrumentMode::Spot, Some(&states)).expect("网格应能展平成帧");

        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut kernel = empty_kernel();
        kernel.add_host(Box::new(StateHost { seen: seen.clone() }));
        kernel.run_history(frames).expect("回测应跑通");

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "每帧一次决策");
        assert_eq!(
            seen[0],
            serde_json::json!({"features": {"ret_1": 0.1}}),
            "第一帧 state 必须按 (帧时间戳, 品种) 回填"
        );
        assert_eq!(seen[1], serde_json::json!({"features": {"ret_1": -0.1}}));
    }

    #[test]
    fn test_end_to_end_small_backtest() {
        let config = KernelConfig {
            initial_cash: 10_000.0,
            expected_instruments: [btc().legacy_routing_id()].into_iter().collect(),
            ..KernelConfig::default()
        };
        let mut kernel = Kernel::new(config, Box::new(BacktestSink::new()));
        kernel.add_host(Box::new(TargetHost { ratio: 0.5 }));

        let result = kernel.run_history(frames_3bars()).expect("回测应跑通");

        assert_eq!(result.bars_processed, 3, "三根 bar = 三帧");
        assert_eq!(result.orders_submitted, 3, "每帧一个 SetTarget");
        assert!(result.run.fills >= 1, "0.5 权益占比必须真的成交");
    }

    /// 用指定费率跑同一段网格(3 根 bar、恒定 0.5 权益占比)
    fn run_with_fee_rate(fee_rate: f64) -> KernelResult {
        let config = KernelConfig {
            initial_cash: 10_000.0,
            fee_rate,
            expected_instruments: [btc().legacy_routing_id()].into_iter().collect(),
            ..KernelConfig::default()
        };
        let mut kernel = Kernel::new(config, Box::new(BacktestSink::new()));
        kernel.add_host(Box::new(TargetHost { ratio: 0.5 }));
        kernel.run_history(frames_3bars()).expect("回测应跑通")
    }

    #[test]
    fn test_fee_rate_is_applied() {
        let free = run_with_fee_rate(0.0);
        let cheap = run_with_fee_rate(0.001);
        let pricey = run_with_fee_rate(0.01);

        assert!(free.run.fills > 0, "没有成交则手续费断言无意义");
        assert_eq!(free.run.total_fees, 0.0, "fee_rate = 0 不应产生手续费");

        // 手续费口径 = Σ(成交价 × 成交数量) × 费率,名义按该跑自己的 fills 累加
        let notional: f64 = pricey
            .run
            .fills_detail
            .iter()
            .map(|fill| fill.price.as_f64() * fill.quantity.as_f64())
            .sum();
        assert!(notional > 0.0, "必须有成交量才能校验名义");
        let expected = 0.01 * notional;
        assert!(
            (pricey.run.total_fees - expected).abs() < expected * 1e-9 + 1e-9,
            "0.01 费率应收到 {} ,实际 {}",
            expected,
            pricey.run.total_fees
        );
        assert!(
            pricey.run.total_fees > cheap.run.total_fees && cheap.run.total_fees > 0.0,
            "费率越高手续费越高: 0.001 -> {}, 0.01 -> {}",
            cheap.run.total_fees,
            pricey.run.total_fees
        );
    }

    #[test]
    fn test_default_fee_rate_matches_engine_default() {
        use axon_backtest::engine::FeeConfig;

        assert_eq!(
            KernelConfig::default().fee_rate,
            FeeConfig::default().taker_rate,
            "内核默认费率必须与引擎 FeeConfig 默认值同源"
        );
    }

    #[test]
    fn test_multi_symbol_grid_with_gap_still_frames_every_point() {
        let eth = Instrument::Spot(SpotInstrument {
            base: Symbol::from("ETH"),
            quote: Symbol::from("USDT"),
        });
        let config = KernelConfig {
            initial_cash: 10_000.0,
            expected_instruments: [btc().legacy_routing_id(), eth.clone().legacy_routing_id()]
                .into_iter()
                .collect(),
            ..KernelConfig::default()
        };
        let mut kernel = Kernel::new(config, Box::new(BacktestSink::new()));
        kernel.add_host(Box::new(TargetHost { ratio: 0.1 }));

        // 中间一帧 ETH 缺口:该帧仍需触发一次生命周期(只决策 BTC)
        let frames = vec![
            GridFrame {
                ts: Timestamp::from_nanos(START),
                bars: vec![
                    (btc().legacy_routing_id(), btc(), bar(START)),
                    (eth.legacy_routing_id(), eth.clone(), bar(START)),
                ],
                states: Default::default(),
            },
            GridFrame {
                ts: Timestamp::from_nanos(START + ONE_MIN),
                bars: vec![(btc().legacy_routing_id(), btc(), bar(START + ONE_MIN))],
                states: Default::default(),
            },
            GridFrame {
                ts: Timestamp::from_nanos(START + 2 * ONE_MIN),
                bars: vec![
                    (btc().legacy_routing_id(), btc(), bar(START + 2 * ONE_MIN)),
                    (eth.legacy_routing_id(), eth, bar(START + 2 * ONE_MIN)),
                ],
                states: Default::default(),
            },
        ];
        let result = kernel.run_history(frames).expect("缺口帧不应死锁或报错");

        assert_eq!(result.bars_processed, 3, "三个网格点各触发一次");
        assert_eq!(result.orders_submitted, 5, "2 + 1 + 2 个 SetTarget");
    }

    #[test]
    fn test_finalize_liquidates_open_positions_at_eod() {
        let config = KernelConfig {
            initial_cash: 10_000.0,
            force_liquidate: true,
            expected_instruments: [btc().legacy_routing_id()].into_iter().collect(),
            ..KernelConfig::default()
        };
        let mut kernel = Kernel::new(config, Box::new(BacktestSink::new()));
        kernel.add_host(Box::new(TargetHost { ratio: 1.0 }));

        let result = kernel
            .run_history(vec![GridFrame {
                ts: Timestamp::from_nanos(START),
                bars: vec![(btc().legacy_routing_id(), btc(), bar(START))],
                states: Default::default(),
            }])
            .expect("回测应跑通");

        assert!(
            result.run.positions.is_empty(),
            "EOD 强平后不应残留持仓: {:?}",
            result.run.positions
        );
        assert!(
            result.run.fills >= 2,
            "开仓 1 笔 + EOD 平仓 1 笔,实际 {}",
            result.run.fills
        );
        // final_nav 取 bar_nav_curve 末帧(最后一根 bar 采样点),EOD 平仓不新增
        // bar 采样,因此仍是清仓前的 mark-to-market 权益(与 BacktestRunner 一致)
        assert!(
            (result.run.final_nav - 10_000.0).abs() < 1.0,
            "final_nav 应回到初始资金附近,实际 {}",
            result.run.final_nav
        );
    }

    // ─────────────────────────────────────────────────────────────────
    // journal 落盘 / 重演(M1 Task 4)
    // ─────────────────────────────────────────────────────────────────

    /// 会把派生事件回流主队列的 sink(委托真实撮合)
    ///
    /// 用来证明「sink 产出的事件不落 journal」:如果 dispatch 里还留着
    /// `journal.append`,这些 System 事件就会混进去,测试立刻失败。
    struct ChattySink {
        inner: BacktestSink,
    }

    impl ChattySink {
        fn new() -> Self {
            Self {
                inner: BacktestSink::new(),
            }
        }

        /// 每次调用都造一个新的派生事件(seq/ts 取 0,系统事件不参与决策)
        fn derived(&self) -> Event {
            Event::System(SystemEvent::new(
                0,
                Timestamp::from_nanos(0),
                SystemAction::Heartbeat,
            ))
        }
    }

    impl ExecutionSink for ChattySink {
        fn submit(
            &mut self,
            intent: OrderIntent,
            core: &mut KernelCore,
            ctx: &HostCtx,
        ) -> Result<Vec<Event>, KernelError> {
            let mut out = self.inner.submit(intent, core, ctx)?;
            out.push(self.derived());
            Ok(out)
        }

        fn on_market(&mut self, ev: &Event) -> Result<Vec<Event>, KernelError> {
            let mut out = self.inner.on_market(ev)?;
            out.push(self.derived());
            Ok(out)
        }

        fn poll(&mut self) -> Result<Vec<Event>, KernelError> {
            self.inner.poll()
        }

        fn finish_bar(&mut self, core: &mut KernelCore) -> Result<Vec<Event>, KernelError> {
            let mut out = self.inner.finish_bar(core)?;
            out.push(self.derived());
            Ok(out)
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
    }

    fn run_manifest() -> RunManifest {
        RunManifest {
            journal_format: JOURNAL_FORMAT_VERSION,
            code_version: "0.22.0".to_string(),
            config_hash: "cfg-abc".to_string(),
            data_hash: "data-def".to_string(),
            strategy_fingerprint: None,
            seed: 42,
            model_artifacts: Vec::new(),
            shadow_cash: None,
            initial_positions: None,
        }
    }

    /// 跑一次会成交的小回测并把 journal 落到 `path`，返回首次运行结果
    fn run_with_journal(path: &std::path::Path, manifest: &RunManifest) -> KernelResult {
        let config = KernelConfig {
            initial_cash: 10_000.0,
            ..KernelConfig::default()
        };
        let mut kernel = Kernel::new(config, Box::new(BacktestSink::new()));
        kernel.set_manifest(manifest.clone());
        kernel.attach_journal(path).expect("打开落盘 journal");
        kernel.add_host(Box::new(TargetHost { ratio: 0.5 }));
        kernel.run_history(frames_3bars()).expect("回测应跑通")
    }

    fn f64_close(a: f64, b: f64) -> bool {
        const REL_TOL: f64 = 1e-9;
        a == b || (a - b).abs() <= REL_TOL * a.abs().max(b.abs())
    }

    /// 逐字段比对两次运行的 `RunResult`(只排除墙钟 `duration`)
    fn assert_same_run(label: &str, a: &KernelResult, b: &KernelResult) {
        assert_eq!(
            a.bars_processed, b.bars_processed,
            "{label}: bars_processed"
        );
        assert_eq!(
            a.orders_submitted, b.orders_submitted,
            "{label}: orders_submitted"
        );
        let (x, y) = (&a.run, &b.run);

        assert_eq!(
            x.events_processed, y.events_processed,
            "{label}: events_processed"
        );
        assert_eq!(
            x.orders_accepted, y.orders_accepted,
            "{label}: orders_accepted"
        );
        assert_eq!(
            x.orders_rejected, y.orders_rejected,
            "{label}: orders_rejected"
        );
        assert_eq!(
            x.orders_cancelled, y.orders_cancelled,
            "{label}: orders_cancelled"
        );
        assert_eq!(
            x.orders_modified, y.orders_modified,
            "{label}: orders_modified"
        );
        assert_eq!(x.fills, y.fills, "{label}: fills");
        assert_eq!(
            x.rebalances_triggered, y.rebalances_triggered,
            "{label}: rebalances_triggered"
        );
        assert_eq!(x.final_time, y.final_time, "{label}: final_time");
        assert_eq!(
            x.margin_applied, y.margin_applied,
            "{label}: margin_applied"
        );
        assert_eq!(
            x.liquidation_count, y.liquidation_count,
            "{label}: liquidation_count"
        );
        assert_eq!(
            x.shortfall_count, y.shortfall_count,
            "{label}: shortfall_count"
        );
        assert_eq!(x.price_basis, y.price_basis, "{label}: price_basis");

        for (name, left, right) in [
            ("total_pnl", x.total_pnl, y.total_pnl),
            ("max_drawdown", x.max_drawdown, y.max_drawdown),
            ("max_drawdown_pct", x.max_drawdown_pct, y.max_drawdown_pct),
            ("final_nav", x.final_nav, y.final_nav),
            ("nav_peak", x.nav_peak, y.nav_peak),
            ("total_fees", x.total_fees, y.total_fees),
            (
                "total_funding_pnl",
                x.total_funding_pnl,
                y.total_funding_pnl,
            ),
            ("win_rate", x.win_rate, y.win_rate),
            ("sharpe_ratio", x.sharpe_ratio, y.sharpe_ratio),
            (
                "insurance_fund_loss",
                x.insurance_fund_loss,
                y.insurance_fund_loss,
            ),
        ] {
            assert!(
                f64_close(left, right),
                "{label}: {name} 不一致 {left} vs {right}"
            );
        }

        for (name, left, right) in [
            ("bar_nav_curve", &x.bar_nav_curve, &y.bar_nav_curve),
            (
                "bar_balance_curve",
                &x.bar_balance_curve,
                &y.bar_balance_curve,
            ),
            ("equity_curve", &x.equity_curve, &y.equity_curve),
        ] {
            assert_eq!(left.len(), right.len(), "{label}: {name} 长度不一致");
            for (i, (l, r)) in left.iter().zip(right.iter()).enumerate() {
                assert_eq!(l.0, r.0, "{label}: {name}[{i}] 时间戳不一致");
                assert!(f64_close(l.1, r.1), "{label}: {name}[{i}] 值不一致");
            }
        }

        assert_eq!(x.positions, y.positions, "{label}: positions");
        assert_eq!(x.leg_targets, y.leg_targets, "{label}: leg_targets");
        assert_eq!(x.marks, y.marks, "{label}: marks");
        assert_eq!(x.fills_detail, y.fills_detail, "{label}: fills_detail");
        assert_eq!(x.trades, y.trades, "{label}: trades");
        assert_eq!(
            x.liquidation_events, y.liquidation_events,
            "{label}: liquidation_events"
        );
        assert_eq!(
            x.margin_specs_effective, y.margin_specs_effective,
            "{label}: margin_specs_effective"
        );
    }

    // ─────────────────────────────────────────────────────────────────
    // 多品种同帧执行序的确定性（0.26.0 C4 / O1）
    //
    // 背景:`BacktestEngine` 内部的 `bt_state.legs` / `position_states` 是
    // `HashMap`,迭代序由每个引擎实例随机化的 `RandomState` 决定。0.26.0 前
    // 同帧 rebalance 的执行序、order id 分配、逐仓划转与 EOD 强平都按迭代序
    // 消费 → 同负载两次运行结果可能不同。修复后这些循环一律按品种标签
    // 字典序(`engine.rs::instrument_order_key`)执行,以下用例即护栏。
    // ─────────────────────────────────────────────────────────────────

    fn eth() -> Instrument {
        Instrument::Spot(SpotInstrument {
            base: Symbol::from("ETH"),
            quote: Symbol::from("USDT"),
        })
    }

    /// 指定收盘价的 bar(high/low 环绕 close,满足 OHLC 合法性)
    fn bar_with_close(start: i64, close: f64) -> Bar {
        Bar {
            timestamp: Timestamp::from_nanos(start),
            open: Price::from_f64(close),
            high: Price::from_f64(close * 1.01),
            low: Price::from_f64(close * 0.99),
            close: Price::from_f64(close),
            volume: Quantity::from_f64(10_000.0),
        }
    }

    /// 双品种同帧网格:每帧两个品种各一根 bar → 同帧两笔 rebalance
    fn pair_frames(
        a: &Instrument,
        a_closes: &[f64],
        b: &Instrument,
        b_closes: &[f64],
    ) -> Vec<GridFrame> {
        assert_eq!(a_closes.len(), b_closes.len(), "两品种 bar 数必须一致");
        (0..a_closes.len())
            .map(|idx| {
                let ts = START + idx as i64 * ONE_MIN;
                GridFrame {
                    ts: Timestamp::from_nanos(ts),
                    bars: vec![
                        (
                            a.legacy_routing_id(),
                            a.clone(),
                            bar_with_close(ts, a_closes[idx]),
                        ),
                        (
                            b.legacy_routing_id(),
                            b.clone(),
                            bar_with_close(ts, b_closes[idx]),
                        ),
                    ],
                    states: Default::default(),
                }
            })
            .collect()
    }

    /// 每个品种各自固定权益占比的 Host(双品种同帧都出 `SetTarget`)
    struct PairTargetHost {
        a: Instrument,
        a_ratio: f64,
        b: Instrument,
        b_ratio: f64,
    }

    impl StrategyHost for PairTargetHost {
        fn name(&self) -> &str {
            "pair-target"
        }

        fn on_event(&mut self, ev: &BarClosedEvent<'_>, _ctx: &HostCtx) -> Vec<OrderIntent> {
            let ratio = if ev.instrument == &self.a {
                self.a_ratio
            } else if ev.instrument == &self.b {
                self.b_ratio
            } else {
                return Vec::new();
            };
            vec![OrderIntent::SetTarget {
                instrument_id: ev.instrument_id.to_string(),
                instrument: ev.instrument.clone(),
                target_ratio: ratio,
            }]
        }
    }

    /// 双品种同帧 rebalance 负载的配置(不启用保证金、不启用 EOD 强平)
    fn pair_config(a: &Instrument, b: &Instrument) -> KernelConfig {
        KernelConfig {
            initial_cash: 10_000.0,
            expected_instruments: [a.legacy_routing_id(), b.legacy_routing_id()]
                .into_iter()
                .collect(),
            ..KernelConfig::default()
        }
    }

    /// 逐仓保证金规格(档位表单档,C4 用)
    fn isolated_spec(leverage: f64) -> MarginSpec {
        MarginSpec {
            leverage,
            mode: MarginMode::Isolated,
            brackets: vec![Bracket {
                notional_floor: 0.0,
                notional_cap: None,
                mmr: 0.005,
                cum: 0.0,
                liquidation_fee_rate: 0.004,
                max_leverage: 125.0,
            }],
            bracket_source: "test".to_string(),
        }
    }

    fn run_pair_workload(
        config: KernelConfig,
        frames: Vec<GridFrame>,
        host: PairTargetHost,
    ) -> KernelResult {
        let mut kernel = Kernel::new(config, Box::new(BacktestSink::new()));
        kernel.add_host(Box::new(host));
        kernel.run_history(frames).expect("双品种回测应跑通")
    }

    /// 某品种的成交序列(方向 / 价格 / 数量),丢弃执行序相关的 id 字段
    fn fills_of(run: &RunResult, instrument: &Instrument) -> Vec<(Side, f64, f64)> {
        run.fills_detail
            .iter()
            .filter(|f| &f.instrument == instrument)
            .map(|f| (f.taker_side, f.price.as_f64(), f.quantity.as_f64()))
            .collect()
    }

    fn assert_fill_seq_close(label: &str, a: &[(Side, f64, f64)], b: &[(Side, f64, f64)]) {
        assert_eq!(a.len(), b.len(), "{label}: 成交笔数不一致");
        for (i, (x, y)) in a.iter().zip(b).enumerate() {
            assert_eq!(x.0, y.0, "{label}: 第 {i} 笔方向不一致");
            assert!(
                f64_close(x.1, y.1),
                "{label}: 第 {i} 笔价格 {} vs {}",
                x.1,
                y.1
            );
            assert!(
                f64_close(x.2, y.2),
                "{label}: 第 {i} 笔数量 {} vs {}",
                x.2,
                y.2
            );
        }
    }

    proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig {
            cases: 96,
            ..proptest::prelude::ProptestConfig::default()
        })]

        /// Regression: 0.26.0 C4(O1 迭代序修复)。
        ///
        /// 复现条件:双品种同帧 rebalance + 可选逐仓保证金 / EOD 强平。两个
        /// `Kernel::new` 各自新建引擎,`legs` / `position_states` 的
        /// `RandomState` 种子不同 → 0.26.0 前 order id ↔ 品种分配与逐仓划转
        /// 实得金额随运行漂移,`assert_same_run` 必红;修复后恒等。
        ///
        /// 修复点:`axon-backtest::engine::instrument_order_key` 排序,见
        /// `liquidate_eod` / `sync_isolated_margins` / `rebalance_to_target`
        /// 三处 collect 后 sort。
        #[test]
        fn prop_multi_symbol_same_workload_runs_identically(
            p1 in 40.0f64..160.0,
            p2 in 40.0f64..160.0,
            r1 in 0.10f64..0.80,
            r2 in 0.10f64..0.80,
            force_liquidate in any::<bool>(),
            use_margin in any::<bool>(),
        ) {
            let btc = btc();
            let eth = eth();
            let btc_closes = [p1, p1 * 1.01, p1 * 0.99];
            let eth_closes = [p2, p2 * 0.99, p2 * 1.02];
            let frames = pair_frames(&btc, &btc_closes, &eth, &eth_closes);

            // 每次新建 config/host:两份负载在数值上完全同构,唯一变量是
            // 两个引擎实例的 HashMap 随机种子
            let mk_config = || KernelConfig {
                initial_cash: 10_000.0,
                force_liquidate,
                margin_specs: if use_margin {
                    HashMap::from([
                        ("BTC/USDT".to_string(), isolated_spec(1.0)),
                        ("ETH/USDT".to_string(), isolated_spec(1.0)),
                    ])
                } else {
                    HashMap::new()
                },
                ..pair_config(&btc, &eth)
            };
            let mk_host = || PairTargetHost {
                a: btc.clone(),
                a_ratio: r1,
                b: eth.clone(),
                b_ratio: r2,
            };

            let first = run_pair_workload(mk_config(), frames.clone(), mk_host());
            let second = run_pair_workload(mk_config(), frames, mk_host());

            prop_assert!(
                first.run.fills > 0,
                "负载必须真的成交,否则执行序无从暴露"
            );
            assert_same_run("多品种同负载双跑", &first, &second);
        }
    }

    /// symbol 改名置换等值(0.26.0 C4 / O1)。
    ///
    /// 同一份行情与目标分别在两个品种名下跑:把两组 (bar 序列, 目标占比)
    /// 对调后重跑。字典序排序把品种标签纳入了执行全序,因此两次运行「同帧
    /// 第 k 个单」属于不同品种;但每个品种拿到的数据是同一份 —— 除标签外
    /// 运行结果必须等值。
    ///
    /// 比较口径:
    /// - 聚合标量 / 曲线:与标签无关,逐字段(浮点容差)等值;
    /// - 逐品种成交:`order id` / `fill_id` 记录的是执行序,而执行序本身按
    ///   品种标签排序,改名后同一份数据的 id 序列必然不同,故按「同一品种内
    ///   的 (side, price, qty) 序列」比较,不比较 id;
    /// - 持仓:按改名映射后逐品种比较。
    #[test]
    fn test_multi_symbol_results_are_equivariant_under_symbol_rename() {
        let btc = btc();
        let eth = eth();
        let btc_closes = [100.0, 101.0, 103.0];
        let eth_closes = [50.0, 49.0, 48.0];
        let (btc_ratio, eth_ratio) = (0.30, 0.15);

        let run_a = run_pair_workload(
            pair_config(&btc, &eth),
            pair_frames(&btc, &btc_closes, &eth, &eth_closes),
            PairTargetHost {
                a: btc.clone(),
                a_ratio: btc_ratio,
                b: eth.clone(),
                b_ratio: eth_ratio,
            },
        );
        // 语义相同,仅把「BTC 的数据 / 目标」与「ETH 的数据 / 目标」对调
        let run_b = run_pair_workload(
            pair_config(&btc, &eth),
            pair_frames(&btc, &eth_closes, &eth, &btc_closes),
            PairTargetHost {
                a: btc.clone(),
                a_ratio: eth_ratio,
                b: eth.clone(),
                b_ratio: btc_ratio,
            },
        );

        assert!(run_a.run.fills >= 2, "负载必须双品种都成交");
        assert!(run_b.run.fills >= 2, "负载必须双品种都成交");

        // 1) 聚合标量:与品种标签无关
        let (x, y) = (&run_a.run, &run_b.run);
        assert_eq!(
            run_a.bars_processed, run_b.bars_processed,
            "bars_processed 不一致"
        );
        assert_eq!(run_a.orders_submitted, run_b.orders_submitted);
        for (name, left, right) in [
            (
                "events_processed",
                x.events_processed as f64,
                y.events_processed as f64,
            ),
            (
                "orders_accepted",
                x.orders_accepted as f64,
                y.orders_accepted as f64,
            ),
            ("fills", x.fills as f64, y.fills as f64),
            (
                "rebalances_triggered",
                x.rebalances_triggered as f64,
                y.rebalances_triggered as f64,
            ),
            ("total_pnl", x.total_pnl, y.total_pnl),
            ("final_nav", x.final_nav, y.final_nav),
            ("total_fees", x.total_fees, y.total_fees),
            ("max_drawdown", x.max_drawdown, y.max_drawdown),
            ("win_rate", x.win_rate, y.win_rate),
        ] {
            assert!(
                f64_close(left, right),
                "改名置换后 {name} 应等值: {left} vs {right}"
            );
        }

        // 2) bar 级曲线逐点等值(采样点在 `begin_bar_multi`,先于本帧成交,
        //    与执行序无关)
        for (name, left, right) in [
            ("bar_nav_curve", &x.bar_nav_curve, &y.bar_nav_curve),
            (
                "bar_balance_curve",
                &x.bar_balance_curve,
                &y.bar_balance_curve,
            ),
        ] {
            assert_eq!(left.len(), right.len(), "{name} 长度不一致");
            for (i, (l, r)) in left.iter().zip(right.iter()).enumerate() {
                assert_eq!(l.0, r.0, "{name}[{i}] 时间戳不一致");
                assert!(
                    f64_close(l.1, r.1),
                    "{name}[{i}] 值不一致: {} vs {}",
                    l.1,
                    r.1
                );
            }
        }

        // 2b) `equity_curve` 是「每笔 fill 后」采样,改名后同帧两笔单的执行序
        //     按设计对调 → 中间点必然不同(首笔的手续费归属不同品种)。此处只
        //     校验样本数与末点(终态),终态与执行序无关。
        assert_eq!(
            x.equity_curve.len(),
            y.equity_curve.len(),
            "equity_curve 样本数应一致(执行结构相同)"
        );
        let (last_a, last_b) = (
            x.equity_curve.last().expect("equity_curve 非空"),
            y.equity_curve.last().expect("equity_curve 非空"),
        );
        assert_eq!(last_a.0, last_b.0, "equity_curve 末点时间戳不一致");
        assert!(
            f64_close(last_a.1, last_b.1),
            "equity_curve 末点值不一致: {} vs {}",
            last_a.1,
            last_b.1
        );

        // 3) 逐品种成交语义等值:run_a 的 BTC 数据 = run_b 的 ETH 数据
        assert_fill_seq_close(
            "改名置换 BTC→ETH",
            &fills_of(&run_a.run, &btc),
            &fills_of(&run_b.run, &eth),
        );
        assert_fill_seq_close(
            "改名置换 ETH→BTC",
            &fills_of(&run_a.run, &eth),
            &fills_of(&run_b.run, &btc),
        );

        // 4) 终态持仓按改名映射等值
        for (label, left, right) in [
            ("BTC→ETH", x.positions.get(&btc), y.positions.get(&eth)),
            ("ETH→BTC", x.positions.get(&eth), y.positions.get(&btc)),
        ] {
            match (left, right) {
                (Some(l), Some(r)) => assert!(
                    f64_close(*l, *r),
                    "改名置换 {label} 终态持仓不一致: {l} vs {r}"
                ),
                (None, None) => {}
                _ => panic!("改名置换 {label} 终态持仓存在性不一致: {left:?} vs {right:?}"),
            }
        }
    }

    #[test]
    fn test_journal_records_only_external_inputs() {
        let dir = tempfile::tempdir().expect("临时目录");
        let path = dir.path().join("run.jsonl");

        let config = KernelConfig {
            initial_cash: 10_000.0,
            ..KernelConfig::default()
        };
        let mut kernel = Kernel::new(config, Box::new(ChattySink::new()));
        kernel.set_manifest(run_manifest());
        kernel.attach_journal(&path).expect("打开落盘 journal");
        kernel.add_host(Box::new(TargetHost { ratio: 0.5 }));
        let result = kernel.run_history(frames_3bars()).expect("回测应跑通");
        assert!(
            result.run.fills >= 1,
            "用例必须真的成交,实际 {}",
            result.run.fills
        );

        let (_, entries) = Journal::open(&path).expect("读回 journal");
        assert_eq!(entries.len(), 3, "journal 只应有三条外部 BarClosed");
        for entry in &entries {
            match &entry.event {
                Event::MarketData(md) => assert!(
                    matches!(md.payload, MarketDataPayload::BarClosed { .. }),
                    "journal 里只允许 BarClosed"
                ),
                other => panic!("journal 混入了派生事件: {other:?}"),
            }
        }
        assert_eq!(kernel.journal().len(), 3, "内存日志与落盘内容同源");
    }

    #[test]
    fn test_replay_reproduces_same_result() {
        let dir = tempfile::tempdir().expect("临时目录");
        let path = dir.path().join("run.jsonl");
        let manifest = run_manifest();

        let first = run_with_journal(&path, &manifest);

        // 重演:同配置、同 manifest、同 Host,不 attach 落盘 journal
        let config = KernelConfig {
            initial_cash: 10_000.0,
            ..KernelConfig::default()
        };
        let mut kernel = Kernel::new(config, Box::new(BacktestSink::new()));
        kernel.set_manifest(manifest);
        kernel.add_host(Box::new(TargetHost { ratio: 0.5 }));
        let second = kernel.replay_from(&path).expect("重演应跑通");

        assert!(first.run.fills >= 1, "用例必须真的成交,否则比较没有力度");
        assert_same_run("replay", &first, &second);
    }

    /// 直接拿逐 bar state 决策的 Host:state 里的比值就是权益占比
    ///
    /// 没有 state 时按 0.0（空仓）——若重演丢了 state,三条 bar 全部空仓,
    /// 成交数会从「有成交」变成 0,`assert_same_run` 立刻失败。
    struct StateRatioHost {
        seen: Arc<Mutex<Vec<serde_json::Value>>>,
    }

    impl StrategyHost for StateRatioHost {
        fn name(&self) -> &str {
            "state_ratio"
        }

        fn on_event(&mut self, ev: &BarClosedEvent<'_>, _ctx: &HostCtx) -> Vec<OrderIntent> {
            self.seen.lock().unwrap().push(ev.state.clone());
            let ratio = ev
                .state
                .get("sma5_vs_sma20")
                .and_then(|value| value.as_f64())
                .unwrap_or(0.0);
            vec![OrderIntent::SetTarget {
                instrument_id: ev.instrument_id.to_string(),
                instrument: ev.instrument.clone(),
                target_ratio: ratio,
            }]
        }
    }

    /// 3 根 bar,逐 bar state 各不相同(仓位 0.5 → 0.1 → 0.0)
    fn state_frames() -> Vec<GridFrame> {
        let bars = BTreeMap::from([(
            "BTC/USDT".to_string(),
            vec![
                Some(bar(START)),
                Some(bar(START + ONE_MIN)),
                Some(bar(START + 2 * ONE_MIN)),
            ],
        )]);
        let states = BTreeMap::from([(
            "BTC/USDT".to_string(),
            vec![
                serde_json::json!({"sma5_vs_sma20": 0.5}),
                serde_json::json!({"sma5_vs_sma20": 0.1}),
                serde_json::json!({"sma5_vs_sma20": 0.0}),
            ],
        )]);
        build_frames(&bars, &InstrumentMode::Spot, Some(&states)).expect("网格应能展平成帧")
    }

    #[test]
    fn test_replay_with_state_reproduces_same_result() {
        let dir = tempfile::tempdir().expect("临时目录");
        let path = dir.path().join("state_run.jsonl");
        let manifest = run_manifest();
        let config = || KernelConfig {
            initial_cash: 10_000.0,
            ..KernelConfig::default()
        };

        let first_seen = Arc::new(Mutex::new(Vec::new()));
        let mut kernel = Kernel::new(config(), Box::new(BacktestSink::new()));
        kernel.set_manifest(manifest.clone());
        kernel.attach_journal(&path).expect("打开落盘 journal");
        kernel.add_host(Box::new(StateRatioHost {
            seen: first_seen.clone(),
        }));
        let first = kernel.run_history(state_frames()).expect("首跑应跑通");
        assert!(
            first.run.fills >= 1,
            "用例必须真的成交,实际 {}",
            first.run.fills
        );

        // 每一条 BarClosed 都必须带 state(本用例逐 bar 都有非空 state)
        let (_, entries) = Journal::open(&path).expect("读回 journal");
        assert_eq!(entries.len(), 3);
        assert!(
            entries.iter().all(|entry| entry.state.is_some()),
            "逐 bar state 必须落盘: {entries:?}"
        );

        let second_seen = Arc::new(Mutex::new(Vec::new()));
        let mut replayed = Kernel::new(config(), Box::new(BacktestSink::new()));
        replayed.set_manifest(manifest);
        replayed.add_host(Box::new(StateRatioHost {
            seen: second_seen.clone(),
        }));
        let second = replayed.replay_from(&path).expect("重演应跑通");

        assert_eq!(
            *first_seen.lock().unwrap(),
            *second_seen.lock().unwrap(),
            "重演时 Host 收到的 state 必须与首跑逐条相同"
        );
        assert_eq!(
            first_seen.lock().unwrap()[0],
            serde_json::json!({"sma5_vs_sma20": 0.5}),
            "首帧 state 应按 (帧时间戳, 品种) 回填"
        );
        assert_same_run("replay-state", &first, &second);
    }

    #[test]
    fn test_replay_manifest_mismatch_is_rejected() {
        let dir = tempfile::tempdir().expect("临时目录");
        let path = dir.path().join("run.jsonl");
        let manifest = run_manifest();
        run_with_journal(&path, &manifest);

        let replay_with = |changed: RunManifest| {
            let config = KernelConfig {
                initial_cash: 10_000.0,
                ..KernelConfig::default()
            };
            let mut kernel = Kernel::new(config, Box::new(BacktestSink::new()));
            kernel.set_manifest(changed);
            kernel.add_host(Box::new(TargetHost { ratio: 0.5 }));
            kernel.replay_from(&path)
        };

        // config_hash 改一个字节
        let mut config_changed = manifest.clone();
        config_changed.config_hash = "cfg-abd".to_string();
        let err = replay_with(config_changed).expect_err("config_hash 不一致必须拒绝");
        assert!(
            err.to_string().contains("manifest 不一致"),
            "错误信息应说明 manifest 不一致: {err}"
        );

        // seed 改一个字节
        let mut seed_changed = manifest.clone();
        seed_changed.seed = 43;
        assert!(
            replay_with(seed_changed).is_err(),
            "seed 不一致必须拒绝重演"
        );

        // 策略指纹不同：即使配置/数据/种子都相同，规则变了也不得重演
        let mut fingerprint_changed = manifest.clone();
        fingerprint_changed.strategy_fingerprint = Some("rule-hash-v99".to_string());
        let err =
            replay_with(fingerprint_changed).expect_err("strategy_fingerprint 不一致必须拒绝");
        assert!(
            err.to_string().contains("manifest 不一致"),
            "错误信息应说明 manifest 不一致: {err}"
        );
    }

    /// `resume_replay` 与 `replay_from` 共用 manifest 校验，崩溃恢复路径同样
    /// 必须逐字段拒绝：配置 / 种子变了，重演续跑出来的仓位与订单不可信
    #[test]
    fn test_resume_replay_rejects_manifest_mismatch() {
        let dir = tempfile::tempdir().expect("临时目录");
        let path = dir.path().join("run.jsonl");
        let manifest = run_manifest();
        run_with_journal(&path, &manifest);

        let resume_with = |changed: RunManifest| {
            let config = KernelConfig {
                initial_cash: 10_000.0,
                ..KernelConfig::default()
            };
            let mut kernel = Kernel::new(config, Box::new(BacktestSink::new()));
            kernel.set_manifest(changed);
            kernel.add_host(Box::new(TargetHost { ratio: 0.5 }));
            kernel.resume_replay(&path)
        };

        // config_hash 改一个字节
        let mut config_changed = manifest.clone();
        config_changed.config_hash = "cfg-abd".to_string();
        let err = resume_with(config_changed).expect_err("config_hash 不一致必须拒绝恢复");
        assert!(
            err.to_string().contains("manifest 不一致"),
            "错误信息应说明 manifest 不一致: {err}"
        );

        // seed 改一个字节
        let mut seed_changed = manifest.clone();
        seed_changed.seed = 43;
        assert!(
            resume_with(seed_changed).is_err(),
            "seed 不一致必须拒绝恢复"
        );

        // 策略指纹不同：配置/数据/种子相同也不得恢复续跑
        let mut fingerprint_changed = manifest.clone();
        fingerprint_changed.strategy_fingerprint = Some("rule-hash-v99".to_string());
        let err =
            resume_with(fingerprint_changed).expect_err("strategy_fingerprint 不一致必须拒绝恢复");
        assert!(
            err.to_string().contains("manifest 不一致"),
            "错误信息应说明 manifest 不一致: {err}"
        );
    }

    /// 策略指纹随 journal 首行落盘并参与重演校验：相同指纹可重演；首跑带
    /// 指纹而重演未提供（None）同样视为不一致，不能静默忽略规则变化。
    #[test]
    fn test_strategy_fingerprint_roundtrips_and_is_enforced_on_replay() {
        let dir = tempfile::tempdir().expect("临时目录");
        let path = dir.path().join("fingerprint.jsonl");
        let mut manifest = run_manifest();
        manifest.strategy_fingerprint = Some("rule-hash-v03".to_string());
        run_with_journal(&path, &manifest);

        let replay_with = |fingerprint: Option<String>| {
            let mut kernel = Kernel::new(
                KernelConfig {
                    initial_cash: 10_000.0,
                    ..KernelConfig::default()
                },
                Box::new(BacktestSink::new()),
            );
            let mut m = manifest.clone();
            m.strategy_fingerprint = fingerprint;
            kernel.set_manifest(m);
            kernel.add_host(Box::new(TargetHost { ratio: 0.5 }));
            kernel.replay_from(&path)
        };

        assert!(
            replay_with(Some("rule-hash-v03".to_string())).is_ok(),
            "相同策略指纹必须可重演"
        );
        assert!(
            replay_with(Some("rule-hash-v04".to_string())).is_err(),
            "不同策略指纹必须拒绝重演"
        );
        assert!(
            replay_with(None).is_err(),
            "首跑带指纹而重演未提供指纹必须拒绝重演"
        );
    }

    /// 崩溃恢复全链路：首段跑 2 bar 即「崩溃」→ 新内核重放到断点 → 续跑第 3 根
    ///
    /// 分段（恢复续跑）与一次性跑完的 `RunResult` 必须逐字段一致，这是
    /// 「恢复后行为与不间断运行等价」的直接证据。分段驱动不能调 `run()` /
    /// `result()`——它们会做 EOD 收尾强平，bar 间只允许 `while step`。
    #[test]
    fn test_resume_replay_continues_and_matches_full_run() {
        let dir = tempfile::tempdir().expect("临时目录");
        let manifest = run_manifest();
        let config = || KernelConfig {
            initial_cash: 10_000.0,
            ..KernelConfig::default()
        };
        let frames = frames_3bars();

        // 对照组：不间断跑完 3 根的内核，全程无崩溃
        let full = run_with_journal(&dir.path().join("full.jsonl"), &manifest);

        // 崩溃组首段：只灌前 2 根，队列耗尽后立刻丢弃内核（模拟进程消失）
        let crash_path = dir.path().join("crash.jsonl");
        let mut kernel = Kernel::new(config(), Box::new(BacktestSink::new()));
        kernel.set_manifest(manifest.clone());
        kernel
            .attach_journal(&crash_path)
            .expect("打开落盘 journal");
        kernel.add_host(Box::new(TargetHost { ratio: 0.5 }));
        kernel
            .load_frames(frames[..2].to_vec())
            .expect("灌入前两根 bar");
        while kernel.step().expect("首段步进") {}
        drop(kernel);

        // 崩溃组恢复：新内核重放 journal 到断点（不 finalize），再续跑第 3 根
        let mut recovered = Kernel::new(config(), Box::new(BacktestSink::new()));
        recovered.set_manifest(manifest);
        recovered.add_host(Box::new(TargetHost { ratio: 0.5 }));
        recovered.resume_replay(&crash_path).expect("恢复应跑通");
        recovered
            .load_frames(frames[2..].to_vec())
            .expect("续跑灌入第 3 根 bar");
        while recovered.step().expect("续跑步进") {}
        let resumed = recovered.result();

        assert!(full.run.fills >= 1, "用例必须真的成交,否则比较没有力度");
        assert_eq!(resumed.bars_processed, 3, "恢复续跑必须处理完整 3 根 bar");
        assert_same_run("resume", &full, &resumed);
    }

    /// 停机收口：有 journal 路径时 flush 写 `<stem>.quality.json` 侧车
    #[test]
    fn test_flush_quality_sidecar_writes_beside_journal() {
        let dir = tempfile::tempdir().expect("临时目录");
        let journal_path = dir.path().join("live.journal");
        let mut kernel = Kernel::new(
            KernelConfig {
                initial_cash: 10_000.0,
                ..KernelConfig::default()
            },
            Box::new(BacktestSink::new()),
        );
        kernel
            .attach_journal(&journal_path)
            .expect("打开落盘 journal");
        kernel.set_quality_report(QualityReport {
            ohlc_rejected: 7,
            invalid_qty_dropped: 3,
            duplicates_missed: 1,
        });

        kernel.flush_quality_sidecar();

        let sidecar = journal_path.with_extension("quality.json");
        let text = std::fs::read_to_string(&sidecar).expect("侧车应写出");
        let parsed: QualityReport = serde_json::from_str(&text).expect("侧车应是合法 JSON");
        assert_eq!(parsed.ohlc_rejected, 7);
        assert_eq!(parsed.invalid_qty_dropped, 3);
        assert_eq!(parsed.duplicates_missed, 1);
    }

    /// 无 journal 路径（resume 刻意不 attach）时 flush 只落日志、不 panic
    #[test]
    fn test_flush_quality_sidecar_without_journal_is_noop() {
        let mut kernel = Kernel::new(KernelConfig::default(), Box::new(BacktestSink::new()));
        kernel.set_quality_report(QualityReport {
            ohlc_rejected: 5,
            ..QualityReport::default()
        });
        // 只验证不 panic（日志兜底由 tracing 承载，无法在此断言）
        kernel.flush_quality_sidecar();
    }

    // ---- 事件回调（P0 G1/G3/G4）----

    /// 记录各类回调，并可选择在 on_trade 时返回一个 Submit 意图
    struct EventHost {
        log: Arc<Mutex<Vec<String>>>,
        submit_on_trade: bool,
    }

    impl StrategyHost for EventHost {
        fn name(&self) -> &str {
            "event-host"
        }

        fn on_event(&mut self, _ev: &BarClosedEvent<'_>, _ctx: &HostCtx) -> Vec<OrderIntent> {
            self.log.lock().unwrap().push("bar".to_string());
            Vec::new()
        }

        fn on_trade(&mut self, ev: &TradeEvent<'_>, ctx: &HostCtx) -> Vec<OrderIntent> {
            self.log.lock().unwrap().push(format!(
                "trade:{}:{}:{}:book={}",
                ev.instrument.base(),
                ev.price,
                ev.quantity,
                ctx.books.len()
            ));
            if self.submit_on_trade {
                vec![OrderIntent::Submit(OrderSpec {
                    instrument_id: ev.instrument_id.to_string(),
                    instrument: ev.instrument.clone(),
                    side: Side::Buy,
                    quantity: Quantity::from_f64(1.0),
                    price: Some(Price::from_f64(ev.price)),
                })]
            } else {
                Vec::new()
            }
        }

        fn on_quote(&mut self, ev: &QuoteEvent<'_>, ctx: &HostCtx) -> Vec<OrderIntent> {
            self.log.lock().unwrap().push(format!(
                "quote:{}:{}:{}:books={}",
                ev.instrument.base(),
                ev.book.bids.len(),
                ev.book.asks.len(),
                ctx.books.len()
            ));
            Vec::new()
        }

        fn on_order(&mut self, ev: &OrderEventView, _ctx: &HostCtx) -> Vec<OrderIntent> {
            self.log
                .lock()
                .unwrap()
                .push(format!("order:{}", ev.order_id));
            Vec::new()
        }

        fn on_fill(&mut self, ev: &FillEventView, _ctx: &HostCtx) -> Vec<OrderIntent> {
            self.log.lock().unwrap().push(format!(
                "fill:{}:{}:{}",
                ev.price, ev.quantity, ev.buyer_order_id
            ));
            Vec::new()
        }
    }

    fn attributed_market(ts: i64, payload: MarketDataPayload) -> Event {
        Event::MarketData(MarketDataEvent::with_instrument(
            0,
            Timestamp::from_nanos(ts),
            btc(),
            payload,
        ))
    }

    fn tick_event(ts: i64) -> Event {
        attributed_market(
            ts,
            MarketDataPayload::Tick(Tick::new(
                Timestamp::from_nanos(ts),
                Price::from_f64(100.0),
                Quantity::from_f64(2.0),
                Side::Buy,
            )),
        )
    }

    fn quote_event(ts: i64) -> Event {
        use axon_core::{OrderBookLevel, OrderBookSnapshot};
        attributed_market(
            ts,
            MarketDataPayload::OrderBookSnapshot(OrderBookSnapshot {
                timestamp: Timestamp::from_nanos(ts),
                bids: vec![OrderBookLevel::new(
                    Price::from_f64(99.5),
                    Quantity::from_f64(3.0),
                )],
                asks: vec![OrderBookLevel::new(
                    Price::from_f64(100.5),
                    Quantity::from_f64(4.0),
                )],
            }),
        )
    }

    #[test]
    fn test_trade_and_quote_callbacks_reach_host() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut kernel = empty_kernel();
        kernel.add_host(Box::new(EventHost {
            log: log.clone(),
            submit_on_trade: false,
        }));

        kernel
            .enqueue_external(tick_event(START + 1), None)
            .unwrap();
        // 完整簿由 worker 从 axon-book 注入；测试直接注入一份限档快照
        kernel.set_book_snapshot(
            btc(),
            BookSnapshot {
                timestamp: START + 2,
                bids: vec![crate::BookLevel {
                    price: 99.5,
                    quantity: 3.0,
                }],
                asks: vec![crate::BookLevel {
                    price: 100.5,
                    quantity: 4.0,
                }],
                sequence: Some(1),
            },
        );
        kernel
            .enqueue_external(quote_event(START + 2), None)
            .unwrap();
        kernel.run().unwrap();

        let entries = log.lock().unwrap();
        assert_eq!(entries.len(), 2, "tick 与 quote 各一次：{entries:?}");
        assert!(entries[0].starts_with("trade:BTC:100:2"), "{entries:?}");
        // 簿在 run 前注入，因此首个 tick 的 ctx 已可见；quote 时同源为 1。
        assert!(entries[0].ends_with("book=1"), "{entries:?}");
        assert_eq!(entries[1], "quote:BTC:1:1:books=1");
    }

    #[test]
    fn test_market_event_without_instrument_skips_callback() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut kernel = empty_kernel();
        kernel.add_host(Box::new(EventHost {
            log: log.clone(),
            submit_on_trade: false,
        }));

        // 旧格式（无 instrument）：只给 sink，不猜品种、不回调
        kernel
            .enqueue_external(
                market(
                    START + 1,
                    MarketDataPayload::Tick(Tick::new(
                        Timestamp::from_nanos(START + 1),
                        Price::from_f64(100.0),
                        Quantity::from_f64(1.0),
                        Side::Buy,
                    )),
                ),
                None,
            )
            .unwrap();
        kernel.run().unwrap();
        assert!(log.lock().unwrap().is_empty());
    }

    #[test]
    fn test_bar_event_does_not_fire_trade_callback() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut kernel = empty_kernel();
        kernel.add_host(Box::new(EventHost {
            log: log.clone(),
            submit_on_trade: false,
        }));
        kernel.enqueue_external(bar_closed(START), None).unwrap();
        kernel.run().unwrap();
        assert_eq!(log.lock().unwrap().as_slice(), ["bar"]);
    }

    #[test]
    fn test_order_and_fill_callbacks_reach_host() {
        use axon_core::event::fill::FillEvent;
        use axon_core::event::order::{OrderAction, OrderEvent};
        use axon_core::market::Trade;

        let log = Arc::new(Mutex::new(Vec::new()));
        let mut kernel = empty_kernel();
        kernel.add_host(Box::new(EventHost {
            log: log.clone(),
            submit_on_trade: false,
        }));

        kernel.queue.push(Event::Order(OrderEvent {
            seq: 0,
            timestamp: Timestamp::from_nanos(START),
            order_id: 42,
            action: OrderAction::Cancelled(42),
        }));
        kernel.queue.push(Event::Fill(FillEvent::new(
            0,
            Timestamp::from_nanos(START + 1),
            Trade::new(
                Timestamp::from_nanos(START + 1),
                Price::from_f64(101.0),
                Quantity::from_f64(5.0),
                42,
                0,
            ),
        )));
        kernel.run().unwrap();

        let entries = log.lock().unwrap();
        assert_eq!(entries.len(), 2, "{entries:?}");
        assert_eq!(entries[0], "order:42");
        assert_eq!(entries[1], "fill:101:5:42");
    }

    #[derive(Clone, Default)]
    struct FillViewsHost {
        fills: Arc<Mutex<Vec<FillEventView>>>,
    }

    impl StrategyHost for FillViewsHost {
        fn name(&self) -> &str {
            "fill-views"
        }

        fn on_event(&mut self, _ev: &BarClosedEvent<'_>, _ctx: &HostCtx) -> Vec<OrderIntent> {
            Vec::new()
        }

        fn on_fill(&mut self, ev: &FillEventView, _ctx: &HostCtx) -> Vec<OrderIntent> {
            self.fills.lock().unwrap().push(ev.clone());
            Vec::new()
        }
    }

    fn assert_ledger_fill_views(kernel: &Kernel, fills: &[FillEventView]) {
        assert_eq!(fills.len(), kernel.core.fills_len());
        let mut fill_ids = Vec::new();
        for fill in fills {
            assert_eq!(fill.instrument.as_ref(), Some(&btc()));
            assert_eq!(fill.side, Some(Side::Buy));
            assert!(fill.fill_id.is_some());
            fill_ids.push(fill.fill_id);
        }
        fill_ids.sort();
        fill_ids.dedup();
        assert_eq!(fill_ids.len(), fills.len(), "fill_id 必须唯一");
    }

    #[test]
    fn test_target_fill_is_notified_once_with_instrument_and_side() {
        let host = FillViewsHost::default();
        let mut kernel = Kernel::new(
            KernelConfig {
                initial_cash: 100_000.0,
                ..KernelConfig::default()
            },
            Box::new(BacktestSink::new()),
        );
        kernel.add_host(Box::new(TargetHost { ratio: 0.1 }));
        kernel.add_host(Box::new(host.clone()));

        kernel.enqueue_external(bar_closed(START), None).unwrap();
        kernel.run().unwrap();
        let fills = host.fills.lock().unwrap().clone();
        assert!(!fills.is_empty(), "目标调仓必须产生成交回调");
        assert_ledger_fill_views(&kernel, &fills);

        kernel.run().unwrap();
        let fills_after_second_run = host.fills.lock().unwrap().clone();
        assert_eq!(fills_after_second_run.len(), fills.len());
        assert_ledger_fill_views(&kernel, &fills_after_second_run);
    }

    #[test]
    fn test_explicit_submit_fill_is_notified_once() {
        let host = FillViewsHost::default();
        let mut kernel = Kernel::new(
            KernelConfig {
                initial_cash: 100_000.0,
                ..KernelConfig::default()
            },
            Box::new(BacktestSink::new()),
        );
        kernel.add_host(Box::new(EventHost {
            log: Arc::new(Mutex::new(Vec::new())),
            submit_on_trade: true,
        }));
        kernel.add_host(Box::new(host.clone()));
        // 空簿上的限价/市价买单没有对手盘；先挂一笔卖单提供流动性。
        let ask = axon_core::Order::spot(
            999,
            Symbol::from("BTC"),
            Symbol::from("USDT"),
            Side::Sell,
            axon_core::OrderType::Limit {
                price: Price::from_f64(100.0),
            },
            Quantity::from_f64(2.0),
            axon_core::TimeInForce::GTC,
        );
        kernel.core.push_event(Event::Order(axon_core::OrderEvent {
            seq: 0,
            timestamp: Timestamp::from_nanos(START),
            order_id: 999,
            action: axon_core::OrderAction::Submitted(ask),
        }));
        kernel.core.drain();
        kernel.enqueue_external(bar_closed(START), None).unwrap();
        kernel
            .enqueue_external(tick_event(START + 1), None)
            .unwrap();

        assert!(kernel.step().unwrap(), "先处理收盘价 bar");
        assert!(kernel.step().unwrap(), "再处理触发 Submit 的 tick");
        let fills = host.fills.lock().unwrap().clone();
        assert!(
            !fills.is_empty(),
            "on_trade 中的市价 Submit 必须产生成交回调：fills_len={}",
            kernel.core.fills_len()
        );
        assert_ledger_fill_views(&kernel, &fills);

        kernel.notify_ledger_fills().unwrap();
        assert_eq!(host.fills.lock().unwrap().len(), fills.len());
    }

    #[test]
    fn test_callback_intent_is_submitted_and_counted() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut kernel = Kernel::new(KernelConfig::default(), Box::new(BacktestSink::new()));
        kernel.add_host(Box::new(EventHost {
            log,
            submit_on_trade: true,
        }));

        kernel
            .enqueue_external(tick_event(START + 1), None)
            .unwrap();
        let result = kernel.run().unwrap();
        assert_eq!(result.orders_submitted, 1, "回调 Submit 必须计入总数");
    }

    /// on_fill 返回 SetTarget：只登记目标，finish_bar 前不得成交
    struct SetTargetOnFillHost;

    impl StrategyHost for SetTargetOnFillHost {
        fn name(&self) -> &str {
            "set-target-on-fill"
        }

        fn on_event(&mut self, _ev: &BarClosedEvent<'_>, _ctx: &HostCtx) -> Vec<OrderIntent> {
            Vec::new()
        }

        fn on_fill(&mut self, ev: &FillEventView, _ctx: &HostCtx) -> Vec<OrderIntent> {
            vec![OrderIntent::SetTarget {
                instrument_id: ev
                    .instrument_id
                    .clone()
                    .unwrap_or_else(|| btc().legacy_routing_id()),
                instrument: ev.instrument.clone().unwrap_or_else(btc),
                target_ratio: 0.5,
            }]
        }
    }

    #[test]
    fn test_callback_set_target_waits_for_finish_bar() {
        use axon_core::event::fill::FillEvent;
        use axon_core::market::Trade;

        let config = KernelConfig {
            initial_cash: 10_000.0,
            ..KernelConfig::default()
        };
        let mut kernel = Kernel::new(config, Box::new(BacktestSink::new()));
        kernel.add_host(Box::new(SetTargetOnFillHost));
        kernel.core.update_last_price(&btc(), 100.0);
        kernel.core.begin_bar_multi();

        kernel.queue.push(Event::Fill(FillEvent::new(
            0,
            Timestamp::from_nanos(START),
            Trade::new(
                Timestamp::from_nanos(START),
                Price::from_f64(100.0),
                Quantity::from_f64(1.0),
                1,
                0,
            ),
        )));
        // step 只处理这一条 Fill；回调登记 SetTarget，但不 rebalance
        assert!(kernel.step().unwrap());
        assert_eq!(
            kernel.core.get_position(&btc()),
            0.0,
            "finish_bar 前不得成交"
        );
        assert_eq!(kernel.lifecycle.orders_submitted(), 1);

        kernel.sink.finish_bar(&mut kernel.core).unwrap();
        kernel.core.drain();
        assert!(
            kernel.core.get_position(&btc()) > 0.0,
            "finish_bar 后目标应按既有语义落地"
        );
    }

    /// 回调链终止性：on_order/on_fill 即使返回意图，也不会自我递归。
    ///
    /// 使用 NullSink：submit 不产生派生事件，队列在有限步内排空。若未来回调
    /// 把每个派生事件再次同步派发，本测试会栈溢出或挂起（由测试超时兜底）。
    struct AlwaysIntentOnOrderHost;

    impl StrategyHost for AlwaysIntentOnOrderHost {
        fn name(&self) -> &str {
            "always-intent-on-order"
        }

        fn on_event(&mut self, _ev: &BarClosedEvent<'_>, _ctx: &HostCtx) -> Vec<OrderIntent> {
            Vec::new()
        }

        fn on_order(&mut self, ev: &OrderEventView, _ctx: &HostCtx) -> Vec<OrderIntent> {
            vec![OrderIntent::Cancel(ev.order_id)]
        }
    }

    #[test]
    fn test_order_callback_chain_terminates() {
        use axon_core::event::order::{OrderAction, OrderEvent};

        let mut kernel = empty_kernel();
        kernel.add_host(Box::new(AlwaysIntentOnOrderHost));
        kernel.queue.push(Event::Order(OrderEvent {
            seq: 0,
            timestamp: Timestamp::from_nanos(START),
            order_id: 7,
            action: OrderAction::Cancelled(7),
        }));
        // 有限步内排空；NullSink 对 Cancel 返回空事件
        kernel.run().unwrap();
        assert_eq!(kernel.lifecycle.orders_submitted(), 1);
    }

    /// I-1：paper Submit 即时成交后，下一次 tick 回调必须看到新持仓
    struct PositionAwareHost {
        seen: Arc<Mutex<Vec<f64>>>,
        submitted: bool,
    }

    impl StrategyHost for PositionAwareHost {
        fn name(&self) -> &str {
            "position-aware"
        }

        fn on_event(&mut self, _ev: &BarClosedEvent<'_>, _ctx: &HostCtx) -> Vec<OrderIntent> {
            Vec::new()
        }

        fn on_trade(&mut self, ev: &TradeEvent<'_>, ctx: &HostCtx) -> Vec<OrderIntent> {
            let position = ctx.position(ev.instrument_id).unwrap_or(0.0);
            self.seen.lock().unwrap().push(position);
            if !self.submitted {
                self.submitted = true;
                vec![OrderIntent::Submit(OrderSpec {
                    instrument_id: ev.instrument_id.to_string(),
                    instrument: ev.instrument.clone(),
                    side: Side::Buy,
                    quantity: Quantity::from_f64(1.0),
                    // 市价单确保在已播种的对手盘上立即成交（限价单的成交
                    // 取决于撮合价格条件，不是本测试的目标）。
                    price: None,
                })]
            } else {
                Vec::new()
            }
        }
    }

    #[test]
    fn test_callback_ctx_refreshed_after_immediate_fill() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let config = KernelConfig {
            initial_cash: 100_000.0,
            ..KernelConfig::default()
        };
        let mut kernel = Kernel::new(config, Box::new(BacktestSink::new()));
        kernel.add_host(Box::new(PositionAwareHost {
            seen: seen.clone(),
            submitted: false,
        }));
        // 提供对手盘，使 Submit 立即成交
        kernel.core.update_last_price(&btc(), 100.0);
        kernel.core.begin_bar_multi();
        kernel.queue.push(tick_event(START + 1));
        kernel.queue.push(tick_event(START + 2));
        kernel.run().unwrap();

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert_eq!(seen[0], 0.0, "第一笔回调前空仓");
        assert!(seen[1] > 0.0, "第二笔回调必须看到成交后的持仓：{seen:?}");
    }

    #[test]
    fn test_callback_sees_latest_tick_price_from_paper_sink() {
        struct PriceAwareHost;
        impl StrategyHost for PriceAwareHost {
            fn name(&self) -> &str {
                "price-aware"
            }
            fn on_event(&mut self, _ev: &BarClosedEvent<'_>, _ctx: &HostCtx) -> Vec<OrderIntent> {
                Vec::new()
            }
            fn on_trade(&mut self, ev: &TradeEvent<'_>, ctx: &HostCtx) -> Vec<OrderIntent> {
                let price = ctx.price(ev.instrument_id).unwrap_or(0.0);
                assert_eq!(price, 200.0, "回调必须看到 sink 的实时 tick 价");
                Vec::new()
            }
        }

        let mut kernel = Kernel::new(KernelConfig::default(), Box::new(PaperSink::new()));
        kernel.add_host(Box::new(PriceAwareHost));
        // 先建立 active/bar 价 100，再由带 instrument 的 tick 更新为 200
        kernel.queue.push(bar_closed(START));
        kernel.queue.push(attributed_market(
            START + 1,
            MarketDataPayload::Tick(Tick::new(
                Timestamp::from_nanos(START + 1),
                Price::from_f64(200.0),
                Quantity::from_f64(1.0),
                Side::Buy,
            )),
        ));
        kernel.run().unwrap();
    }

    #[test]
    fn test_order_callbacks_suppressed_during_replay() {
        use axon_core::event::order::{OrderAction, OrderEvent};

        let log = Arc::new(Mutex::new(Vec::new()));
        let mut kernel = empty_kernel();
        kernel.add_host(Box::new(EventHost {
            log: log.clone(),
            submit_on_trade: false,
        }));
        kernel.replaying = true;
        kernel.queue.push(Event::Order(OrderEvent {
            seq: 0,
            timestamp: Timestamp::from_nanos(START),
            order_id: 9,
            action: OrderAction::Cancelled(9),
        }));
        kernel.run().unwrap();
        assert!(log.lock().unwrap().is_empty(), "重演期不得触发订单策略回调");
        assert_eq!(kernel.lifecycle.orders_submitted(), 0);
    }
}
