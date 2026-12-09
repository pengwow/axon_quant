//! CFFEX IF 专用期货账本的手算黄金用例。

use axon_backtest::future::{FutureAccountConfig, FutureLedger};
use axon_core::market::Side;
use axon_core::types::{FutureInstrument, Symbol};

fn future() -> FutureInstrument {
    FutureInstrument {
        symbol: Symbol::from("IF2512"),
        currency: Symbol::from("CNY"),
        multiplier: 300.0,
        lot_size: 1.0,
        price_tick: 0.2,
        last_trade_date: "2025-12-19".to_string(),
    }
}

fn config() -> FutureAccountConfig {
    FutureAccountConfig {
        margin_rate: 0.1,
        maintenance_margin_rate: 0.1,
        open_fee_rate: 0.0,
        close_fee_rate: 0.0,
        close_today_fee_rate: 0.0,
        delivery_fee_rate: 0.0,
    }
}

fn ledger(initial_cash: f64, cfg: FutureAccountConfig) -> FutureLedger {
    let mut ledger = FutureLedger::new(cfg);
    ledger
        .register("IF2512.CFFEX", &future(), initial_cash)
        .unwrap();
    ledger
}

#[test]
fn same_day_long_close_uses_multiplier_and_does_not_pay_notional() {
    let mut ledger = ledger(1_000_000.0, config());

    ledger
        .apply_fill("IF2512.CFFEX", Side::Buy, 4000.0, 2.0, "2025-12-01")
        .unwrap();
    let account = ledger.account("IF2512.CFFEX").unwrap();
    assert_eq!(account.cash(), 1_000_000.0, "开仓不支付名义价值");
    assert_eq!(account.position(), 2.0);
    assert_eq!(account.margin(4000.0), 240_000.0);
    assert_eq!(account.equity(4000.0), 1_000_000.0);

    ledger
        .apply_fill("IF2512.CFFEX", Side::Sell, 4010.0, 2.0, "2025-12-01")
        .unwrap();
    let account = ledger.account("IF2512.CFFEX").unwrap();
    assert_eq!(account.position(), 0.0);
    assert!((account.cash() - 1_006_000.0).abs() < 1e-8);
    assert!((account.realized_trade_pnl() - 6_000.0).abs() < 1e-8);
    assert!((account.realized_close_settlement_pnl() - 6_000.0).abs() < 1e-8);
    assert!((account.equity(4010.0) - 1_006_000.0).abs() < 1e-8);
}

#[test]
fn daily_settlement_then_next_day_close_counts_each_price_difference_once() {
    let mut ledger = ledger(1_000_000.0, config());
    ledger
        .apply_fill("IF2512.CFFEX", Side::Buy, 4000.0, 2.0, "2025-12-01")
        .unwrap();

    let event = ledger
        .settle(
            "IF2512.CFFEX",
            4005.0,
            "2025-12-01",
            1_764_547_200_000_000_000,
        )
        .unwrap();
    assert!((event.cash_delta - 3_000.0).abs() < 1e-8);
    let account = ledger.account("IF2512.CFFEX").unwrap();
    assert!((account.cash() - 1_003_000.0).abs() < 1e-8);
    assert!((account.daily_settlement_pnl() - 3_000.0).abs() < 1e-8);
    assert!(account.unrealized_since_settle(4005.0).abs() < 1e-8);
    assert_eq!(account.margin(4005.0), 240_300.0);

    ledger
        .apply_fill("IF2512.CFFEX", Side::Sell, 4010.0, 2.0, "2025-12-02")
        .unwrap();
    let account = ledger.account("IF2512.CFFEX").unwrap();
    assert!((account.cash() - 1_006_000.0).abs() < 1e-8);
    assert!((account.realized_trade_pnl() - 6_000.0).abs() < 1e-8);
    assert!((account.daily_settlement_pnl() - 3_000.0).abs() < 1e-8);
    assert!((account.realized_close_settlement_pnl() - 3_000.0).abs() < 1e-8);
    assert!((account.settlement_pnl() - 6_000.0).abs() < 1e-8);
}

#[test]
fn ruined_account_can_only_reduce_and_never_open() {
    let mut ledger = ledger(10_000.0, config());
    ledger
        .apply_fill("IF2512.CFFEX", Side::Buy, 4000.0, 1.0, "2025-12-01")
        .unwrap();
    // 权益跌到零以下后，任何新开仓都会放大穿仓；减仓必须仍然可行。
    ledger
        .settle("IF2512.CFFEX", 3900.0, "2025-12-01", 0)
        .unwrap();
    assert!(ledger.account("IF2512.CFFEX").unwrap().equity(3900.0) <= 0.0);

    let open = ledger.check_order("IF2512.CFFEX", Side::Buy, 3900.0, 1.0, "2025-12-02", None);
    assert!(open.is_err(), "穿仓后不得加仓/开新仓: {open:?}");
    ledger
        .check_order("IF2512.CFFEX", Side::Sell, 3900.0, 1.0, "2025-12-02", None)
        .expect("纯减仓不能被剩余保证金门槛再次锁死");
    ledger
        .apply_fill("IF2512.CFFEX", Side::Sell, 3900.0, 1.0, "2025-12-02")
        .unwrap();
    assert_eq!(ledger.account("IF2512.CFFEX").unwrap().position(), 0.0);
}

