//! CFFEX IF 经统一 Kernel 的跨日结算与到期交割契约。

use std::collections::{BTreeMap, HashSet};

use axon_core::market::Bar;
use axon_core::time::Timestamp;
use axon_core::types::{FutureInstrument, Price, Quantity, Symbol};
use axon_kernel::{
    BacktestSink, GridFrame, HostCtx, InstrumentMode, Kernel, KernelConfig, OrderIntent,
    StrategyHost,
};

const IF_ID: &str = "IF2512.CFFEX";
// 2025-12-01 / 2025-12-02 收盘时间戳（Asia/Shanghai 15:00 对应的 ns）。
const DAY1_NS: i64 = 1_764_553_200_000_000_000;
const DAY2_NS: i64 = 1_764_639_600_000_000_000;

fn future() -> FutureInstrument {
    FutureInstrument {
        symbol: Symbol::from("IF2512"),
        currency: Symbol::from("CNY"),
        multiplier: 300.0,
        lot_size: 1.0,
        price_tick: 0.2,
        last_trade_date: "2025-12-02".to_string(),
    }
}

struct BuyTwoLotsOnFirstBar {
    done: bool,
}

impl StrategyHost for BuyTwoLotsOnFirstBar {
    fn name(&self) -> &str {
        "if-two-lots"
    }

    fn on_event(
        &mut self,
        ev: &axon_kernel::BarClosedEvent<'_>,
        _ctx: &HostCtx,
    ) -> Vec<OrderIntent> {
        if self.done {
            return Vec::new();
        }
        self.done = true;
        // 直接给比例：2 手 × 4000 × 300 / 1,000,000 = 2.4。
        // sink 会按当前权益和价格换算回 2 手。
        vec![OrderIntent::SetTarget {
            instrument_id: IF_ID.to_string(),
            instrument: ev.instrument.clone(),
            target_ratio: 2.4,
        }]
    }
}

fn frame(timestamp_ns: i64, price: f64) -> GridFrame {
    let instrument = axon_core::Instrument::Future(future());
    GridFrame {
        // 与历史泵一致：网格起始时间比 bar 收盘时间少一天；日终使用 bar 自身时间。
        ts: Timestamp::from_nanos(timestamp_ns - 86_400_000_000_000_000),
        bars: vec![(
            IF_ID.to_string(),
            instrument,
            Bar {
                timestamp: Timestamp::from_nanos(timestamp_ns),
                open: Price::from_f64(price),
                high: Price::from_f64(price + 2.0),
                low: Price::from_f64(price - 2.0),
                close: Price::from_f64(price),
                volume: Quantity::from_f64(10_000.0),
            },
        )],
        states: Default::default(),
    }
}

#[test]
fn kernel_settles_once_and_delivers_at_last_official_settle() {
    let spec = future();
    let instrument = axon_core::Instrument::Future(spec.clone());
    let mut registry = axon_kernel::InstrumentRegistry::new();
    registry
        .register_instrument(IF_ID, instrument.clone(), "IF2512")
        .unwrap();
    let config = KernelConfig {
        initial_cash: 1_000_000.0,
        interval: "1d".to_string(),
        instrument_mode: InstrumentMode::Future(spec.clone()),
        instruments_by_id: registry,
        expected_instruments: HashSet::from([IF_ID.to_string()]),
        future_account_config: Some(axon_backtest::future::FutureAccountConfig::default()),
        ..KernelConfig::default()
    };
    let mut kernel = Kernel::new(config, Box::new(BacktestSink::new()));
    kernel.add_host(Box::new(BuyTwoLotsOnFirstBar { done: false }));
    let settlements = BTreeMap::from([(
        IF_ID.to_string(),
        BTreeMap::from([(DAY1_NS, 4005.0), (DAY2_NS, 4010.0)]),
    )]);
    kernel.set_future_bars(settlements);

    let result = kernel
        .run_history(vec![frame(DAY1_NS, 4000.0), frame(DAY2_NS, 4010.0)])
        .expect("IF Kernel 回测应成功");
    let report = kernel.future_report().expect("应有期货报告");
    let account = &report.accounts[0];

    assert_eq!(
        report.settlements.len(),
        2,
        "每个交易日只结算一次: {report:?}"
    );
    // 默认种子盘口有 5bps 半价差，第一笔市价买价为 4000.0005。
    assert!(
        (report.settlements[0].cash_delta - 2999.70).abs() < 1e-6,
        "首日结算: {report:?}; fills={:?}",
        result.run.fills_detail
    );
    assert!((report.settlements[1].cash_delta - 3000.0).abs() < 1e-6);
    assert!(account.delivered, "最后交易日必须完成现金交割");
    assert_eq!(account.position, 0.0);
    assert!((account.cash - 1_005_999.70).abs() < 1e-6);
    assert!((account.settlement_pnl - 5_999.70).abs() < 1e-6);
    assert!(
        (result.run.final_nav - 1_005_999.70).abs() < 1e-6,
        "NAV 应使用期货权益而不是旧现货现金公式，实际 {}",
        result.run.final_nav
    );
    assert_eq!(report.risk_events.len(), 1);
    assert_eq!(report.risk_events[0].event_type, "delivery");
    assert!((report.risk_events[0].price - 4010.0).abs() < 1e-9);
}

