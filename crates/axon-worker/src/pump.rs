//! 实时数据泵：交易所 WS 消息 → 内核事件
//!
//! 回测路径由 `axon_kernel::build_frames` 直接灌 `BarClosed`，paper / live 则
//! 把 `WsMessage` 泵成同一套事件（设计文档 5 章的装配矩阵）。本模块负责三件事：
//!
//! 1. **格式转换**：`Kline` → 收市 `BarClosed`（未收市只更新进行中 bar），
//!    `Trade` → `Tick`，`Depth` → `OrderBookSnapshot`，`OrderUpdate` → 系统事件；
//! 2. **去重**：沿用 `axon-kernel` `BarAggregator` 的 `(instrument, interval, bar.timestamp)` 去重；
//! 3. **缺口检测**：同一 `(instrument, interval)` 的 bar 起始时间跳过一个整周期
//!    以上时记一条 [`Gap`]，供上层断线后调 `fetch_ohlcv` 补齐。
//!
//! # 时间戳契约
//!
//! `WsMessage::Kline.timestamp_ms` 必须是 **bar 的起始时间**（交易所 `k.t`），
//! 不是消息接收时间：去重、缺口检测、收市时刻推导都以它为准。
//!
//! # 边界
//!
//! - `OrderUpdate` 先原样转成 `Event::System`，M5 接入 OMS 后再细化为
//!   `Event::Order` / `Event::Fill`；
//! - `Ticker` / `Ping` / `Pong` 不产生事件（paper 的报价由 `Trade` / `Depth` 驱动）；
//! - 品种解析口径由构造参数决定：缺省现货（`BTCUSDT` → `BTC/USDT`），
//!   live 跑永续时用 `with_instrument_mode` 传 `InstrumentMode::Swap`。

use std::collections::{HashMap, HashSet};

use axon_core::{
    Bar, Event, Instrument, MarketDataEvent, MarketDataPayload, OrderBookLevel, OrderBookSnapshot,
    Price, Quantity, Side, SystemAction, SystemEvent, Tick, Timestamp,
};
use axon_exchange::types::{Kline, Side as WsSide, Symbol as ExchangeSymbol, WsMessage};
use axon_kernel::{BarAggregator, InstrumentMode, QualityReport, interval_to_nanos};
use tokio::sync::mpsc;

use crate::backtest::instrument_key_for;

/// 一次排空的产物
#[derive(Debug, Default)]
pub struct KernelPumpBatch {
    /// 需要入队的市场 / 系统事件（`seq` 已按到达顺序重编号）
    pub events: Vec<Event>,
    /// 被去重丢弃的重复收市 bar 数
    pub skipped_duplicates: usize,
}

/// 断线补齐所需的缺口区间（半开 `[start, end)`）
///
/// `start` 是第一个缺失 bar 的起始时间，`end` 是缺口之后第一根已恢复 bar 的
/// 起始时间。上层按这两个边界调 `fetch_ohlcv` 补历史即可。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gap {
    /// 统一身份；交易所 raw symbol 由驱动的路由表保存。
    pub instrument_id: String,
    /// 缺口品种规格（仅用于日志/兼容观察）。
    pub instrument: Instrument,
    /// K 线周期（`"1m"` / `"15m"` / …）
    pub interval: String,
    /// 缺口起点（缺失的第一根 bar 的起始时间）
    pub start: Timestamp,
    /// 缺口终点（恢复后的第一根 bar 的起始时间）
    pub end: Timestamp,
}

/// 把交易所 WS 消息泵成内核事件的实时数据泵
pub struct KernelPump {
    rx: mpsc::Receiver<WsMessage>,
    aggregator: BarAggregator,
    /// 品种解析口径：缺省 Spot，live 永续传 Swap（`with_instrument_mode`）
    instrument_mode: InstrumentMode,
    /// raw symbol → `(instrument_id, Instrument)`；空表走旧 Rust 解析路径。
    instrument_routes: HashMap<String, (String, Instrument)>,
    /// 每个 `(instrument_id, interval)` 已见到的最新 bar 起始时间（缺口检测用）
    last_bar_start: HashMap<(String, String), i64>,
    /// 缺口补灌时回灌 bar 的起始时间记录（按 `(instrument_id, interval)` 分组）。
    /// 判缺口覆盖不用聚合器的 seen：它每 key 只保留最近 16 根，长缺口会丢记录；
    /// 这里自建全集，settle 后按剩余缺口窗口剪枝
    replayed: HashMap<(String, String), HashSet<i64>>,
    gaps: Vec<Gap>,
    next_seq: u64,
    /// OHLC 非法被丢弃的收市 kline 数（实时路径宽容降级，历史路径不经过这里）
    ohlc_rejected: u64,
    /// 是否把 WS Kline 转成 BarClosed。QuantCell paper 保留 REST 收市 K 线
    /// 作为唯一决策来源，gateway 只负责逐笔/簿时必须关闭，避免重复 on_bar。
    accept_klines: bool,
}

