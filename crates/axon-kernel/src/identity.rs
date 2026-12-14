//! 统一合约身份与结构化 [`Instrument`] 的显式关联。
//!
//! `InstrumentId` 是跨模块身份，`Instrument` 是撮合/账务规格。交易所原始
//! 代码只能经本注册表反查；禁止把完整 ID 直接传给 exchange session。

use std::collections::BTreeMap;

use axon_core::types::{
    EquityInstrument, Instrument, InstrumentId, SpotInstrument, SwapInstrument, Symbol,
};

use crate::InstrumentMode;

/// 当前加密内核可识别的计价币后缀，与 QuantCell `vocab._SYMBOL_QUOTES` 对齐。
///
/// 这不是通用市场识别器：股票、期货以及无法识别 quote 的 ID 必须由对应
/// 市场适配器显式注册，不能退化成默认空 Spot。
const CRYPTO_QUOTES: &[&str] = &["USDT", "USDC", "USD", "BTC", "ETH"];

/// 解析股票 ID → Equity 规格（市场无关）。
///
/// 规格（currency/lot_size/t_plus_one）由调用方经 InstrumentMode::Equity 显式传入；
/// venue/ticker 的市场边界校验由上游适配器（QuantCell market profile）负责，
/// 这里只做最小非空检查，绝不从 raw 猜测市场或硬编码 CNY/100/T+1。
fn resolve_equity(
    id: &InstrumentId,
    value: &str,
    currency: &Symbol,
    lot_size: f64,
    t_plus_one: bool,
) -> Result<ResolvedInstrument, String> {
    let venue = id.venue();
    let symbol = id.symbol();
    if venue.is_empty() || symbol.is_empty() {
        return Err(format!("instrument_id {value} 缺少 venue 或 symbol"));
    }
    Ok(ResolvedInstrument {
        instrument_id: id.to_string(),
        instrument: Instrument::Equity(EquityInstrument {
            symbol: Symbol::from(symbol),
            currency: currency.clone(),
            lot_size,
            t_plus_one,
        }),
        raw_symbol: symbol.to_string(),
    })
}

/// 完整 ID 解析出的引擎规格与交易所原始代码。
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedInstrument {
    /// 完整统一身份。
    pub instrument_id: String,
    /// 撮合/保证金使用的结构化规格。
    pub instrument: Instrument,
    /// 交易所/数据源原生代码；不是统一身份。
    pub raw_symbol: String,
}

