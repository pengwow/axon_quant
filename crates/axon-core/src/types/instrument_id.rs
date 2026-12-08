//! 跨市场统一标的标识 `SYMBOL.VENUE`。
//!
//! 它是身份值对象，不包含合约乘数、到期日等规格；交易所原始代码使用
//! `ExchangeSymbol` 或适配器层的 `Symbol`，不能与本类型混用。

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// 由最后一个 `.` 分隔 symbol 与 venue，因此 `BRK.B.XNYS` 的 symbol 为 `BRK.B`。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct InstrumentId(String);

/// InstrumentId 解析错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstrumentIdError {
    /// 缺少分隔符、symbol 或 venue。
    MissingSeparatorOrParts,
    /// 含空白。
    InvalidCharacters,
}

impl fmt::Display for InstrumentIdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingSeparatorOrParts => {
                write!(f, "instrument_id 必须为 SYMBOL.VENUE，且两段非空")
            }
            Self::InvalidCharacters => write!(f, "instrument_id 不能含空白"),
        }
    }
}

impl std::error::Error for InstrumentIdError {}

impl InstrumentId {
    /// 解析并大写化 ID；保留 symbol 内部的 `.`、`-`、`_`。
    pub fn new(value: &str) -> Result<Self, InstrumentIdError> {
        let text = value.trim().to_ascii_uppercase();
        let Some((symbol, venue)) = text.rsplit_once('.') else {
            return Err(InstrumentIdError::MissingSeparatorOrParts);
        };
        if symbol.is_empty() || venue.is_empty() {
            return Err(InstrumentIdError::MissingSeparatorOrParts);
        }
        if text.chars().any(char::is_whitespace) {
            return Err(InstrumentIdError::InvalidCharacters);
        }
        Ok(Self(format!("{symbol}.{venue}")))
    }

    /// 从已知 symbol/venue 构造。
    pub fn from_parts(symbol: &str, venue: &str) -> Result<Self, InstrumentIdError> {
        Self::new(&format!("{symbol}.{venue}"))
    }

    /// 完整合约代码，如 `BTCUSDT-PERP`、`IF2512`、`BRK.B`。
    pub fn symbol(&self) -> &str {
        self.0.rsplit_once('.').expect("validated").0
    }

    /// 交易所或 MIC 代码。
    pub fn venue(&self) -> &str {
        self.0.rsplit_once('.').expect("validated").1
    }

    /// 字符串形式。
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for InstrumentId {
    type Err = InstrumentIdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl fmt::Display for InstrumentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_preserves_internal_dots() {
        let id = InstrumentId::new("brk.b.xnys").unwrap();
        assert_eq!(id.symbol(), "BRK.B");
        assert_eq!(id.venue(), "XNYS");
        assert_eq!(id.as_str(), "BRK.B.XNYS");
    }

    #[test]
    fn parses_crypto_and_futures_examples() {
        for value in [
            "BTCUSDT.BINANCE",
            "BTCUSDT-PERP.BINANCE",
            "600000.XSHG",
            "IF2512.CFFEX",
        ] {
            assert_eq!(InstrumentId::new(value).unwrap().as_str(), value);
        }
    }

    #[test]
    fn last_dot_is_the_venue_separator() {
        let id = InstrumentId::new("BTCUSDT.BINANCE.EXTRA").unwrap();
        assert_eq!(id.symbol(), "BTCUSDT.BINANCE");
        assert_eq!(id.venue(), "EXTRA");
    }

    #[test]
    fn rejects_invalid_ids() {
        for value in ["", "BTCUSDT", ".BINANCE", "BTCUSDT.", "BTC USDT.BINANCE"] {
            assert!(InstrumentId::new(value).is_err(), "{value}");
        }
    }

    #[test]
    fn serde_uses_plain_string() {
        let id = InstrumentId::new("BTCUSDT-PERP.BINANCE").unwrap();
        assert_eq!(
            serde_json::to_string(&id).unwrap(),
            "\"BTCUSDT-PERP.BINANCE\""
        );
    }
}