impl KernelPump {
    /// 用交易所行情 channel 的接收端创建泵（缺省按现货解析品种）
    pub fn new(rx: mpsc::Receiver<WsMessage>) -> Self {
        Self::with_instrument_mode(rx, InstrumentMode::Spot)
    }

    /// 指定品种解析口径创建泵：live 永续链路传 `InstrumentMode::Swap`，
    /// 让泵产出的 bar 与内核屏障 / LiveSink 的 Swap 品种一致
    pub fn with_instrument_mode(
        rx: mpsc::Receiver<WsMessage>,
        instrument_mode: InstrumentMode,
    ) -> Self {
        Self {
            rx,
            aggregator: BarAggregator::new(),
            instrument_mode,
            instrument_routes: HashMap::new(),
            last_bar_start: HashMap::new(),
            replayed: HashMap::new(),
            gaps: Vec::new(),
            next_seq: 0,
            ohlc_rejected: 0,
            accept_klines: true,
        }
    }

    /// 注入本会话 raw symbol → 完整 ID/规格的显式路由。
    pub fn with_instrument_routes(
        mut self,
        routes: impl IntoIterator<Item = (String, Instrument, String)>,
    ) -> Self {
        self.instrument_routes = routes
            .into_iter()
            .map(|(instrument_id, instrument, raw)| (raw, (instrument_id, instrument)))
            .collect();
        self
    }

    /// 优先使用显式身份；旧 Rust 调用没有路由表时才按 mode 构造 legacy ID。
    fn resolve_instrument(&self, raw_symbol: &str) -> (String, Instrument) {
        if let Some((id, instrument)) = self.instrument_routes.get(raw_symbol) {
            return (id.clone(), instrument.clone());
        }
        let instrument = self
            .instrument_mode
            .instrument(&instrument_key_for(raw_symbol));
        let id = instrument.legacy_routing_id();
        (id, instrument)
    }

    /// paper 的 REST 灌 bar 模式下关闭 WS Kline；缺口检测也随之一并停用。
    pub fn set_accept_klines(&mut self, accept: bool) {
        self.accept_klines = accept;
    }

    /// 非阻塞排空：把当前可读消息转成事件
    ///
    /// 返回的 `events` 由调用方通过 `Kernel::enqueue_external` 入队（行情是外部
    /// 输入，必须进 journal）；`skipped_duplicates` 只是观测指标，不影响决策。
    pub fn drain(&mut self) -> KernelPumpBatch {
        let mut batch = KernelPumpBatch::default();
        while let Ok(msg) = self.rx.try_recv() {
            let events = match msg {
                WsMessage::Kline(kline) if self.accept_klines => {
                    self.on_kline(&kline, &mut batch.skipped_duplicates)
                }
                WsMessage::Kline(_) => Vec::new(),
                WsMessage::Trade(trade) => {
                    // 交易所逐笔成交自带 symbol：解析后随事件携带，策略回调
                    // 不再依赖"最近一根 bar"猜测品种。解析失败则丢弃并告警。
                    let (instrument_id, instrument) = self.resolve_instrument(&trade.symbol.0);
                    if instrument.base().as_str().is_empty()
                        || instrument.quote().as_str().is_empty()
                    {
                        tracing::warn!(symbol = %trade.symbol, "kernel pump: 无法解析交易对，丢弃 trade");
                        Vec::new()
                    } else {
                        vec![Event::MarketData(MarketDataEvent::with_instrument_id(
                            0,
                            nanos(trade.timestamp_ms),
                            instrument_id,
                            instrument,
                            MarketDataPayload::Tick(Tick::new(
                                nanos(trade.timestamp_ms),
                                Price::from_f64(trade.price.as_f64()),
                                Quantity::from_f64(trade.quantity.as_f64()),
                                match trade.side {
                                    WsSide::Buy => Side::Buy,
                                    WsSide::Sell => Side::Sell,
                                },
                            )),
                        ))]
                    }
                }
                WsMessage::Depth(depth) => self.on_depth(&depth),
                WsMessage::OrderUpdate(update) => {
                    // TODO(M5): 细化成 Event::Order / Event::Fill —— 需要 OMS
                    // 订单簿记与「交易所 order_id ↔ 内核 order_id」映射，M4 先
                    // 原样保留为系统事件，保证回报不丢。
                    let value = serde_json::json!({
                        "order_id": update.order_id,
                        "client_order_id": update.client_order_id.to_string(),
                        "status": update.status,
                        "filled_qty": update.filled_qty.to_string(),
                        "avg_price": update.avg_price.map(|price| price.to_string()),
                    });
                    vec![Event::System(SystemEvent::new(
                        0,
                        nanos(update.timestamp_ms),
                        SystemAction::Custom {
                            key: "exchange_order_update".to_string(),
                            value: value.to_string(),
                        },
                    ))]
                }
                // Ticker 只反映 24h 统计，不构成逐笔报价；Ping / Pong 是链路保活
                WsMessage::Ticker(_) | WsMessage::Ping | WsMessage::Pong => Vec::new(),
            };
            batch.events.extend(events);
        }

        self.renumber(&mut batch.events);
        batch
    }

