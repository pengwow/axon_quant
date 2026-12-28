//! 平仓型 OCO（止损/止盈二选一）条件单。
//!
//! 条件单由策略 Host 通过 [`OrderIntent::SubmitOco`](crate::host::OrderIntent)
//! 挂出；本模块只包含纯数据、校验与触发价计算，不访问账务引擎。内核在每根
//! bar 开盘目标执行后调用 [`KernelCore::evaluate_oco`](crate::core::KernelCore)
//! 完成状态机与平仓。

use axon_core::Bar;
use axon_core::market::Side;
use axon_core::types::{Instrument, Price};

/// OCO 单个分支的触发价。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TriggerPrice {
    /// 固定触发价（必须为有限正数）。
    Absolute(Price),
    /// 以当前持仓平均开仓成交价为锚的 bps 偏移。
    ///
    /// 止损向不利方向偏移、止盈向有利方向偏移：多头止损 `entry × (1 - bps/10000)`、
    /// 多头止盈 `entry × (1 + bps/10000)`；空头相反。
    AvgEntryBps(u32),
}

/// 一张平仓型 OCO 条件单：止损与止盈二选一，触发后平掉全部反向持仓。
#[derive(Debug, Clone, PartialEq)]
pub struct OcoOrderSpec {
    /// 统一合约身份。
    pub instrument_id: String,
    /// 合约规格（当前仅 Spot / Swap）。
    pub instrument: Instrument,
    /// 平仓方向：`Sell` 平多仓，`Buy` 平空仓。
    pub exit_side: Side,
    /// 止损触发分支。
    pub stop_loss: TriggerPrice,
    /// 止盈触发分支。
    pub take_profit: TriggerPrice,
}

impl OcoOrderSpec {
    /// 校验条件单参数；失败时返回可直接透传给 `KernelError::Sink` 的原因。
    pub fn validate(&self) -> Result<(), String> {
        if self.instrument_id.trim().is_empty() {
            return Err("OCO instrument_id 不能为空".to_string());
        }
        if !matches!(self.instrument, Instrument::Spot(_) | Instrument::Swap(_)) {
            return Err("OCO 当前仅支持 Spot / Swap 品种".to_string());
        }
        validate_trigger(&self.stop_loss, true)?;
        validate_trigger(&self.take_profit, false)?;
        if self.exit_side == Side::Buy
            && let TriggerPrice::AvgEntryBps(bps) = self.take_profit
            && bps >= 10_000
        {
            return Err("空头 OCO 的止盈 bps 必须小于 10000".to_string());
        }
        Ok(())
    }
}

fn validate_trigger(trigger: &TriggerPrice, is_stop: bool) -> Result<(), String> {
    match trigger {
        TriggerPrice::Absolute(price) => {
            let value = price.as_f64();
            if !value.is_finite() || value <= 0.0 {
                return Err(format!("OCO 触发价必须为有限正数，实际 {value}"));
            }
            Ok(())
        }
        TriggerPrice::AvgEntryBps(bps) => {
            if *bps == 0 {
                return Err("OCO bps 必须大于 0".to_string());
            }
            if is_stop && *bps >= 10_000 {
                return Err("OCO 止损 bps 必须小于 10000".to_string());
            }
            if !is_stop && *bps > 100_000 {
                return Err("OCO 止盈 bps 不能超过 100000".to_string());
            }
            Ok(())
        }
    }
}

/// 计算本 bar 的 OCO 平仓价；未触发返回 `None`。
///
/// 同一根 bar 同时触及止损和止盈时止损优先。止损跳空按不优于触发价的开盘价
/// 成交；止盈（含有利跳空）按触发价成交。
pub(crate) fn exit_price(spec: &OcoOrderSpec, avg_entry: f64, bar: &Bar) -> Option<f64> {
    let is_long = spec.exit_side == Side::Sell;
    let stop_price = resolve_trigger(spec.stop_loss, avg_entry, true, is_long)?;
    let take_price = resolve_trigger(spec.take_profit, avg_entry, false, is_long)?;
    if !stop_price.is_finite() || !take_price.is_finite() || stop_price <= 0.0 || take_price <= 0.0
    {
        return None;
    }

    let open = bar.open.as_f64();
    let high = bar.high.as_f64();
    let low = bar.low.as_f64();
    let (stop_hit, take_hit) = if is_long {
        (low <= stop_price, high >= take_price)
    } else {
        (high >= stop_price, low <= take_price)
    };
    if !stop_hit && !take_hit {
        return None;
    }
    if stop_hit {
        Some(if is_long {
            open.min(stop_price)
        } else {
            open.max(stop_price)
        })
    } else {
        Some(take_price)
    }
}

