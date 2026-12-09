//! 交易品种抽象(Spot / Swap)
//!
//! 区分 spot(现货)与 swap(永续合约),为 spot+perp 双 leg 套利提供
//! 类型安全基础。`Instrument` 是策略与撮合引擎之间共同语言,无歧义地
//! 标识"在哪个品种上交易"。
//!
//! 序列化用 `tag = "kind"` 模式,Python 端 dict 协议简洁:
//! ```json
//! {"kind": "spot",  "details": {"base": "BTC", "quote": "USDT"}}
//! {"kind": "swap",  "details": {"base": "BTC", "quote": "USDT",
//!                               "settle": "UsdMargin", "contract_size": 1.0}}
//! ```

use std::hash::{Hash, Hasher};

use serde::{Deserialize, Serialize};

use super::Symbol;

/// 交易品种
///
/// `Clone` 而非 `Copy`:因为 `SpotInstrument` / `SwapInstrument` 内含
/// `Symbol(String)`,是堆分配。详见 spec §4.1.
///
/// `Hash` / `Eq` 手动实现:`SwapInstrument.contract_size: f64` 不可派生
/// `Hash` / `Eq`(`f64` 含 NaN,无法满足 `Eq` 律)。我们对 `f64` 用
/// `to_bits()` 转成 `u64` 后再比较和 hash,语义上"位级相等即相等",
/// NaN 与 NaN 比较也会相等(因为位相同),这在 HashMap key 场景下
/// 是合理选择(不期望不同 NaN 表示"不同的 instrument")。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "details", rename_all = "lowercase")]
pub enum Instrument {
    /// 现货
    Spot(SpotInstrument),
    /// 永续合约
    Swap(SwapInstrument),
    /// 股票（A 股等按股数交易的证券；无 base/quote 加密币对语义）
    Equity(EquityInstrument),
    /// 到期交割的线性期货（首轮 CFFEX IF；与加密永续的资金费/逐仓语义隔离）
    Future(FutureInstrument),
}

// T2.4 新增:serde 反序列化时 `#[serde(default)]` 字段需要 Default 实现。
// 默认值用 `SpotInstrument` 的"空币种",仅作为缺失值兜底,业务层不应依赖
// 此默认值构造真实数据(若 instrument 缺失,通常意味着数据有 bug)。
impl Default for Instrument {
    fn default() -> Self {
        Instrument::Spot(SpotInstrument {
            base: Symbol::from(""),
            quote: Symbol::from(""),
        })
    }
}

/// 现货交易品种
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SpotInstrument {
    /// 基础币种(如 `BTC` 表示一个 `BTC`)
    pub base: Symbol,
    /// 计价币种(如 `USDT` 表示价格以 USDT 计价)
    pub quote: Symbol,
}

/// 永续合约交易品种
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SwapInstrument {
    /// 基础币种(如 `BTC`)
    pub base: Symbol,
    /// 计价币种(如 `USDT`)
    pub quote: Symbol,
    /// 结算方式(USD 保证金 / 币本位)
    pub settle: SwapSettle,
    /// 合约乘数(每张合约代表多少基础币种)
    pub contract_size: f64,
}

/// 永续合约结算方式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SwapSettle {
    /// USD 保证金合约(quote 币种作为保证金)
    UsdMargin,
    /// 币本位合约(base 币种作为保证金)
    CoinMargin,
}

/// 股票交易品种（A 股等按股数交易的证券）
///
/// 与加密币对不同，股票没有 base/quote 双币种语义：`symbol` 是证券代码，
/// `currency` 是报价/结算币种（A 股为 CNY）。数量单位是股，乘数恒为 1；
/// `lot_size` 为买入申报整手股数（A 股主板 100），`t_plus_one` 表示当日
/// 买入下一交易日才可卖出。这些规则只描述品种，具体可卖数量状态由账务
/// 核心按成交时间维护。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EquityInstrument {
    /// 证券代码（如 `600000`，raw symbol，不含 venue）
    pub symbol: Symbol,
    /// 报价与结算币种（如 `CNY`）
    pub currency: Symbol,
    /// 每手股数（买入申报单位；主板 A 股 100）
    pub lot_size: f64,
    /// 是否 T+1（当日买入下一交易日才可卖）
    pub t_plus_one: bool,
}