    /// 断线补齐所需的缺口区间（按发现顺序累积）
    pub fn gaps(&self) -> &[Gap] {
        &self.gaps
    }

    /// 累计数据质量计数（本泵拒收的 OHLC 非法 bar + 聚合器侧负量 / 漏判计数）
    ///
    /// 纯观测口：不改变事件流。装配方（`LiveDriver` / `PaperDriver`）把它推给
    /// `Kernel::set_quality_report`，随 `KernelResult` 上浮并落 quality 侧车。
    pub fn quality(&self) -> QualityReport {
        QualityReport {
            ohlc_rejected: self.ohlc_rejected,
            invalid_qty_dropped: self.aggregator.invalid_qty_dropped(),
            duplicates_missed: self.aggregator.duplicates_missed(),
        }
    }

    /// 按到达顺序重编号事件的 seq（`drain` 与 `replay_bars` 共用）
    fn renumber(&mut self, events: &mut [Event]) {
        for event in events {
            match event {
                Event::MarketData(md) => {
                    md.seq = self.next_seq;
                    self.next_seq += 1;
                }
                Event::System(sys) => {
                    sys.seq = self.next_seq;
                    self.next_seq += 1;
                }
                _ => {}
            }
        }
    }

    /// 断线补齐：把 `fetch_ohlcv` 拉回的历史 bar 灌回同一条事件管道
    ///
    /// 走与实时 kline 相同的聚合 / 去重 / OHLC 门路径（重复 bar 只计数不重放，
    /// 脏 bar 丢弃 + 计数且不打断补灌循环）；事件按补灌到达顺序重编号，随缺口
    /// 一并清除后由调用方 `enqueue_external` 进内核（与 `drain` 的下游约定一致）。
    /// 事件时间戳是收市时刻，EventQueue 会把它们排到正确的历史位置，调用方无需
    /// 关心补灌顺序与实时 bar 的交错。
    pub fn replay_bars(
        &mut self,
        symbol: &ExchangeSymbol,
        interval: &str,
        bars: &[Bar],
    ) -> KernelPumpBatch {
        let mut batch = KernelPumpBatch::default();
        let (instrument_id, instrument) = self.resolve_instrument(&symbol.0);
        if instrument.base().as_str().is_empty() || instrument.quote().as_str().is_empty() {
            tracing::warn!(symbol = %symbol.0, "kernel pump: 无法解析交易对，丢弃补灌 bar");
            return batch;
        }
        let key = (instrument_id.clone(), interval.to_string());
        {
            // 先记录全量「回灌存在」（含将被去重的重复 bar）：重复 = 此前已处理
            // = 不缺，settle 靠这份完整集合判定缺口覆盖。块作用域结束借用，
            // 后面才能调 track_closed 等 &mut self 方法
            let seen = self.replayed.entry(key).or_default();
            seen.extend(bars.iter().map(|bar| bar.timestamp.nanos));
        }
        let mut events = Vec::with_capacity(bars.len());
        for bar in bars {
            // REST 补灌与实时 WS 走同一个 OHLC 门：脏 bar 丢弃 + 计数，补灌循环
            // 继续下一根（不中断缺口处理）。来源字段区分实时 / 补灌。
            if !self.gate_bar(bar, symbol.0.as_str(), "rest_backfill") {
                continue;
            }
            // 与实时路径同一判重来源（BarAggregator），重复补灌只计数
            if self.aggregator.is_duplicate_for_id(&(
                instrument_id.clone(),
                interval.to_string(),
                bar.timestamp.nanos,
            )) {
                batch.skipped_duplicates += 1;
                continue;
            }
            let bar_events = self.aggregator.observe_kline_for_id(
                &instrument_id,
                &instrument,
                interval,
                *bar,
                true,
                bar.timestamp,
            );
            self.track_closed(&bar_events);
            events.extend(bar_events);
        }
        self.renumber(&mut events);
        batch.events = events;
        self.settle_gaps(&instrument_id, interval);
        batch
    }