fn resolve_trigger(
    trigger: TriggerPrice,
    avg_entry: f64,
    is_stop: bool,
    is_long: bool,
) -> Option<f64> {
    match trigger {
        TriggerPrice::Absolute(price) => Some(price.as_f64()),
        TriggerPrice::AvgEntryBps(bps) => {
            if !avg_entry.is_finite() || avg_entry <= 0.0 {
                return None;
            }
            let offset = f64::from(bps) / 10_000.0;
            // 多头止损向下、空头止盈向下；多头止盈向上、空头止损向上。
            let direction = if is_stop == is_long { -1.0 } else { 1.0 };
            Some(avg_entry * (1.0 + direction * offset))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axon_core::types::{SpotInstrument, Symbol};
    use axon_core::{Bar, Quantity, Timestamp};

    fn btc() -> Instrument {
        Instrument::Spot(SpotInstrument {
            base: Symbol::from("BTC"),
            quote: Symbol::from("USDT"),
        })
    }

    fn bar(open: f64, high: f64, low: f64, close: f64) -> Bar {
        Bar {
            timestamp: Timestamp::from_nanos(0),
            open: Price::from_f64(open),
            high: Price::from_f64(high),
            low: Price::from_f64(low),
            close: Price::from_f64(close),
            volume: Quantity::from_f64(1_000.0),
        }
    }

    fn spec(exit_side: Side, stop: TriggerPrice, take: TriggerPrice) -> OcoOrderSpec {
        OcoOrderSpec {
            instrument_id: "BTC/USDT".to_string(),
            instrument: btc(),
            exit_side,
            stop_loss: stop,
            take_profit: take,
        }
    }

    #[test]
    fn validates_supported_scope_and_ranges() {
        let ok = spec(
            Side::Sell,
            TriggerPrice::AvgEntryBps(500),
            TriggerPrice::AvgEntryBps(1000),
        );
        assert!(ok.validate().is_ok());
        assert!(
            spec(
                Side::Sell,
                TriggerPrice::AvgEntryBps(0),
                TriggerPrice::AvgEntryBps(1)
            )
            .validate()
            .is_err()
        );
        assert!(
            spec(
                Side::Sell,
                TriggerPrice::AvgEntryBps(10_000),
                TriggerPrice::AvgEntryBps(1)
            )
            .validate()
            .is_err()
        );
        assert!(
            spec(
                Side::Buy,
                TriggerPrice::AvgEntryBps(500),
                TriggerPrice::AvgEntryBps(10_000)
            )
            .validate()
            .is_err()
        );
        assert!(
            spec(
                Side::Sell,
                TriggerPrice::Absolute(Price::from_f64(0.0)),
                TriggerPrice::Absolute(Price::from_f64(1.0))
            )
            .validate()
            .is_err()
        );
    }

    #[test]
    fn long_stop_and_take_prices_use_entry_anchor() {
        let s = spec(
            Side::Sell,
            TriggerPrice::AvgEntryBps(500),
            TriggerPrice::AvgEntryBps(1000),
        );
        let stop = exit_price(&s, 100.0, &bar(100.0, 102.0, 95.0, 101.0)).unwrap();
        assert!((stop - 95.0).abs() < 1e-12);
        let take = exit_price(&s, 100.0, &bar(100.0, 111.0, 99.0, 109.0)).unwrap();
        assert!((take - 110.0).abs() < 1e-12);
        assert!(exit_price(&s, 100.0, &bar(100.0, 109.0, 96.0, 101.0)).is_none());
    }

    #[test]
    fn short_stop_and_take_prices_use_entry_anchor() {
        let s = spec(
            Side::Buy,
            TriggerPrice::AvgEntryBps(500),
            TriggerPrice::AvgEntryBps(1000),
        );
        let stop = exit_price(&s, 100.0, &bar(100.0, 106.0, 99.0, 102.0)).unwrap();
        assert!((stop - 105.0).abs() < 1e-12);
        let take = exit_price(&s, 100.0, &bar(100.0, 101.0, 90.0, 91.0)).unwrap();
        assert!((take - 90.0).abs() < 1e-12);
    }

    #[test]
    fn both_triggered_stop_wins() {
        let s = spec(
            Side::Sell,
            TriggerPrice::Absolute(Price::from_f64(95.0)),
            TriggerPrice::Absolute(Price::from_f64(110.0)),
        );
        let out = exit_price(&s, 0.0, &bar(100.0, 115.0, 90.0, 100.0)).unwrap();
        assert!((out - 95.0).abs() < 1e-12);
    }

    #[test]
    fn stop_gap_uses_worse_open_but_take_gap_stays_at_trigger() {
        let s = spec(
            Side::Sell,
            TriggerPrice::Absolute(Price::from_f64(95.0)),
            TriggerPrice::Absolute(Price::from_f64(110.0)),
        );
        let stop = exit_price(&s, 0.0, &bar(90.0, 92.0, 88.0, 91.0)).unwrap();
        assert!((stop - 90.0).abs() < 1e-12);
        let take = exit_price(&s, 0.0, &bar(120.0, 125.0, 115.0, 121.0)).unwrap();
        assert!((take - 110.0).abs() < 1e-12);

        let short = spec(
            Side::Buy,
            TriggerPrice::Absolute(Price::from_f64(105.0)),
            TriggerPrice::Absolute(Price::from_f64(90.0)),
        );
        let stop = exit_price(&short, 0.0, &bar(110.0, 115.0, 109.0, 112.0)).unwrap();
        assert!((stop - 110.0).abs() < 1e-12);
        let take = exit_price(&short, 0.0, &bar(80.0, 85.0, 78.0, 82.0)).unwrap();
        assert!((take - 90.0).abs() < 1e-12);
    }

    #[test]
    fn absolute_trigger_is_used_verbatim() {
        let s = spec(
            Side::Sell,
            TriggerPrice::Absolute(Price::from_f64(105.0)),
            TriggerPrice::Absolute(Price::from_f64(120.0)),
        );
        assert_eq!(
            exit_price(&s, 0.0, &bar(110.0, 112.0, 104.0, 111.0)).unwrap(),
            105.0
        );
    }

    #[test]
    fn rejects_non_spot_swap_instrument() {
        use axon_core::types::{EquityInstrument, Symbol};
        let mut s = spec(
            Side::Sell,
            TriggerPrice::AvgEntryBps(500),
            TriggerPrice::AvgEntryBps(1000),
        );
        s.instrument = Instrument::Equity(EquityInstrument {
            symbol: Symbol::from("AAPL"),
            currency: Symbol::from("USD"),
            lot_size: 100.0,
            t_plus_one: true,
        });
        assert!(s.validate().is_err());
    }
}
