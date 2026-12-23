//! OCO / bracket 盘中止损止盈的契约测试。

use std::collections::HashMap;

use axon_core::market::Side;
use axon_core::types::{Instrument, SpotInstrument, Symbol};
use axon_core::{Bar, Price, Quantity, Timestamp};
use axon_kernel::sink::BacktestSink;
use axon_kernel::{
    BarClosedEvent, ExecutionTiming, GridFrame, HostCtx, Kernel, KernelConfig, OcoOrderSpec,
    OrderIntent, SeedLiquidity, StrategyHost, TriggerPrice,
};

const ONE_MIN_NS: i64 = 60_000_000_000;

fn btc() -> Instrument {
    Instrument::Spot(SpotInstrument {
        base: Symbol::from("BTC"),
        quote: Symbol::from("USDT"),
    })
}

fn bar(start_ns: i64, open: f64, high: f64, low: f64, close: f64) -> Bar {
    Bar {
        timestamp: Timestamp::from_nanos(start_ns),
        open: Price::from_f64(open),
        high: Price::from_f64(high),
        low: Price::from_f64(low),
        close: Price::from_f64(close),
        volume: Quantity::from_f64(10_000.0),
    }
}

fn frames(ohlc: &[(f64, f64, f64, f64)]) -> Vec<GridFrame> {
    ohlc.iter()
        .enumerate()
        .map(|(i, &(open, high, low, close))| {
            let start = i as i64 * ONE_MIN_NS;
            GridFrame {
                ts: Timestamp::from_nanos(start),
                bars: vec![(
                    "BTC/USDT".to_string(),
                    btc(),
                    bar(start, open, high, low, close),
                )],
                states: HashMap::new(),
            }
        })
        .collect()
}

fn config(timing: ExecutionTiming) -> KernelConfig {
    KernelConfig {
        interval: "1m".into(),
        execution_timing: timing,
        seed: SeedLiquidity {
            half_spread: 0.0005,
            depth_levels: 5,
            size_per_level: 1_000.0,
        },
        ..KernelConfig::default()
    }
}

#[derive(Clone)]
enum Step {
    Hold,
    Enter {
        ratio: f64,
        exit_side: Side,
        stop: TriggerPrice,
        take: TriggerPrice,
    },
    EnterNoOco {
        ratio: f64,
    },
    SubmitOco {
        exit_side: Side,
        stop: TriggerPrice,
        take: TriggerPrice,
    },
    EnterAndCancel {
        ratio: f64,
        exit_side: Side,
        stop: TriggerPrice,
        take: TriggerPrice,
    },
    CancelOco,
}

struct ScriptHost {
    steps: Vec<Step>,
    idx: usize,
}

impl ScriptHost {
    fn new(steps: Vec<Step>) -> Self {
        Self { steps, idx: 0 }
    }
}

impl StrategyHost for ScriptHost {
    fn name(&self) -> &str {
        "oco-script"
    }

    fn on_event(&mut self, ev: &BarClosedEvent<'_>, _ctx: &HostCtx) -> Vec<OrderIntent> {
        let step = self.steps.get(self.idx).cloned().unwrap_or(Step::Hold);
        self.idx += 1;
        let instrument_id = ev.instrument_id.to_string();
        let instrument = ev.instrument.clone();
        let oco = |exit_side: Side, stop: TriggerPrice, take: TriggerPrice| OcoOrderSpec {
            instrument_id: instrument_id.clone(),
            instrument: instrument.clone(),
            exit_side,
            stop_loss: stop,
            take_profit: take,
        };
        match step {
            Step::Hold => Vec::new(),
            Step::Enter {
                ratio,
                exit_side,
                stop,
                take,
            } => vec![
                OrderIntent::SetTarget {
                    instrument_id: instrument_id.clone(),
                    instrument: instrument.clone(),
                    target_ratio: ratio,
                },
                OrderIntent::SubmitOco(oco(exit_side, stop, take)),
            ],
            Step::EnterNoOco { ratio } => vec![OrderIntent::SetTarget {
                instrument_id,
                instrument,
                target_ratio: ratio,
            }],
            Step::SubmitOco {
                exit_side,
                stop,
                take,
            } => vec![OrderIntent::SubmitOco(oco(exit_side, stop, take))],
            Step::EnterAndCancel {
                ratio,
                exit_side,
                stop,
                take,
            } => vec![
                OrderIntent::SetTarget {
                    instrument_id: instrument_id.clone(),
                    instrument: instrument.clone(),
                    target_ratio: ratio,
                },
                OrderIntent::SubmitOco(oco(exit_side, stop, take)),
                OrderIntent::CancelOco {
                    instrument_id: instrument_id.clone(),
                },
            ],
            Step::CancelOco => vec![OrderIntent::CancelOco { instrument_id }],
        }
    }
}