    /// 结算缺口：按补灌记录清掉已完全覆盖的缺口，并剪枝补灌时间戳集合
    ///
    /// 覆盖判定 = 缺口区间 `[start, end)` 内每个整周期时间戳都出现在补灌记录里；
    /// 空区间（`end <= start`）显式拒绝——`Range::step_by` 对空区间恒返回 true，
    /// 会把病态缺口误判成已补齐。
    fn settle_gaps(&mut self, instrument_id: &str, interval: &str) {
        let Some(interval_ns) = interval_to_nanos(interval) else {
            return;
        };
        let key = (instrument_id.to_string(), interval.to_string());
        let old_gaps = std::mem::take(&mut self.gaps);
        let mut kept = Vec::with_capacity(old_gaps.len());
        {
            let seen = self.replayed.get(&key);
            for gap in old_gaps {
                let covered = gap.instrument_id == instrument_id
                    && gap.interval == interval
                    && seen.is_some_and(|set| {
                        gap.end.nanos > gap.start.nanos
                            && (gap.start.nanos..gap.end.nanos)
                                .step_by(interval_ns as usize)
                                .all(|ts| set.contains(&ts))
                    });
                if !covered {
                    kept.push(gap);
                }
            }
        }
        self.gaps = kept;
        // 剪枝：补灌记录只保留仍落在剩余缺口窗口内的时间戳，防无界增长
        let windows: Vec<(i64, i64)> = self
            .gaps
            .iter()
            .filter(|gap| gap.instrument_id == instrument_id && gap.interval == interval)
            .map(|gap| (gap.start.nanos, gap.end.nanos))
            .collect();
        if let Some(seen) = self.replayed.get_mut(&key) {
            seen.retain(|ts| windows.iter().any(|&(lo, hi)| lo <= *ts && *ts < hi));
        }
        if self.replayed.get(&key).is_some_and(|set| set.is_empty()) {
            self.replayed.remove(&key);
        }
    }

    /// 统一 OHLC 门（实时 WS 与 REST 补灌共用）
    ///
    /// 违例只旁路丢弃：`tracing::warn!` + `ohlc_rejected += 1` + 返回 false，
    /// 调用方据此跳过该 bar 并继续处理后续数据。`source` 区分 `"ws"` /
    /// `"rest_backfill"`，便于排障时分辨脏数据来自实时流还是断线补灌。
    fn gate_bar(&mut self, bar: &Bar, symbol: &str, source: &'static str) -> bool {
        if let Err(e) = bar.validate_ohlc() {
            self.ohlc_rejected += 1;
            tracing::warn!(
                symbol,
                source,
                timestamp = bar.timestamp.nanos,
                open = bar.open.as_f64(),
                high = bar.high.as_f64(),
                low = bar.low.as_f64(),
                close = bar.close.as_f64(),
                error = %e,
                "kernel pump: OHLC 非法，丢弃 bar"
            );
            return false;
        }
        true
    }

    /// 单条 kline：未收市只更新聚合器，收市产出 `BarClosed` 并做缺口检测
    fn on_kline(&mut self, kline: &Kline, skipped_duplicates: &mut usize) -> Vec<Event> {
        // 先按交易所原始写法归一化成带分隔符的 key（复用 `instrument_key_for`，
        // 与上游 Python 的 `_normalize_symbol` 同口径），再按构造口径解析成
        // Spot / Swap 品种——live 永续的屏障与账务都按 Swap instrument 走。
        let (instrument_id, instrument) = self.resolve_instrument(&kline.symbol.0);
        if instrument.base().as_str().is_empty() || instrument.quote().as_str().is_empty() {
            tracing::warn!(
                symbol = %kline.symbol,
                "kernel pump: 无法解析交易对，丢弃 kline"
            );
            return Vec::new();
        }
        let bar = Bar {
            timestamp: nanos(kline.timestamp_ms),
            open: Price::from_f64(kline.open.as_f64()),
            high: Price::from_f64(kline.high.as_f64()),
            low: Price::from_f64(kline.low.as_f64()),
            close: Price::from_f64(kline.close.as_f64()),
            volume: Quantity::from_f64(kline.volume.as_f64()),
        };
        // 实时路径的 OHLC 门：与历史路径（fail-fast）分层——脏 bar 只丢弃并
        // 旁路告警 + 计数，主回路照常处理后续 bar。与 REST 补灌共用 `gate_bar`，
        // 不让单根脏数据打挂实时链路。
        if !self.gate_bar(&bar, kline.symbol.0.as_str(), "ws") {
            return Vec::new();
        }
        if kline.is_closed
            && self.aggregator.is_duplicate_for_id(&(
                instrument_id.clone(),
                kline.interval.clone(),
                bar.timestamp.nanos,
            ))
        {
            *skipped_duplicates += 1;
            return Vec::new();
        }

        let events = self.aggregator.observe_kline_for_id(
            &instrument_id,
            &instrument,
            &kline.interval,
            bar,
            kline.is_closed,
            nanos(kline.timestamp_ms),
        );
        self.track_closed(&events);
        events
    }