#[test]
fn early_end_and_ordinary_force_liquidate_are_not_delivery() {
    for force_liquidate in [false, true] {
        let mut spec = future();
        spec.last_trade_date = "2025-12-31".to_string();
        let instrument = axon_core::Instrument::Future(spec.clone());
        let mut registry = axon_kernel::InstrumentRegistry::new();
        registry
            .register_instrument(IF_ID, instrument, "IF2512")
            .unwrap();
        let config = KernelConfig {
            initial_cash: 1_000_000.0,
            interval: "1d".to_string(),
            instrument_mode: InstrumentMode::Future(spec),
            instruments_by_id: registry,
            expected_instruments: HashSet::from([IF_ID.to_string()]),
            future_account_config: Some(axon_backtest::future::FutureAccountConfig::default()),
            force_liquidate,
            ..KernelConfig::default()
        };
        let mut kernel = Kernel::new(config, Box::new(BacktestSink::new()));
        kernel.add_host(Box::new(BuyTwoLotsOnFirstBar { done: false }));
        kernel.set_future_bars(BTreeMap::from([(
            IF_ID.to_string(),
            BTreeMap::from([(DAY1_NS, 4005.0), (DAY2_NS, 4010.0)]),
        )]));
        kernel
            .run_history(vec![frame(DAY1_NS, 4000.0), frame(DAY2_NS, 4010.0)])
            .unwrap();
        let report = kernel.future_report().unwrap();
        assert!(
            report
                .risk_events
                .iter()
                .all(|event| event.event_type != "delivery"),
            "请求在到期前结束，绝不允许提前交割"
        );
        assert!(!report.accounts[0].delivered);
        if force_liquidate {
            assert_eq!(report.accounts[0].position, 0.0);
            assert_eq!(
                report.risk_events.len(),
                0,
                "普通 EOD 市价平仓不是日终风控强平，也不是 delivery"
            );
        } else {
            assert_eq!(report.accounts[0].position, 2.0);
        }
    }
}

#[test]
fn delivery_fee_matches_every_general_fee_audit() {
    let spec = future();
    let instrument = axon_core::Instrument::Future(spec.clone());
    let mut registry = axon_kernel::InstrumentRegistry::new();
    registry
        .register_instrument(IF_ID, instrument, "IF2512")
        .unwrap();
    let account_config = axon_backtest::future::FutureAccountConfig {
        open_fee_rate: 0.000023,
        close_fee_rate: 0.000023,
        close_today_fee_rate: 0.00023,
        // 故意不同于平仓费，防止先收 close 再只修期货账本。
        delivery_fee_rate: 0.0001,
        ..Default::default()
    };
    let config = KernelConfig {
        initial_cash: 1_000_000.0,
        interval: "1d".to_string(),
        instrument_mode: InstrumentMode::Future(spec),
        instruments_by_id: registry,
        expected_instruments: HashSet::from([IF_ID.to_string()]),
        future_account_config: Some(account_config),
        ..KernelConfig::default()
    };
    let mut kernel = Kernel::new(config, Box::new(BacktestSink::new()));
    kernel.add_host(Box::new(BuyTwoLotsOnFirstBar { done: false }));
    kernel.set_future_bars(BTreeMap::from([(
        IF_ID.to_string(),
        BTreeMap::from([(DAY1_NS, 4005.0), (DAY2_NS, 4010.0)]),
    )]));

    let result = kernel
        .run_history(vec![frame(DAY1_NS, 4000.0), frame(DAY2_NS, 4010.0)])
        .unwrap();
    let report = kernel.future_report().unwrap();
    let delivery = report
        .risk_events
        .iter()
        .find(|event| event.event_type == "delivery")
        .unwrap();
    let expected_open_fee: f64 = (4000.0005_f64 * 2.0 * 300.0 * 0.000023 * 100.0).round() / 100.0;
    let expected_delivery_fee: f64 = (4010.0_f64 * 2.0 * 300.0 * 0.0001 * 100.0).round() / 100.0;
    let expected_total = expected_open_fee + expected_delivery_fee;

    assert!((delivery.fee - expected_delivery_fee).abs() < 1e-9);
    assert!((report.accounts[0].total_fees - expected_total).abs() < 1e-9);
    assert!((result.run.total_fees - expected_total).abs() < 1e-9);
    // 开仓不产生 round-trip；TradeRecord.commission 按既有契约只归集平仓费。
    // 全部费用是否完整，以账户、RunResult 和逐笔 fill 数交叉核对。
    assert_eq!(result.run.trades.len(), 1);
    let trade_fee = result.run.trades[0].commission as f64 / 1e6;
    assert!((trade_fee - expected_delivery_fee).abs() < 1e-6);
    let if_fills = result
        .run
        .fills_detail
        .iter()
        .filter(|fill| fill.instrument_id == IF_ID)
        .count();
    assert_eq!(if_fills, 2, "开仓与交割各一笔 FillRecord");
}