fn run(
    timing: ExecutionTiming,
    ohlc: &[(f64, f64, f64, f64)],
    steps: Vec<Step>,
) -> axon_kernel::KernelResult {
    let mut kernel = Kernel::new(config(timing), Box::new(BacktestSink::new()));
    kernel.add_host(Box::new(ScriptHost::new(steps)));
    kernel.run_history(frames(ohlc)).expect("回测应跑通")
}

fn assert_close(actual: f64, expected: f64, what: &str) {
    assert!(
        (actual - expected).abs() < 1e-6,
        "{what}: expected {expected}, got {actual}"
    );
}

#[test]
fn next_open_bps_bracket_triggers_stop_in_entry_bar() {
    let result = run(
        ExecutionTiming::NextOpen,
        &[(100.0, 102.0, 99.0, 101.0), (110.0, 112.0, 104.0, 111.0)],
        vec![
            Step::Enter {
                ratio: 0.5,
                exit_side: Side::Sell,
                stop: TriggerPrice::AvgEntryBps(500),
                take: TriggerPrice::AvgEntryBps(1000),
            },
            Step::Hold,
        ],
    );
    let fills = &result.run.fills_detail;
    assert_eq!(fills.len(), 2, "应有一笔开仓和一笔止损：{fills:?}");
    let entry_price = 110.0005;
    let entry_qty = 0.5 * 100_000.0 / 101.0;
    assert_eq!(fills[0].timestamp.nanos, ONE_MIN_NS);
    assert_eq!(fills[0].taker_side, Side::Buy);
    assert_close(fills[0].price.as_f64(), entry_price, "开仓价");

    // 止损 = 实际成交均价 110.0005 × (1 - 5%)
    let stop_price = entry_price * 0.95;
    assert_eq!(fills[1].timestamp.nanos, ONE_MIN_NS);
    assert_eq!(fills[1].taker_side, Side::Sell);
    assert_close(fills[1].price.as_f64(), stop_price, "止损价");
    assert_close(fills[1].quantity.as_f64(), entry_qty, "止损数量");
}

#[test]
fn both_stop_and_take_in_same_bar_prefers_stop() {
    let result = run(
        ExecutionTiming::NextOpen,
        &[(100.0, 102.0, 99.0, 101.0), (110.0, 130.0, 104.0, 111.0)],
        vec![
            Step::Enter {
                ratio: 0.5,
                exit_side: Side::Sell,
                stop: TriggerPrice::AvgEntryBps(500),
                take: TriggerPrice::AvgEntryBps(1000),
            },
            Step::Hold,
        ],
    );
    let fills = &result.run.fills_detail;
    assert_eq!(fills.len(), 2, "{fills:?}");
    assert_eq!(fills[1].taker_side, Side::Sell);
    assert_close(fills[1].price.as_f64(), 110.0005 * 0.95, "双触发应止损优先");
}

#[test]
fn gap_through_stop_fills_at_worse_open() {
    let result = run(
        ExecutionTiming::NextOpen,
        &[
            (100.0, 102.0, 99.0, 101.0),
            (110.0, 112.0, 109.0, 111.0),
            (100.0, 101.0, 99.0, 100.0),
        ],
        vec![
            Step::Enter {
                ratio: 0.5,
                exit_side: Side::Sell,
                stop: TriggerPrice::AvgEntryBps(500),
                take: TriggerPrice::AvgEntryBps(1000),
            },
            Step::Hold,
            Step::Hold,
        ],
    );
    let fills = &result.run.fills_detail;
    assert_eq!(fills.len(), 2, "{fills:?}");
    assert_eq!(fills[1].timestamp.nanos, 2 * ONE_MIN_NS);
    assert_close(fills[1].price.as_f64(), 100.0, "跳空止损应按更差的开盘价");
}