    /// 单条深度快照：转成 `OrderBookSnapshot` 事件，绝不伪造 bar
    fn on_depth(&mut self, depth: &axon_exchange::types::DepthSnapshot) -> Vec<Event> {
        if depth.bids.is_empty() || depth.asks.is_empty() {
            tracing::debug!(symbol = %depth.symbol, "kernel pump: 盘口单边为空，跳过");
            return Vec::new();
        }
        let (instrument_id, instrument) = self.resolve_instrument(&depth.symbol.0);
        if instrument.base().as_str().is_empty() || instrument.quote().as_str().is_empty() {
            tracing::warn!(symbol = %depth.symbol, "kernel pump: 无法解析交易对，丢弃 depth");
            return Vec::new();
        }
        // 交易所给出的 bids 降序 / asks 升序与 `OrderBookSnapshot` 契约一致，不重排
        let bids = depth
            .bids
            .iter()
            .map(|(price, quantity)| {
                OrderBookLevel::new(
                    Price::from_f64(price.as_f64()),
                    Quantity::from_f64(quantity.as_f64()),
                )
            })
            .collect();
        let asks = depth
            .asks
            .iter()
            .map(|(price, quantity)| {
                OrderBookLevel::new(
                    Price::from_f64(price.as_f64()),
                    Quantity::from_f64(quantity.as_f64()),
                )
            })
            .collect();
        vec![Event::MarketData(MarketDataEvent::with_instrument_id(
            0,
            nanos(depth.timestamp_ms),
            instrument_id,
            instrument,
            MarketDataPayload::OrderBookSnapshot(OrderBookSnapshot {
                timestamp: nanos(depth.timestamp_ms),
                bids,
                asks,
            }),
        ))]
    }

    /// 用已产出的收市事件更新「每个 `(instrument, interval)` 的最新 bar 起点」
    ///
    /// 跳过一个整周期以上即记缺口。`Some(prev)` 且新 bar 不比 `prev` 新时不动
    /// （乱序补发不产生负向缺口，也不会把水位往回拉）。
    fn track_closed(&mut self, events: &[Event]) {
        for event in events {
            let Event::MarketData(md) = event else {
                continue;
            };
            let MarketDataPayload::BarClosed {
                instrument,
                interval,
                bar,
            } = &md.payload
            else {
                continue;
            };
            let Some(interval_ns) = interval_to_nanos(interval) else {
                continue;
            };
            let instrument_id = md
                .instrument_id
                .clone()
                .unwrap_or_else(|| instrument.legacy_routing_id());
            let key = (instrument_id.clone(), interval.clone());
            let start = bar.timestamp.nanos;
            match self.last_bar_start.get(&key).copied() {
                Some(prev) if start > prev + interval_ns => {
                    self.gaps.push(Gap {
                        instrument_id,
                        instrument: instrument.clone(),
                        interval: interval.clone(),
                        start: Timestamp::from_nanos(prev + interval_ns),
                        end: bar.timestamp,
                    });
                    self.last_bar_start.insert(key, start);
                }
                Some(prev) if start > prev => {
                    self.last_bar_start.insert(key, start);
                }
                Some(_) => {}
                None => {
                    self.last_bar_start.insert(key, start);
                }
            }
        }
    }
}

/// 交易所毫秒时间戳 → 纳秒 `Timestamp`
///
/// exchange types 中立化后契约是 `i64` 毫秒：不再构造成 DateTime，直接按
/// 1e6 提升为纳秒（毫秒精度即 wire 原始精度）。
fn nanos(ts_ms: i64) -> Timestamp {
    Timestamp::from_nanos(ts_ms * 1_000_000)
}

#[cfg(test)]
mod tests {
    use axon_core::types::{SpotInstrument, SwapSettle, Symbol};

    use super::*;

    const MIN_MS: i64 = 60_000;
    const MIN_NS: i64 = 60_000_000_000;

    fn pump_channel() -> (mpsc::Sender<WsMessage>, KernelPump) {
        let (tx, rx) = mpsc::channel(8);
        (tx, KernelPump::new(rx))
    }

    #[test]
    fn test_ignore_ws_klines_disables_bars_and_gaps() {
        let (tx, rx) = mpsc::channel(8);
        let mut pump = KernelPump::new(rx);
        pump.set_accept_klines(false);

        // 乱序/缺一根的 Kline 序列在默认模式会产生 BarClosed 与 gap；
        // 仅行情模式必须整类忽略，不能触发 REST 缺口补灌。
        for start_ms in [0, 2 * MIN_MS] {
            tx.try_send(kline(start_ms, true)).expect("channel 足够");
        }
        let batch = pump.drain();
        assert!(batch.events.is_empty(), "WS Kline 不得进入内核事件队列");
        assert_eq!(batch.skipped_duplicates, 0);
        assert!(pump.gaps().is_empty(), "忽略 Kline 时不得检测缺口");
    }

