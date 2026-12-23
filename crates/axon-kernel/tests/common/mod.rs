//! M2-A 契约测试共享夹具（不单独成为测试 target）。
#![allow(dead_code)]

use std::collections::HashMap;

use axon_core::types::{Instrument, SpotInstrument, Symbol};
use axon_core::{Bar, Price, Quantity, Timestamp};
use axon_kernel::{ExecutionTiming, GridFrame, KernelConfig, SeedLiquidity};

pub const ONE_MIN_NS: i64 = 60_000_000_000;

pub fn btc() -> Instrument {
    Instrument::Spot(SpotInstrument {
        base: Symbol::from("BTC"),
        quote: Symbol::from("USDT"),
    })
}

pub fn bar(start_ns: i64, open: f64, close: f64) -> Bar {
    Bar {
        timestamp: Timestamp::from_nanos(start_ns),
        open: Price::from_f64(open),
        high: Price::from_f64(open.max(close) + 1.0),
        low: Price::from_f64(open.min(close) - 1.0),
        close: Price::from_f64(close),
        volume: Quantity::from_f64(10_000.0),
    }
}

/// 三根 1m bar：t0 open=100 close=101；t1 open=110 close=111；t2 open=120 close=121。
pub fn frames() -> Vec<GridFrame> {
    let id = "BTC/USDT".to_string();
    let instrument = btc();
    let bars = [
        (0, 100.0, 101.0),
        (ONE_MIN_NS, 110.0, 111.0),
        (2 * ONE_MIN_NS, 120.0, 121.0),
    ];
    bars.into_iter()
        .map(|(start, open, close)| GridFrame {
            ts: Timestamp::from_nanos(start),
            bars: vec![(id.clone(), instrument.clone(), bar(start, open, close))],
            states: HashMap::new(),
        })
        .collect()
}

pub fn config(timing: ExecutionTiming) -> KernelConfig {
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