#[test]
fn gap_through_take_profit_fills_at_trigger_not_better_open() {
    let result = run(
        ExecutionTiming::NextOpen,
        &[
            (100.0, 102.0, 99.0, 101.0),
            (110.0, 112.0, 109.0, 111.0),
            (130.0, 132.0, 129.0, 131.0),
        ],
        vec![
            Step::Enter {
                ratio: 0.5,
                exit_side: Side::Sell,
                stop: TriggerPrice::AvgEntryBps(500),
                take: TriggerPrice::AvgEntryBps(1000),
            },
            Step::Hold,
            Step::Hold,
        ],
    );
    let fills = &result.run.fills_detail;
    assert_eq!(fills.len(), 2, "{fills:?}");
    assert_eq!(fills[1].taker_side, Side::Sell);
    assert_close(
        fills[1].price.as_f64(),
        110.0005 * 1.10,
        "止盈跳空仍按触发价",
    );
}

#[test]
fn short_bps_bracket_triggers_stop_at_avg_entry_anchor() {
    let result = run(
        ExecutionTiming::NextOpen,
        &[(100.0, 102.0, 99.0, 101.0), (110.0, 116.0, 109.0, 115.0)],
        vec![
            Step::Enter {
                ratio: -0.5,
                exit_side: Side::Buy,
                stop: TriggerPrice::AvgEntryBps(500),
                take: TriggerPrice::AvgEntryBps(1000),
            },
            Step::Hold,
        ],
    );
    let fills = &result.run.fills_detail;
    assert_eq!(fills.len(), 2, "{fills:?}");
    let entry_price = 110.0 - 0.0005;
    assert_close(fills[0].price.as_f64(), entry_price, "空头开仓价");
    assert_eq!(fills[1].taker_side, Side::Buy);
    assert_close(fills[1].price.as_f64(), entry_price * 1.05, "空头止损价");
}

#[test]
fn cancel_oco_removes_pending_bracket() {
    let result = run(
        ExecutionTiming::NextOpen,
        &[
            (100.0, 102.0, 99.0, 101.0),
            (110.0, 112.0, 109.0, 111.0),
            (110.0, 112.0, 104.0, 111.0),
        ],
        vec![
            Step::Enter {
                ratio: 0.5,
                exit_side: Side::Sell,
                stop: TriggerPrice::AvgEntryBps(500),
                take: TriggerPrice::AvgEntryBps(1000),
            },
            Step::CancelOco,
            Step::Hold,
        ],
    );
    let fills = &result.run.fills_detail;
    assert_eq!(fills.len(), 1, "CancelOco 后不应再触发退出：{fills:?}");
}

#[test]
fn new_submit_oco_replaces_previous_bracket() {
    let result = run(
        ExecutionTiming::NextOpen,
        &[
            (100.0, 102.0, 99.0, 101.0),
            (110.0, 112.0, 109.0, 111.0),
            (110.0, 112.0, 104.0, 111.0),
        ],
        vec![
            Step::Enter {
                ratio: 0.5,
                exit_side: Side::Sell,
                stop: TriggerPrice::AvgEntryBps(500),
                take: TriggerPrice::AvgEntryBps(1000),
            },
            Step::SubmitOco {
                exit_side: Side::Sell,
                stop: TriggerPrice::AvgEntryBps(2000),
                take: TriggerPrice::AvgEntryBps(1000),
            },
            Step::Hold,
        ],
    );
    let fills = &result.run.fills_detail;
    assert_eq!(
        fills.len(),
        1,
        "旧止损(5%)已被替换为 20%，不应触发：{fills:?}"
    );
}