    fn btc() -> Instrument {
        Instrument::Spot(SpotInstrument {
            base: Symbol::from("BTC"),
            quote: Symbol::from("USDT"),
        })
    }

    /// 用交易所原始 JSON 形状构造消息（同时验证 serde 契约）
    fn kline(start_ms: i64, is_closed: bool) -> WsMessage {
        serde_json::from_value(serde_json::json!({
            "type": "Kline",
            "data": {
                "symbol": "BTCUSDT",
                "interval": "1m",
                "open": "100.0",
                "high": "101.0",
                "low": "99.0",
                "close": "100.5",
                "volume": "10.0",
                "timestamp_ms": start_ms,
                "is_closed": is_closed,
            }
        }))
        .expect("Kline 消息应能反序列化")
    }

    /// 指定 OHLC 的收市 kline（脏数据矩阵用；量固定 10.0）
    fn kline_ohlc(start_ms: i64, open: f64, high: f64, low: f64, close: f64) -> WsMessage {
        serde_json::from_value(serde_json::json!({
            "type": "Kline",
            "data": {
                "symbol": "BTCUSDT",
                "interval": "1m",
                "open": open.to_string(),
                "high": high.to_string(),
                "low": low.to_string(),
                "close": close.to_string(),
                "volume": "10.0",
                "timestamp_ms": start_ms,
                "is_closed": true,
            }
        }))
        .expect("Kline 消息应能反序列化")
    }

    // ── C6：实时路径 OHLC 门（宽容降级：丢弃 + 计数，不打断主回路）──

    /// 五类 OHLC 违例都只丢旁路并计数，后续正常 bar 不受牵连
    #[test]
    fn test_invalid_ohlc_kline_is_dropped_and_counted() {
        let (tx, mut pump) = pump_channel();
        let cases = [
            (100.0, 99.0, 101.0, 100.0), // high < low
            (102.0, 101.0, 99.0, 100.0), // open > high
            (100.0, 101.0, 99.0, 102.0), // close > high
            (98.0, 101.0, 99.0, 100.0),  // open < low
            (100.0, 101.0, 99.0, 98.0),  // close < low
        ];
        for (i, (open, high, low, close)) in cases.iter().enumerate() {
            tx.try_send(kline_ohlc(i as i64 * MIN_MS, *open, *high, *low, *close))
                .expect("channel 容量足够");
        }
        // 脏 bar 之后紧跟一根干净 bar：实时路径不丢正常 bar
        tx.try_send(kline(6 * MIN_MS, true))
            .expect("channel 容量足够");

        let batch = pump.drain();
        assert_eq!(batch.events.len(), 1, "五根脏 bar 全丢，只放行干净 bar");
        assert_eq!(
            batch.events[0].timestamp().nanos,
            7 * MIN_NS,
            "干净 bar 的事件时间戳仍是收市时刻"
        );

        let quality = pump.quality();
        assert_eq!(quality.ohlc_rejected, 5, "五类违例各计一次");
        assert_eq!(quality.invalid_qty_dropped, 0);
        assert_eq!(quality.duplicates_missed, 0);
    }

    /// 干净输入的报告为零（不产生假阳性计数）
    #[test]
    fn test_clean_klines_report_clean_quality() {
        let (tx, mut pump) = pump_channel();
        for i in 0..3 {
            tx.try_send(kline(i * MIN_MS, true))
                .expect("channel 容量足够");
        }

        let batch = pump.drain();
        assert_eq!(batch.events.len(), 3);
        assert!(
            pump.quality().is_clean(),
            "干净输入必须全 0: {:?}",
            pump.quality()
        );
    }

    /// 乱序 / 窗口内重复不是 OHLC 拒收：沿用既有语义（放行 + skipped 计数）
    #[test]
    fn test_out_of_order_and_duplicate_bars_are_not_ohlc_rejections() {
        let (tx, mut pump) = pump_channel();
        tx.try_send(kline(2 * MIN_MS, true))
            .expect("channel 容量足够");
        tx.try_send(kline(0, true)).expect("channel 容量足够"); // 乱序补发
        tx.try_send(kline(2 * MIN_MS, true))
            .expect("channel 容量足够"); // 窗口内重复

        let batch = pump.drain();
        assert_eq!(batch.events.len(), 2, "乱序 bar 照旧放行，重复 bar 丢弃");
        assert_eq!(batch.skipped_duplicates, 1);
        let quality = pump.quality();
        assert_eq!(quality.ohlc_rejected, 0, "乱序/重复不是 OHLC 违例");
        assert_eq!(
            quality.duplicates_missed, 1,
            "水位线之下的迟到 bar 计入漏判"
        );
    }