/// 到期期货合约规格。数量单位为“手”，`multiplier` 是每点每手的结算币种金额。
/// `last_trade_date` 使用交易日 `YYYY-MM-DD`，由 QuantCell 官方参数校验后传入。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FutureInstrument {
    /// 合约代码（如 IF2512）
    pub symbol: Symbol,
    /// 结算币种（如 CNY）
    pub currency: Symbol,
    /// 每点每手的结算金额（IF=300 CNY）
    pub multiplier: f64,
    /// 最小下单数量对应的手数（IF=1）
    pub lot_size: f64,
    /// 最小价格变动单位（IF=0.2）
    pub price_tick: f64,
    /// 官方最后交易日，YYYY-MM-DD；不得由年月推导
    pub last_trade_date: String,
}

impl Eq for FutureInstrument {}

impl Hash for FutureInstrument {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.symbol.hash(state);
        self.currency.hash(state);
        self.multiplier.to_bits().hash(state);
        self.lot_size.to_bits().hash(state);
        self.price_tick.to_bits().hash(state);
        self.last_trade_date.hash(state);
    }
}

impl Eq for EquityInstrument {}

impl Hash for EquityInstrument {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.symbol.hash(state);
        self.currency.hash(state);
        self.lot_size.to_bits().hash(state);
        self.t_plus_one.hash(state);
    }
}

impl Eq for SwapInstrument {}

impl Hash for SwapInstrument {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.base.hash(state);
        self.quote.hash(state);
        self.settle.hash(state);
        self.contract_size.to_bits().hash(state);
    }
}

// 手动实现 `Instrument` 的 `Hash`:同 `SwapInstrument` 的考量 ——
// 直接 derive `Hash` 在含有 `f64` 变体时无法编译,而我们已经为
// `SwapInstrument` 提供了位级 Hash,因此 enum 也需要手动实现以保持一致。
impl Hash for Instrument {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // 先用变体判别符区分,再委托给各变体的 Hash 实现
        match self {
            Instrument::Spot(s) => {
                0u8.hash(state);
                s.hash(state);
            }
            Instrument::Swap(s) => {
                1u8.hash(state);
                s.hash(state);
            }
            Instrument::Equity(e) => {
                2u8.hash(state);
                e.hash(state);
            }
            Instrument::Future(f) => {
                3u8.hash(state);
                f.hash(state);
            }
        }
    }
}

impl Instrument {
    /// 基础资产名
    ///
    /// 股票返回证券代码（股票没有加密币对的 base 币种，这里以 symbol 作为
    /// 资产标识）；报价/结算币种统一走 [`Self::quote`]。
    pub fn base(&self) -> &Symbol {
        match self {
            Instrument::Spot(s) => &s.base,
            Instrument::Swap(s) => &s.base,
            Instrument::Equity(e) => &e.symbol,
            Instrument::Future(f) => &f.symbol,
        }
    }

    /// 计价/结算币种
    pub fn quote(&self) -> &Symbol {
        match self {
            Instrument::Spot(s) => &s.quote,
            Instrument::Swap(s) => &s.quote,
            Instrument::Equity(e) => &e.currency,
            Instrument::Future(f) => &f.currency,
        }
    }