#[test]
fn trigger_after_bracket_exit_hold_does_not_reenter() {
    let result = run(
        ExecutionTiming::NextOpen,
        &[
            (100.0, 102.0, 99.0, 101.0),
            (110.0, 112.0, 104.0, 111.0),
            (111.0, 113.0, 110.0, 112.0),
            (112.0, 114.0, 111.0, 113.0),
        ],
        vec![
            Step::Enter {
                ratio: 0.5,
                exit_side: Side::Sell,
                stop: TriggerPrice::AvgEntryBps(500),
                take: TriggerPrice::AvgEntryBps(1000),
            },
            Step::Hold,
            Step::Hold,
            Step::Hold,
        ],
    );
    let fills = &result.run.fills_detail;
    assert_eq!(fills.len(), 2, "止损后 Hold 不应自动重开仓：{fills:?}");
}

#[test]
fn same_close_bracket_not_triggered_on_entry_bar() {
    let result = run(
        ExecutionTiming::SameClose,
        &[
            // t0 收盘开仓；若错误地在 t0 用 low=90 检查会被触发，实际应等 t1
            (100.0, 105.0, 90.0, 101.0),
            (100.0, 102.0, 94.0, 100.0),
        ],
        vec![
            Step::Enter {
                ratio: 0.5,
                exit_side: Side::Sell,
                stop: TriggerPrice::AvgEntryBps(500),
                take: TriggerPrice::AvgEntryBps(1000),
            },
            Step::Hold,
        ],
    );
    let fills = &result.run.fills_detail;
    assert_eq!(fills.len(), 2, "{fills:?}");
    assert_eq!(fills[0].timestamp.nanos, 0, "开仓仍在 t0 收盘");
    assert_eq!(
        fills[1].timestamp.nanos, ONE_MIN_NS,
        "bracket 从下一根才开始检查"
    );
    assert_close(fills[1].price.as_f64(), 101.0005 * 0.95, "t1 止损价");
}

#[test]
fn dormant_oco_without_position_does_not_fill() {
    let result = run(
        ExecutionTiming::NextOpen,
        &[(100.0, 102.0, 99.0, 101.0), (110.0, 130.0, 90.0, 111.0)],
        vec![
            Step::SubmitOco {
                exit_side: Side::Sell,
                stop: TriggerPrice::AvgEntryBps(500),
                take: TriggerPrice::AvgEntryBps(1000),
            },
            Step::Hold,
        ],
    );
    assert!(result.run.fills_detail.is_empty(), "无持仓时 OCO 应休眠");
}

#[test]
fn enter_and_cancel_in_same_bar_never_triggers() {
    let result = run(
        ExecutionTiming::NextOpen,
        &[(100.0, 102.0, 99.0, 101.0), (110.0, 130.0, 104.0, 111.0)],
        vec![
            Step::EnterAndCancel {
                ratio: 0.5,
                exit_side: Side::Sell,
                stop: TriggerPrice::AvgEntryBps(500),
                take: TriggerPrice::AvgEntryBps(1000),
            },
            Step::Hold,
        ],
    );
    let fills = &result.run.fills_detail;
    assert_eq!(
        fills.len(),
        1,
        "同帧 SubmitOco 后 CancelOco，不应触发退出：{fills:?}"
    );
}

#[test]
fn absolute_trigger_price_is_used_verbatim() {
    let result = run(
        ExecutionTiming::NextOpen,
        &[(100.0, 102.0, 99.0, 101.0), (110.0, 112.0, 104.0, 111.0)],
        vec![
            Step::Enter {
                ratio: 0.5,
                exit_side: Side::Sell,
                stop: TriggerPrice::Absolute(Price::from_f64(105.0)),
                take: TriggerPrice::Absolute(Price::from_f64(120.0)),
            },
            Step::Hold,
        ],
    );
    let fills = &result.run.fills_detail;
    assert_eq!(fills.len(), 2, "{fills:?}");
    assert_close(fills[1].price.as_f64(), 105.0, "绝对价止损");
}

// 让 `EnterNoOco` 字段不被 dead_code 警告（后续休眠激活测试可用）。
#[test]
fn hold_after_enter_no_oco_is_plain_target_behaviour() {
    let result = run(
        ExecutionTiming::NextOpen,
        &[(100.0, 102.0, 99.0, 101.0), (110.0, 130.0, 104.0, 111.0)],
        vec![Step::EnterNoOco { ratio: 0.5 }, Step::Hold],
    );
    let fills = &result.run.fills_detail;
    assert_eq!(fills.len(), 1, "无 OCO 时仍是原本的 NextOpen 行为");
}