    #[test]
    fn test_duplicate_bar_is_dropped_and_counted() {
        let (tx, mut pump) = pump_channel();
        tx.try_send(kline(0, true)).expect("channel 容量足够");
        tx.try_send(kline(0, true)).expect("channel 容量足够");

        let batch = pump.drain();
        assert_eq!(batch.events.len(), 1, "重复收市 bar 只能放行一次");
        assert_eq!(batch.skipped_duplicates, 1);
    }

    #[test]
    fn test_missing_period_is_recorded_as_gap() {
        let (tx, mut pump) = pump_channel();
        tx.try_send(kline(0, true)).expect("channel 容量足够");
        // 跳过 00:01 整根 bar，直接到 00:02
        tx.try_send(kline(2 * MIN_MS, true))
            .expect("channel 容量足够");

        let batch = pump.drain();
        assert_eq!(batch.events.len(), 2);
        assert_eq!(
            pump.gaps(),
            &[Gap {
                instrument_id: btc().legacy_routing_id(),
                instrument: btc(),
                interval: "1m".to_string(),
                start: Timestamp::from_nanos(MIN_NS),
                end: Timestamp::from_nanos(2 * MIN_NS),
            }],
            "缺一根 1m bar 必须记一条缺口"
        );
    }

    /// 构造内核 Bar（`replay_bars` 入参形状，非 WS JSON；价格主体随意，去重 /
    /// 缺口检测只用时间戳）
    fn bar(start_ns: i64, close: f64) -> Bar {
        Bar {
            timestamp: Timestamp::from_nanos(start_ns),
            open: Price::from_f64(100.0),
            high: Price::from_f64(101.0),
            low: Price::from_f64(99.0),
            close: Price::from_f64(close),
            volume: Quantity::from_f64(10.0),
        }
    }

    fn replay_btc(pump: &mut KernelPump, bars: &[Bar]) -> KernelPumpBatch {
        pump.replay_bars(&ExchangeSymbol("BTCUSDT".to_string()), "1m", bars)
    }

    #[test]
    fn test_replay_backfills_gap_once_and_dedups_on_repeat() {
        let (tx, mut pump) = pump_channel();
        tx.try_send(kline(0, true)).expect("channel 容量足够");
        tx.try_send(kline(2 * MIN_MS, true))
            .expect("channel 容量足够");
        pump.drain();
        assert_eq!(pump.gaps().len(), 1, "铺垫：缺 00:01 应记一条缺口");

        // 补灌缺失的 00:01：缺口收敛
        let batch = replay_btc(&mut pump, &[bar(MIN_NS, 100.5)]);
        assert_eq!(batch.events.len(), 1);
        assert_eq!(batch.skipped_duplicates, 0);
        assert!(pump.gaps().is_empty(), "补齐后缺口必须清除");

        // 同一根 bar 二次回灌：去重丢弃、不产事件、也不重开缺口
        let batch = replay_btc(&mut pump, &[bar(MIN_NS, 100.5)]);
        assert!(batch.events.is_empty(), "重复补灌只应记 skipped: {batch:?}");
        assert_eq!(batch.skipped_duplicates, 1);
        assert!(pump.gaps().is_empty());
    }

    #[test]
    fn test_gap_survives_until_fully_covered() {
        let (tx, mut pump) = pump_channel();
        tx.try_send(kline(0, true)).expect("channel 容量足够");
        // 缺 00:01、00:02 两根，直接到 00:03
        tx.try_send(kline(3 * MIN_MS, true))
            .expect("channel 容量足够");
        pump.drain();
        assert_eq!(pump.gaps().len(), 1);

        // 只补 00:01：区间 [00:01, 00:03) 未全覆盖，缺口必须保留（防漏灌误清）
        let batch = replay_btc(&mut pump, &[bar(MIN_NS, 100.5)]);
        assert_eq!(batch.events.len(), 1);
        assert_eq!(pump.gaps().len(), 1, "缺口未补齐不能清除");

        // 补 00:02：全覆盖，缺口清除（00:01 已注册进聚合器，本次只产 1 事件）
        let batch = replay_btc(&mut pump, &[bar(2 * MIN_NS, 100.5)]);
        assert_eq!(batch.events.len(), 1);
        assert_eq!(batch.skipped_duplicates, 0);
        assert!(pump.gaps().is_empty());
    }