/// 解析完整 `SYMBOL.VENUE`，并由当前 crypto `InstrumentMode` 构造规格。
///
/// `BTCUSDT.BINANCE` 在 Spot 模式生成 base=BTC/quote=USDT；
/// `BTCUSDT-PERP.BINANCE` 在 Swap 模式生成永续规格，settle/contract_size
/// 仍由调用方的 mode 决定。无法识别报价币时明确报错，绝不返回 default。
pub fn resolve_instrument_id(
    value: &str,
    mode: InstrumentMode,
) -> Result<ResolvedInstrument, String> {
    let id = InstrumentId::new(value).map_err(|e| format!("无效 instrument_id {value:?}: {e}"))?;
    match &mode {
        InstrumentMode::Equity {
            currency,
            lot_size,
            t_plus_one,
        } => return resolve_equity(&id, value, currency, *lot_size, *t_plus_one),
        InstrumentMode::Future(spec) => {
            let venue = id.venue();
            let symbol = id.symbol();
            if venue.is_empty() || symbol.is_empty() {
                return Err(format!("instrument_id {value} 缺少 venue 或 symbol"));
            }
            if symbol != spec.symbol.as_str() {
                return Err(format!(
                    "instrument_id {value} 与显式 Future 规格 {} 不一致",
                    spec.symbol.as_str()
                ));
            }
            if !spec.multiplier.is_finite()
                || spec.multiplier <= 0.0
                || !spec.lot_size.is_finite()
                || spec.lot_size <= 0.0
                || !spec.price_tick.is_finite()
                || spec.price_tick <= 0.0
                || spec.last_trade_date.is_empty()
            {
                return Err(format!("instrument_id {value} 的 Future 规格不完整"));
            }
            return Ok(ResolvedInstrument {
                instrument_id: id.to_string(),
                instrument: Instrument::Future(spec.clone()),
                raw_symbol: symbol.to_string(),
            });
        }
        InstrumentMode::Spot | InstrumentMode::Swap { .. } => {}
    }
    let canonical = id.symbol();
    let (raw_symbol, is_perp) = match canonical.strip_suffix("-PERP") {
        Some(raw) => (raw.to_string(), true),
        None => (canonical.to_string(), false),
    };
    if raw_symbol.is_empty() {
        return Err(format!(
            "instrument_id {value} 缺少 canonical symbol，无法构造 Instrument"
        ));
    }

    let is_swap_mode = matches!(mode, InstrumentMode::Swap { .. });
    if is_perp && !is_swap_mode {
        return Err(format!(
            "instrument_id {value} 是永续合约，但当前内核为 Spot 模式；请设置 futures/settle/contract_size"
        ));
    }
    if is_swap_mode && !is_perp {
        return Err(format!(
            "instrument_id {value} 缺少 -PERP 身份后缀；当前 Swap 内核只接受已明确归类的永续 ID"
        ));
    }

    let compact = raw_symbol.replace(['/', '-', '_'], "").to_ascii_uppercase();
    let quote = CRYPTO_QUOTES
        .iter()
        .find(|quote| compact.len() > quote.len() && compact.ends_with(**quote))
        .ok_or_else(|| {
            format!(
                "缺少市场适配器/Instrument 规格：无法从 {value} 识别加密计价币；\
                 股票、期货或特殊合约必须由对应市场适配器显式注册，不能使用默认空合约"
            )
        })?;
    let base = &compact[..compact.len() - quote.len()];
    if base.is_empty() {
        return Err(format!(
            "缺少市场适配器/Instrument 规格：{value} 的 base 为空"
        ));
    }
    let spot = SpotInstrument {
        base: Symbol::from(base),
        quote: Symbol::from(*quote),
    };
    let instrument = match mode {
        InstrumentMode::Spot => Instrument::Spot(spot),
        InstrumentMode::Swap {
            settle,
            contract_size,
        } => Instrument::Swap(SwapInstrument {
            base: spot.base,
            quote: spot.quote,
            settle,
            contract_size,
        }),
        // Equity/Future 已在函数入口提前返回；此处仅为穷尽匹配占位。
        InstrumentMode::Equity { .. } | InstrumentMode::Future(_) => {
            return Err("Equity/Future 模式应在函数入口提前解析（内部错误）".to_string());
        }
    };
    Ok(ResolvedInstrument {
        instrument_id: id.to_string(),
        instrument,
        raw_symbol: compact,
    })
}

/// ID → 规格与交易所代码的显式注册表。
///
/// 身份查找只沿 ID → 规格方向进行；同一规格可以注册多个 venue ID，
/// 引擎各状态均以 ID 隔离。raw 反查使用 `(venue, raw, class)`，
/// 单会话便捷查询也只接受唯一候选，绝不取第一个匹配。
#[derive(Debug, Clone, Default)]
pub struct InstrumentRegistry {
    by_id: BTreeMap<String, Instrument>,
    raw_by_id: BTreeMap<String, String>,
}

impl InstrumentRegistry {
    /// 空注册表；旧 Rust 测试路径可借此使用 legacy label。
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册一个已解析的完整 ID。
    pub fn register(&mut self, resolved: ResolvedInstrument) -> Result<(), String> {
        if let Some(existing) = self.by_id.get(&resolved.instrument_id)
            && existing != &resolved.instrument
        {
            return Err(format!(
                "instrument_id {} 重复注册了不同 Instrument 规格",
                resolved.instrument_id
            ));
        }
        self.raw_by_id
            .insert(resolved.instrument_id.clone(), resolved.raw_symbol);
        self.by_id
            .insert(resolved.instrument_id, resolved.instrument);
        Ok(())
    }

    /// 直接注册由市场适配器校验过的完整 ID 与合约规格。
    pub fn register_instrument(
        &mut self,
        instrument_id: &str,
        instrument: Instrument,
        raw_symbol: impl Into<String>,
    ) -> Result<ResolvedInstrument, String> {
        let parsed = InstrumentId::new(instrument_id)
            .map_err(|e| format!("无效 instrument_id {instrument_id:?}: {e}"))?;
        if parsed.symbol() != instrument.base().as_str() {
            return Err(format!(
                "instrument_id {instrument_id} 的 symbol 与 Instrument 规格不一致"
            ));
        }
        let resolved = ResolvedInstrument {
            instrument_id: parsed.to_string(),
            instrument,
            raw_symbol: raw_symbol.into(),
        };
        self.register(resolved.clone())?;
        Ok(resolved)
    }

