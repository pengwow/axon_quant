//! 端点装配（原 Task 0.4 Step 3 的加法项，随 Task 0.3 过桥提前落位）。
//!
//! 品牌字段按修订裁定暂留冻结层 ExchangeConfig（只读不删）；Task 0.9 拆桥时
//! 会话装配统一改从本文件取端点，此前整个文件处于 dead_code 状态（本模块内
//! 局部 allow，不给 crate 全局开洞）。

#![allow(dead_code)]

use crate::types::ExchangeConfig;

/// REST 基址常量（testnet/prod 二选一，不含任何密钥）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BinanceEndpoints {
    /// 现货 REST 基址（签名端点 /api/v3 必须与合约 /fapi 域分离）
    pub spot_base_url: String,
    /// USDⓈ-M 合约 REST 基址
    pub fapi_base_url: String,
}

impl BinanceEndpoints {
    pub const SPOT: &str = "https://api.binance.com";
    pub const SPOT_TESTNET: &str = "https://testnet.binance.vision";
    pub const FUTURES: &str = "https://fapi.binance.com";
    pub const FUTURES_TESTNET: &str = "https://testnet.binancefuture.com";

    /// 从中立 config 派生品牌端点：显式覆盖字段优先，缺省按 testnet 标志推断——
    /// 与冻结层 ExchangeConfig::spot_base_url_or_default 的优先级口径一致。
    pub(crate) fn from_config(config: &ExchangeConfig) -> Self {
        let spot_default = if config.testnet {
            Self::SPOT_TESTNET
        } else {
            Self::SPOT
        };
        let futures_default = if config.testnet {
            Self::FUTURES_TESTNET
        } else {
            Self::FUTURES
        };
        let spot_base_url = config
            .spot_base_url
            .clone()
            .unwrap_or_else(|| spot_default.to_string());
        let fapi_base_url = config
            .fapi_base_url
            .clone()
            .unwrap_or_else(|| futures_default.to_string());
        Self {
            spot_base_url,
            fapi_base_url,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{RateLimitConfig, ReconnectConfig};
    use std::time::Duration;

    fn config(testnet: bool) -> ExchangeConfig {
        ExchangeConfig {
            exchange_id: crate::types::ExchangeId::Binance,
            api_key: "k".into(),
            api_secret: "s".into(),
            passphrase: None,
            testnet,
            rest_base_url: "https://testnet.binancefuture.com".into(),
            ws_url: "wss://example.com/ws".into(),
            rate_limit: RateLimitConfig {
                requests_per_second: 10,
                orders_per_minute: 60,
                ws_messages_per_second: 50,
            },
            reconnect: ReconnectConfig {
                max_retries: 1,
                initial_backoff: Duration::from_millis(100),
                max_backoff: Duration::from_secs(1),
                backoff_multiplier: 2.0,
                circuit_breaker_threshold: 1,
                circuit_breaker_reset: Duration::from_secs(1),
            },
            proxy: None,
            position_endpoint: "/fapi/v2/positionRisk".into(),
            fapi_base_url: None,
            spot_base_url: None,
        }
    }

    #[test]
    fn testnet_flag_picks_testnet_endpoints() {
        let ep = BinanceEndpoints::from_config(&config(true));
        assert_eq!(ep.spot_base_url, BinanceEndpoints::SPOT_TESTNET);
        assert_eq!(ep.fapi_base_url, BinanceEndpoints::FUTURES_TESTNET);
        let prod = BinanceEndpoints::from_config(&config(false));
        assert_eq!(prod.spot_base_url, BinanceEndpoints::SPOT);
        assert_eq!(prod.fapi_base_url, BinanceEndpoints::FUTURES);
    }

    #[test]
    fn explicit_override_wins_over_testnet_inference() {
        let mut c = config(true);
        c.fapi_base_url = Some("https://custom-fapi.example.com".into());
        let ep = BinanceEndpoints::from_config(&c);
        assert_eq!(ep.fapi_base_url, "https://custom-fapi.example.com");
    }
}