    /// REST 补灌同样过 OHLC 门：脏 bar 丢弃+计数，循环继续灌后续干净 bar
    #[test]
    fn test_replay_bars_rejects_invalid_ohlc_and_continues() {
        let (_tx, mut pump) = pump_channel();
        let dirty = Bar {
            timestamp: Timestamp::from_nanos(MIN_NS),
            open: Price::from_f64(100.0),
            high: Price::from_f64(90.0), // 非法：high < low
            low: Price::from_f64(99.0),
            close: Price::from_f64(100.0),
            volume: Quantity::from_f64(10.0),
        };
        let batch = replay_btc(&mut pump, &[dirty, bar(2 * MIN_NS, 100.5)]);
        assert_eq!(batch.events.len(), 1, "脏 bar 丢弃，干净 bar 必须继续放行");
        let quality = pump.quality();
        assert_eq!(quality.ohlc_rejected, 1, "补灌脏 bar 也必须计数");
        assert_eq!(batch.skipped_duplicates, 0);
    }

    #[test]
    fn test_closed_kline_event_ts_is_close_time() {
        let (tx, mut pump) = pump_channel();
        tx.try_send(kline(0, true)).expect("channel 容量足够");

        let batch = pump.drain();
        assert_eq!(batch.events.len(), 1);
        let Event::MarketData(md) = &batch.events[0] else {
            panic!("Kline 必须转成市场数据事件");
        };
        assert_eq!(md.timestamp.nanos, MIN_NS, "事件 ts 必须是收市时刻");
        let MarketDataPayload::BarClosed {
            instrument, bar, ..
        } = &md.payload
        else {
            panic!("必须是 BarClosed");
        };
        assert_eq!(instrument, &btc(), "BTCUSDT 必须归一化成 BTC/USDT");
        assert_eq!(bar.timestamp.nanos, 0, "bar.timestamp 仍是起始时间");
    }

    #[test]
    fn test_swap_mode_resolves_swap_instrument() {
        let (tx, rx) = mpsc::channel(8);
        let mut pump = KernelPump::with_instrument_mode(
            rx,
            InstrumentMode::Swap {
                settle: SwapSettle::UsdMargin,
                contract_size: 1.0,
            },
        );
        tx.try_send(kline(0, true)).expect("channel 容量足够");

        let batch = pump.drain();
        let Event::MarketData(md) = &batch.events[0] else {
            panic!("Kline 必须转成市场数据事件");
        };
        let MarketDataPayload::BarClosed { instrument, .. } = &md.payload else {
            panic!("必须是 BarClosed");
        };
        assert!(
            matches!(instrument, Instrument::Swap(_)),
            "Swap 模式下 BTCUSDT 必须解析成永续品种：{instrument:?}"
        );
    }

    #[test]
    fn test_trade_and_depth_map_to_tick_and_book() {
        let (tx, mut pump) = pump_channel();
        tx.try_send(
            serde_json::from_value(serde_json::json!({
                "type": "Trade",
                "data": {
                    "symbol": "BTCUSDT",
                    "price": "100.0",
                    "quantity": "2.0",
                    "side": "buy",
                    "timestamp_ms": 30_000,
                }
            }))
            .expect("Trade 消息应能反序列化"),
        )
        .expect("channel 容量足够");
        tx.try_send(
            serde_json::from_value(serde_json::json!({
                "type": "Depth",
                "data": {
                    "symbol": "BTCUSDT",
                    "bids": [["100.0", "1.0"]],
                    "asks": [["101.0", "2.0"]],
                    "timestamp_ms": 31_000,
                }
            }))
            .expect("Depth 消息应能反序列化"),
        )
        .expect("channel 容量足够");

        let batch = pump.drain();
        assert_eq!(batch.events.len(), 2);

        let Event::MarketData(tick_event) = &batch.events[0] else {
            panic!("Trade 必须转成市场数据事件");
        };
        let MarketDataPayload::Tick(tick) = &tick_event.payload else {
            panic!("Trade 必须转成 Tick");
        };
        assert_eq!(tick.price.as_f64(), 100.0);
        assert_eq!(tick.quantity.as_f64(), 2.0);
        assert_eq!(tick.side, Side::Buy);

        let Event::MarketData(depth_event) = &batch.events[1] else {
            panic!("Depth 必须转成市场数据事件");
        };
        let MarketDataPayload::OrderBookSnapshot(book) = &depth_event.payload else {
            panic!("Depth 必须转成 OrderBookSnapshot，而不是伪造 bar");
        };
        assert_eq!(
            book.best_bid().map(|level| level.price.as_f64()),
            Some(100.0)
        );
        assert_eq!(
            book.best_ask().map(|level| level.price.as_f64()),
            Some(101.0)
        );
        assert_eq!(book.mid_price().map(|price| price.as_f64()), Some(100.5));
    }
}