    /// 解析并注册完整 ID。
    pub fn resolve_and_register(
        &mut self,
        value: &str,
        mode: InstrumentMode,
    ) -> Result<ResolvedInstrument, String> {
        let resolved = resolve_instrument_id(value, mode)?;
        self.register(resolved.clone())?;
        Ok(resolved)
    }

    /// 按完整 ID 查结构化规格。
    pub fn instrument(&self, instrument_id: &str) -> Option<&Instrument> {
        self.by_id.get(instrument_id)
    }

    /// 遍历已注册的完整 ID 与合约规格。
    pub fn all(&self) -> impl Iterator<Item = (&str, &Instrument)> {
        self.by_id
            .iter()
            .map(|(id, instrument)| (id.as_str(), instrument))
    }

    /// 完整 ID 对应的交易所原始代码。
    pub fn raw_symbol(&self, instrument_id: &str) -> Option<&str> {
        self.raw_by_id.get(instrument_id).map(String::as_str)
    }

    /// 按 `(venue, raw, class)` 精确反查完整 ID。
    pub fn id_for_raw_in_venue(&self, venue: &str, raw_symbol: &str, class: &str) -> Option<&str> {
        self.by_id.iter().find_map(|(id, instrument)| {
            let parsed = InstrumentId::new(id).ok()?;
            let raw = self.raw_by_id.get(id)?;
            (parsed.venue().eq_ignore_ascii_case(venue)
                && raw == raw_symbol
                && instrument.kind() == class)
                .then_some(id.as_str())
        })
    }

    /// 单会话 raw 反查：仅当候选唯一时成功，跨 venue/同 raw 多类别必须显式限定。
    pub fn id_for_raw_symbol(&self, raw_symbol: &str) -> Result<&str, String> {
        let mut matches = self
            .raw_by_id
            .iter()
            .filter_map(|(id, raw)| (raw == raw_symbol).then_some(id.as_str()));
        let Some(id) = matches.next() else {
            return Err(format!(
                "raw symbol {raw_symbol} 未在 instrument_ids 中注册"
            ));
        };
        if matches.next().is_some() {
            return Err(format!(
                "raw symbol {raw_symbol} 对应多个 instrument_id；必须提供 venue 与 class 精确映射"
            ));
        }
        Ok(id)
    }

    /// 解析持久化簿录制中的品种 key。
    ///
    /// 新录制直接使用完整 ID；旧 v1 录制只有 `BASE/QUOTE`，这里仅在已注册
    /// 品种中按 label 精确匹配，绝不通过 default 构造未知合约。
    pub fn resolve_recorded(&self, value: &str) -> Option<(String, Instrument)> {
        if let Some(instrument) = self.by_id.get(value) {
            return Some((value.to_string(), instrument.clone()));
        }
        let mut matches = self
            .by_id
            .iter()
            .filter(|(_, instrument)| instrument.label() == value);
        let (id, instrument) = matches.next()?;
        if matches.next().is_some() {
            // 旧 label 不含 venue/class；有歧义时禁止任选一个恢复。
            return None;
        }
        Some((id.clone(), instrument.clone()))
    }

    /// 全部 ID。
    pub fn ids(&self) -> impl Iterator<Item = &String> {
        self.by_id.keys()
    }

    /// 是否启用了完整 ID 映射。
    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }

    /// 生成可序列化/跨边界传递的 ID→规格列表。
    pub fn entries(&self) -> Vec<(String, Instrument)> {
        self.by_id
            .iter()
            .map(|(id, inst)| (id.clone(), inst.clone()))
            .collect()
    }
}

