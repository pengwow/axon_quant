//! M2-A：`ExecutionTiming::NextOpen` 的契约测试。

mod common;

use axon_core::types::{Instrument, SpotInstrument, Symbol};
use axon_kernel::sink::BacktestSink;
use axon_kernel::{
    BarClosedEvent, ExecutionTiming, HostCtx, Kernel, KernelError, OrderIntent, StrategyHost,
};
use common::{ONE_MIN_NS, config, frames};

/// 只在 `signal_at` 这根 bar（按 bar 起始时间纳秒识别）给出 50% 目标；其余 Hold。
struct SignalHost {
    signal_at: i64,
}

impl StrategyHost for SignalHost {
    fn name(&self) -> &str {
        "signal"
    }

    fn on_event(&mut self, ev: &BarClosedEvent<'_>, _ctx: &HostCtx) -> Vec<OrderIntent> {
        if ev.bar.timestamp.nanos != self.signal_at {
            return Vec::new();
        }
        vec![OrderIntent::SetTarget {
            instrument_id: ev.instrument_id.to_string(),
            instrument: ev.instrument.clone(),
            target_ratio: 0.5,
        }]
    }
}

fn buy_half_on_first_bar() -> Box<dyn StrategyHost> {
    Box::new(SignalHost { signal_at: 0 })
}

#[test]
fn next_open_fills_first_bar_signal_at_second_bar_open() {
    let mut kernel = Kernel::new(
        config(ExecutionTiming::NextOpen),
        Box::new(BacktestSink::new()),
    );
    kernel.add_host(buy_half_on_first_bar());

    let result = kernel.run_history(frames()).expect("回测应跑通");
    let fills = &result.run.fills_detail;
    assert_eq!(fills.len(), 1, "只应有 t0 信号的一次成交，实际 {fills:?}");
    assert_eq!(
        fills[0].timestamp.nanos, ONE_MIN_NS,
        "成交应发生在 t1 开盘时间戳，而不是 t0 收盘"
    );
    // t1 open=110，seed half_spread=0.0005 是绝对价差，买一价 = 110 + 0.0005。
    let expected_price = 110.0005;
    assert!(
        (fills[0].price.as_f64() - expected_price).abs() < 1e-6,
        "成交价应为 t1 开盘价加半价差 {expected_price}，实际 {}",
        fills[0].price.as_f64()
    );
    // t2 close=121 的收盘盯市必须进入最终 NAV：约 105k，而非只剩现金的 ~45k。
    assert!(
        result.run.final_nav > 104_000.0,
        "最终 NAV 应按 t2 close 121 盯市，实际 {}",
        result.run.final_nav
    );
}

#[test]
fn next_open_does_not_fill_last_bar_signal() {
    let mut kernel = Kernel::new(
        config(ExecutionTiming::NextOpen),
        Box::new(BacktestSink::new()),
    );
    kernel.add_host(Box::new(SignalHost {
        signal_at: 2 * ONE_MIN_NS,
    }));

    let result = kernel.run_history(frames()).expect("回测应跑通");
    assert!(
        result.run.fills_detail.is_empty(),
        "最后一根 bar 的信号没有下一根开盘可执行，不应成交: {:?}",
        result.run.fills_detail
    );
}

#[test]
fn same_close_default_still_fills_on_signal_bar_close() {
    let mut kernel = Kernel::new(
        config(ExecutionTiming::SameClose),
        Box::new(BacktestSink::new()),
    );
    kernel.add_host(buy_half_on_first_bar());

    let result = kernel.run_history(frames()).expect("回测应跑通");
    let fills = &result.run.fills_detail;
    assert_eq!(fills.len(), 1, "默认时序只应成交一次，实际 {fills:?}");
    assert_eq!(fills[0].timestamp.nanos, 0, "默认时序应仍在 t0 当帧成交");
    // t0 close=101，买一价 = 101 + 0.0005。
    let expected_price = 101.0005;
    assert!(
        (fills[0].price.as_f64() - expected_price).abs() < 1e-6,
        "默认时序成交价应为 t0 收盘价加半价差 {expected_price}，实际 {}",
        fills[0].price.as_f64()
    );
}

#[test]
fn next_open_rejects_multi_instrument_frame() {
    let mut frames = frames();
    let mut extra = frames[0].bars[0].clone();
    extra.0 = "ETH/USDT".to_string();
    extra.1 = Instrument::Spot(SpotInstrument {
        base: Symbol::from("ETH"),
        quote: Symbol::from("USDT"),
    });
    frames[0].bars.push(extra);

    let mut kernel = Kernel::new(
        config(ExecutionTiming::NextOpen),
        Box::new(BacktestSink::new()),
    );
    kernel.add_host(buy_half_on_first_bar());
    let err = kernel.run_history(frames).expect_err("多标的帧应被拒绝");
    assert!(
        matches!(err, KernelError::Pump(ref msg) if msg.contains("NextOpen")),
        "错误应为说明 NextOpen 限制的 Pump，实际: {err:?}"
    );
}