#[test]
fn insufficient_margin_and_partial_close_reverse_keep_cash_identity() {
    let constrained = ledger(100_000.0, config());
    let rejected =
        constrained.check_order("IF2512.CFFEX", Side::Buy, 4000.0, 1.0, "2025-12-01", None);
    assert!(rejected.is_err(), "一手保证金 120,000 > 100,000");

    let mut ledger = ledger(1_000_000.0, config());
    ledger
        .apply_fill("IF2512.CFFEX", Side::Buy, 4000.0, 2.0, "2025-12-01")
        .unwrap();
    ledger
        .apply_fill("IF2512.CFFEX", Side::Sell, 4010.0, 1.0, "2025-12-01")
        .unwrap();
    let account = ledger.account("IF2512.CFFEX").unwrap();
    assert_eq!(account.position(), 1.0);
    assert!((account.cash() - 1_003_000.0).abs() < 1e-8);
    assert!((account.realized_trade_pnl() - 3_000.0).abs() < 1e-8);

    // 卖 2 手：先平剩余多仓 1 手，再开空 1 手；只对反手后的新仓收保证金。
    let reverse = ledger
        .apply_fill("IF2512.CFFEX", Side::Sell, 4020.0, 2.0, "2025-12-01")
        .unwrap();
    assert_eq!(reverse.close_today_qty, 1.0);
    assert!((reverse.settlement_cash_delta - 6_000.0).abs() < 1e-8);
    let account = ledger.account("IF2512.CFFEX").unwrap();
    assert_eq!(account.position(), -1.0);
    assert!((account.cash() - 1_009_000.0).abs() < 1e-8);
    // 原始成本归因：第一次平 4010 赚 3000，本次平 4020 赚 6000。
    assert!((account.realized_trade_pnl() - 9_000.0).abs() < 1e-8);
    assert!((account.margin(4020.0) - 120_600.0).abs() < 1e-8);

    ledger
        .apply_fill("IF2512.CFFEX", Side::Buy, 4010.0, 1.0, "2025-12-01")
        .unwrap();
    let account = ledger.account("IF2512.CFFEX").unwrap();
    assert_eq!(account.position(), 0.0);
    assert!((account.cash() - 1_012_000.0).abs() < 1e-8);
    // 空头 4020 卖、4010 买再赚 3000，累计原始成本归因=12000。
    assert!((account.realized_trade_pnl() - 12_000.0).abs() < 1e-8);
}

#[test]
fn short_delivery_does_not_settle_twice_and_blocks_later_fills() {
    // 前一交易日开空并结算，最后交易日只允许买平（交割），不能再开空。
    let mut ledger = ledger(1_000_000.0, config());
    ledger
        .apply_fill("IF2512.CFFEX", Side::Sell, 4000.0, 1.0, "2025-12-18")
        .unwrap();
    ledger
        .settle("IF2512.CFFEX", 4000.0, "2025-12-18", 0)
        .unwrap();
    ledger
        .settle("IF2512.CFFEX", 4005.0, "2025-12-19", 0)
        .unwrap();
    assert!((ledger.account("IF2512.CFFEX").unwrap().cash() - 998_500.0).abs() < 1e-8);

    let outcome = ledger
        .deliver("IF2512.CFFEX", 4005.0, "2025-12-19")
        .unwrap()
        .expect("空头交割应有平仓成交");
    assert_eq!(outcome.close_yesterday_qty, 1.0);
    let account = ledger.account("IF2512.CFFEX").unwrap();
    assert_eq!(account.position(), 0.0);
    assert!(account.is_delivered());
    assert!((account.cash() - 998_500.0).abs() < 1e-8);
    assert!((account.settlement_pnl() + 1_500.0).abs() < 1e-8);
    assert!(
        ledger
            .settle("IF2512.CFFEX", 4005.0, "2025-12-19", 0)
            .is_err(),
        "同一交易日不能重复划转"
    );
    assert!(
        ledger
            .apply_fill("IF2512.CFFEX", Side::Buy, 4005.0, 1.0, "2025-12-22")
            .is_err(),
        "交割后不能再成交"
    );
}

#[test]
fn mixed_yesterday_today_close_uses_fifo_and_separate_fee_rates() {
    let mut cfg = config();
    cfg.close_fee_rate = 0.0001;
    cfg.close_today_fee_rate = 0.001;
    let mut ledger = ledger(1_000_000.0, cfg);

    ledger
        .apply_fill("IF2512.CFFEX", Side::Buy, 4000.0, 1.0, "2025-12-01")
        .unwrap();
    ledger
        .settle(
            "IF2512.CFFEX",
            4000.0,
            "2025-12-01",
            1_764_547_200_000_000_000,
        )
        .unwrap();
    ledger
        .apply_fill("IF2512.CFFEX", Side::Buy, 4010.0, 1.0, "2025-12-02")
        .unwrap();
    let outcome = ledger
        .apply_fill("IF2512.CFFEX", Side::Sell, 4020.0, 2.0, "2025-12-02")
        .unwrap();

    assert_eq!(outcome.close_yesterday_qty, 1.0);
    assert_eq!(outcome.close_today_qty, 1.0);
    assert!((outcome.fee - 1_326.6).abs() < 1e-8);
    let account = ledger.account("IF2512.CFFEX").unwrap();
    assert!((account.realized_trade_pnl() - 9_000.0).abs() < 1e-8);
    assert!((account.cash() - 1_007_673.4).abs() < 1e-8);
}