impl std::fmt::Display for ResolvedInstrument {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.instrument_id, self.instrument)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axon_core::types::SwapSettle;

    #[test]
    fn parses_full_crypto_ids_and_raw_boundary() {
        let spot = resolve_instrument_id("btcusdt.binance", InstrumentMode::Spot).unwrap();
        assert_eq!(spot.instrument_id, "BTCUSDT.BINANCE");
        assert_eq!(spot.raw_symbol, "BTCUSDT");
        assert_eq!(spot.instrument.base().as_str(), "BTC");
        assert_eq!(spot.instrument.quote().as_str(), "USDT");

        let swap_mode = InstrumentMode::Swap {
            settle: SwapSettle::UsdMargin,
            contract_size: 1.0,
        };
        let swap = resolve_instrument_id("BTCUSDT-PERP.BINANCE", swap_mode).unwrap();
        assert_eq!(swap.raw_symbol, "BTCUSDT");
        assert!(matches!(swap.instrument, Instrument::Swap(_)));
    }

    #[test]
    fn rejects_unknown_market_and_mode_mismatch() {
        let err = resolve_instrument_id("600000.XSHG", InstrumentMode::Spot).unwrap_err();
        assert!(err.contains("缺少市场适配器/Instrument 规格"), "{err}");
        assert!(resolve_instrument_id("BTCUSDT.BINANCE", InstrumentMode::Spot).is_ok());
        let swap_mode = InstrumentMode::Swap {
            settle: SwapSettle::UsdMargin,
            contract_size: 1.0,
        };
        assert!(resolve_instrument_id("BTCUSDT.BINANCE", swap_mode).is_err());
        assert!(resolve_instrument_id("BTCUSDT-PERP.BINANCE", InstrumentMode::Spot).is_err());
        assert!(resolve_instrument_id("BTCUSDT", InstrumentMode::Spot).is_err());
    }

    #[test]
    fn equity_parser_is_market_agnostic() {
        let cn_mode = InstrumentMode::Equity {
            currency: Symbol::from("CNY"),
            lot_size: 100.0,
            t_plus_one: true,
        };
        let resolved = resolve_instrument_id("600000.XSHG", cn_mode.clone()).unwrap();
        assert_eq!(resolved.raw_symbol, "600000");
        assert!(matches!(resolved.instrument, Instrument::Equity(_)));
        assert!(resolve_instrument_id("000001.XSHE", cn_mode).is_ok());

        // 美股：USD/1/T+0，venue 显式，ticker 非 6 位数字也接受（市场校验在上游）
        let us_mode = InstrumentMode::Equity {
            currency: Symbol::from("USD"),
            lot_size: 1.0,
            t_plus_one: false,
        };
        let us = resolve_instrument_id("AAPL.XNAS", us_mode.clone()).unwrap();
        match us.instrument {
            Instrument::Equity(e) => {
                assert_eq!(e.currency.as_str(), "USD");
                assert_eq!(e.lot_size, 1.0);
                assert!(!e.t_plus_one);
            }
            _ => panic!("expected equity"),
        }
        assert!(resolve_instrument_id("BRK.B.XNYS", us_mode).is_ok());
        // 缺 venue 的裸 ticker 拒绝
        assert!(
            resolve_instrument_id(
                "AAPL",
                InstrumentMode::Equity {
                    currency: Symbol::from("USD"),
                    lot_size: 1.0,
                    t_plus_one: false,
                }
            )
            .is_err()
        );
    }

    #[test]
    fn maps_only_registered_raw_symbols_back_to_id() {
        let mut registry = InstrumentRegistry::new();
        registry
            .resolve_and_register(
                "BTCUSDT-PERP.BINANCE",
                InstrumentMode::Swap {
                    settle: SwapSettle::UsdMargin,
                    contract_size: 1.0,
                },
            )
            .unwrap();
        assert_eq!(
            registry.id_for_raw_symbol("BTCUSDT").unwrap(),
            "BTCUSDT-PERP.BINANCE"
        );
        assert!(registry.id_for_raw_symbol("ETHUSDT").is_err());
    }

    #[test]
    fn allows_cross_venue_same_spec_but_rejects_ambiguous_raw_lookup() {
        let mut registry = InstrumentRegistry::new();
        registry
            .resolve_and_register("BTCUSDT.BINANCE", InstrumentMode::Spot)
            .unwrap();
        registry
            .resolve_and_register("BTCUSDT.OKX", InstrumentMode::Spot)
            .unwrap();
        assert_eq!(registry.ids().count(), 2);
        assert!(
            registry
                .id_for_raw_symbol("BTCUSDT")
                .unwrap_err()
                .contains("多个 instrument_id")
        );
        assert_eq!(
            registry.id_for_raw_in_venue("BINANCE", "BTCUSDT", "spot"),
            Some("BTCUSDT.BINANCE")
        );
        assert_eq!(
            registry.id_for_raw_in_venue("OKX", "BTCUSDT", "spot"),
            Some("BTCUSDT.OKX")
        );
    }
}
