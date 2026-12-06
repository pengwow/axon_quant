//! 事件回调端到端延迟基线（P0 G5/G7）
//!
//! 测量口径：直接调用 `Kernel::dispatch_for_bench`，覆盖
//! 「sink.on_market → host 回调 → 意图提交」的内核决策路径；
//! 不含 WS 解析、网络、EventQueue 排队与 journal 落盘。
//! 因此它是**内核事件处理延迟**，不是 tick-to-trade。
//!
//! 运行：
//! ```bash
//! CARGO_TARGET_DIR=target cargo bench -p axon-kernel --bench event_latency
//! ```
//!
//! 输出 median / p99（纳秒）。数值仅用于本机跨提交对比，不设 CI 硬门槛。

use std::hint::black_box;
use std::time::Instant;

use axon_core::{
    Bar, Event, Instrument, MarketDataEvent, MarketDataPayload, Price, Quantity, Side, Tick,
    Timestamp,
};
use axon_kernel::host::{HostCtx, OrderIntent, OrderSpec};
use axon_kernel::{BarClosedEvent, Kernel, KernelConfig, StrategyHost};

const ITERS: usize = 20_000;

struct NoopHost;

impl StrategyHost for NoopHost {
    fn name(&self) -> &str {
        "noop"
    }

    fn on_event(&mut self, _ev: &BarClosedEvent<'_>, _ctx: &HostCtx) -> Vec<OrderIntent> {
        Vec::new()
    }
}

struct SubmitOnTradeHost;

impl StrategyHost for SubmitOnTradeHost {
    fn name(&self) -> &str {
        "submit-on-trade"
    }

    fn on_event(&mut self, _ev: &BarClosedEvent<'_>, _ctx: &HostCtx) -> Vec<OrderIntent> {
        Vec::new()
    }

    fn on_trade(&mut self, ev: &axon_kernel::TradeEvent<'_>, _ctx: &HostCtx) -> Vec<OrderIntent> {
        vec![OrderIntent::Submit(OrderSpec {
            instrument_id: ev.instrument_id.to_string(),
            instrument: ev.instrument.clone(),
            side: Side::Buy,
            quantity: Quantity::from_f64(0.001),
            price: Some(Price::from_f64(ev.price)),
        })]
    }
}

fn btc() -> Instrument {
    Instrument::from_symbol(&axon_core::Symbol::from("BTCUSDT"))
}

fn tick_event(instrument: &Instrument, ts: i64) -> Event {
    Event::MarketData(MarketDataEvent::with_instrument(
        0,
        Timestamp::from_nanos(ts),
        instrument.clone(),
        MarketDataPayload::Tick(Tick::new(
            Timestamp::from_nanos(ts),
            Price::from_f64(100.0),
            Quantity::from_f64(1.0),
            Side::Buy,
        )),
    ))
}

fn bar_event(instrument: &Instrument, ts: i64) -> Event {
    let bar = Bar {
        timestamp: Timestamp::from_nanos(ts - 60_000_000_000),
        open: Price::from_f64(100.0),
        high: Price::from_f64(101.0),
        low: Price::from_f64(99.0),
        close: Price::from_f64(100.0),
        volume: Quantity::from_f64(10.0),
    };
    Event::MarketData(MarketDataEvent::with_instrument(
        0,
        Timestamp::from_nanos(ts),
        instrument.clone(),
        MarketDataPayload::BarClosed {
            instrument: instrument.clone(),
            interval: "1m".to_string(),
            bar,
        },
    ))
}

fn kernel_with(host: Box<dyn StrategyHost>) -> Kernel {
    let mut kernel = Kernel::new(
        KernelConfig {
            expected_instruments: [btc().legacy_routing_id()].into_iter().collect(),
            ..KernelConfig::default()
        },
        Box::new(axon_kernel::sink::PaperSink::new()),
    );
    kernel.add_host(host);
    kernel
}

fn percentile(sorted: &[u64], p: f64) -> u64 {
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx]
}

fn measure(mut kernel: Kernel, make_event: impl Fn(usize) -> Event) -> (u64, u64) {
    let mut samples = Vec::with_capacity(ITERS);
    for i in 0..ITERS {
        let ev = make_event(i);
        let start = Instant::now();
        kernel.dispatch_for_bench(ev).expect("dispatch 失败");
        samples.push(start.elapsed().as_nanos() as u64);
    }
    samples.sort_unstable();
    (percentile(&samples, 0.50), percentile(&samples, 0.99))
}

fn main() {
    let instrument = btc();
    let ts0 = 1_700_000_000_000_000_000i64;

    // 场景 1：bar 决策基线（每根新的一分钟；NoopHost 不产生意图）
    let bar_kernel = kernel_with(Box::new(NoopHost));
    let (bar_p50, bar_p99) = measure(bar_kernel, |i| {
        bar_event(&instrument, ts0 + (i as i64 + 1) * 60_000_000_000)
    });

    // 场景 2：tick → 默认空回调（近似无策略开销的行情 dispatch）
    let tick_kernel = kernel_with(Box::new(NoopHost));
    let (tick_p50, tick_p99) = measure(tick_kernel, |i| tick_event(&instrument, ts0 + i as i64));

    // 场景 3：tick → on_trade 返回 Submit（经 PaperSink / AllowAllRisk）
    let submit_kernel = kernel_with(Box::new(SubmitOnTradeHost));
    let (submit_p50, submit_p99) =
        measure(submit_kernel, |i| tick_event(&instrument, ts0 + i as i64));

    black_box((bar_p50, tick_p50, submit_p50));

    println!("\naxon-kernel event dispatch latency (no queue/journal; ITERS={ITERS})");
    println!("scene                     median(ns)     p99(ns)");
    println!("bar baseline              {bar_p50:>12}  {bar_p99:>9}");
    println!("tick empty callback       {tick_p50:>12}  {tick_p99:>9}");
    println!("tick + Submit intent      {submit_p50:>12}  {submit_p99:>9}");
}