    /// 品种 kind（用于 RiskEngine / Portfolio 区分 spot/swap/equity）
    pub fn kind(&self) -> &'static str {
        match self {
            Instrument::Spot(_) => "spot",
            Instrument::Swap(_) => "swap",
            Instrument::Equity(_) => "equity",
            Instrument::Future(_) => "futures",
        }
    }

    /// 0.5.0 新增:人类可读 label(`"BTC/USDT"`),用于 `Position::symbol` 字段填充
    ///
    /// 格式:`{base}/{quote}`(不区分 spot/swap;Symbol 字段只是 human-readable label,
    /// 真正的结构化区分在 `kind`)。
    pub fn label(&self) -> String {
        format!("{}/{}", self.base().as_str(), self.quote().as_str())
    }

    /// 旧 Rust 构造路径的内部路由键。
    ///
    /// 历史引擎的账户/持仓 map 从 `Instrument` 迁移到 `String` 键时，
    /// 必须保证同 base/quote 的 Spot/Swap/Equity 不会互相覆盖 —— 所以
    /// 与 `label()` 不同，**本方法区分 kind 和 Swap 的 settle 类型**：
    /// - Spot            → `"BTC/USDT"`
    /// - Swap(UsdMargin) → `"BTC/USDT:SWAP(usd_margin)"`
    /// - Swap(CoinMargin)→ `"BTC/USDT:SWAP(coin_margin)"`
    /// - Equity          → `"600519/SH:EQUITY"`
    ///
    /// 新 Python/驱动路径的 `*_for_id` 入口应使用显式传入的完整 instrument_id，
    /// 不得通过本函数反查身份。
    pub fn legacy_routing_id(&self) -> String {
        match self {
            Instrument::Spot(s) => {
                format!("{}/{}", s.base.as_str(), s.quote.as_str())
            }
            Instrument::Swap(sw) => {
                let settle_str = match sw.settle {
                    SwapSettle::UsdMargin => "usd_margin",
                    SwapSettle::CoinMargin => "coin_margin",
                };
                format!(
                    "{}/{}:SWAP({})",
                    sw.base.as_str(),
                    sw.quote.as_str(),
                    settle_str
                )
            }
            // Equity 结构里没有 venue；instrument spec 通过 resolver 带入，
            // 但 legacy 路由键只需要区分到品种，同 raw symbol 不同 venue
            // 本来也不会在同一 BacktestEngine 实例里共存
            Instrument::Equity(e) => {
                format!("{}/{}:EQUITY", e.symbol.as_str(), e.currency.as_str())
            }
            Instrument::Future(f) => {
                format!("{}/{}:FUTURE", f.symbol.as_str(), f.currency.as_str())
            }
        }
    }

    /// 0.5.0 新增:从 `Symbol` 派生 `Instrument`(兼容旧 API)
    ///
    /// `Symbol` 格式约定:
    /// - `"BTC-USDT"` 或 `"BTC/USDT"` → base=`BTC`, quote=`USDT`,kind=Spot(默认)
    /// - 其它(空 / 无法解析)→ `Instrument::default()`(空 Spot)
    ///
    /// 用于 `Portfolio::apply_trade(symbol, ...)` 兼容路径;新代码请直接
    /// 构造 `Instrument::Spot` / `Instrument::Swap` 显式指定。
    pub fn from_symbol(symbol: &Symbol) -> Self {
        let raw = symbol.as_str();
        // 兼容 "/"(惯例)和 "-"(旧 OMS 格式)两种分隔符
        let normalized = raw.replace('-', "/");
        let parts: Vec<&str> = normalized.splitn(2, '/').collect();
        match parts.as_slice() {
            [base, quote] if !base.is_empty() && !quote.is_empty() => {
                Instrument::Spot(SpotInstrument {
                    base: Symbol::from(*base),
                    quote: Symbol::from(*quote),
                })
            }
            _ => Instrument::default(),
        }
    }
}

// ─── 0.6.0 新增(Phase 3):`Display` impl(用于 error message / log) ────
//
// 之前 `Instrument` 只 derive `Debug`,调用方在 `thiserror` 错误消息里
// 写 `"{leg1}"` / `pair.leg1.to_string()` 都会编译失败。本次 Phase 3 全面
// `Instrument` 化时一次性补上,语义与 `Instrument::label()` 一致:
//
//   `Spot(SpotInstrument { base: "BTC", quote: "USDT" })` → `"BTC/USDT"`
//   `Swap(SwapInstrument { base: "BTC", quote: "USDT", settle: UsdMargin, contract_size: 1.0 })` → `"BTC/USDT:SWAP"`
//
// 加 `:SWAP` 后缀区分 spot/swap,便于日志/错误一眼看出品种类型(否则
// `BTC/USDT` spot + `BTC/USDT` perp 在错误信息里会无法区分)。
impl std::fmt::Display for Instrument {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Instrument::Spot(_) => write!(f, "{}", self.label()),
            Instrument::Swap(_) => write!(f, "{}:SWAP", self.label()),
            Instrument::Equity(e) => write!(f, "{}:EQUITY", e.symbol),
            Instrument::Future(future) => write!(f, "{}:FUTURE", future.symbol),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn test_spot_instrument_creation() {
        let inst = Instrument::Spot(SpotInstrument {
            base: Symbol::from("BTC"),
            quote: Symbol::from("USDT"),
        });
        assert_eq!(inst.base().as_str(), "BTC");
        assert_eq!(inst.quote().as_str(), "USDT");
    }

    #[test]
    fn test_swap_instrument_creation() {
        let inst = Instrument::Swap(SwapInstrument {
            base: Symbol::from("BTC"),
            quote: Symbol::from("USDT"),
            settle: SwapSettle::UsdMargin,
            contract_size: 1.0,
        });
        assert_eq!(inst.base().as_str(), "BTC");
        assert_eq!(inst.quote().as_str(), "USDT");
    }

    #[test]
    fn test_instrument_equality_and_hash() {
        let a = Instrument::Spot(SpotInstrument {
            base: Symbol::from("BTC"),
            quote: Symbol::from("USDT"),
        });
        let b = a.clone();
        let c = Instrument::Spot(SpotInstrument {
            base: Symbol::from("ETH"),
            quote: Symbol::from("USDT"),
        });
        assert_eq!(a, b);
        assert_ne!(a, c);
        let mut set = HashSet::new();
        set.insert(a);
        set.insert(b);
        set.insert(c);
        assert_eq!(set.len(), 2);
    }

    #[test]
    fn test_swap_instrument_hash_via_bits() {
        // contract_size = 1.0 和 1.0(位相同)应当相等
        let a = Instrument::Swap(SwapInstrument {
            base: Symbol::from("BTC"),
            quote: Symbol::from("USDT"),
            settle: SwapSettle::UsdMargin,
            contract_size: 1.0,
        });
        let b = Instrument::Swap(SwapInstrument {
            base: Symbol::from("BTC"),
            quote: Symbol::from("USDT"),
            settle: SwapSettle::UsdMargin,
            contract_size: 1.0,
        });
        assert_eq!(a, b);
        let mut set = HashSet::new();
        set.insert(a);
        set.insert(b);
        assert_eq!(set.len(), 1, "相同 contract_size bits 应 hash 到同一 slot");
    }

    #[test]
    fn test_instrument_serde_json_spot() {
        let inst = Instrument::Spot(SpotInstrument {
            base: Symbol::from("BTC"),
            quote: Symbol::from("USDT"),
        });
        let json = serde_json::to_string(&inst).unwrap();
        assert!(json.contains("\"kind\":\"spot\""));
        let parsed: Instrument = serde_json::from_str(&json).unwrap();
        assert_eq!(inst, parsed);
    }

    #[test]
    fn test_instrument_serde_json_swap() {
        let inst = Instrument::Swap(SwapInstrument {
            base: Symbol::from("BTC"),
            quote: Symbol::from("USDT"),
            settle: SwapSettle::UsdMargin,
            contract_size: 1.0,
        });
        let json = serde_json::to_string(&inst).unwrap();
        assert!(json.contains("\"kind\":\"swap\""));
        assert!(json.contains("\"settle\":\"UsdMargin\""));
        let parsed: Instrument = serde_json::from_str(&json).unwrap();
        assert_eq!(inst, parsed);
    }
}
