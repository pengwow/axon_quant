//! 会话提供方：品牌实现注册表。新交易所接入 = 实现适配层 + 注册 Provider，零核心改动。

use crate::ability::session::ExchangeSession;
use crate::ability::types::Result;
use crate::types::ExchangeConfig;
use async_trait::async_trait;

/// 会话工厂：从中立 config 装配品牌会话。
#[async_trait]
pub trait AdapterProvider: Send + Sync {
    fn name(&self) -> &'static str;
    async fn create_session(&self, config: ExchangeConfig) -> Result<Box<dyn ExchangeSession>>;
}

/// 注册表：静态在案（YAGNI：不运行期注入，新交易所在本文件补一行 match arm）。
///
/// "未注册交易所"用现有 ParseError 承载（计划原稿设想的 ExchangeError::Config
/// 变体不存在，且 §0.6 禁止动 error.rs 枚举）。
pub fn provider_for(exchange: &str) -> Result<&'static dyn AdapterProvider> {
    match exchange {
        "binance" => Ok(&crate::session::BinanceProvider),
        "okx" => Ok(&crate::session::OkxProvider),
        // ponytail: 静态 match 而非动态注册——当前仅 2 家，第三次接入时再引运行期注册
        _ => Err(crate::error::ExchangeError::ParseError(format!(
            "no provider registered for '{exchange}'"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registered_exchanges_resolve() {
        assert_eq!(provider_for("binance").unwrap().name(), "binance");
        assert_eq!(provider_for("okx").unwrap().name(), "okx");
    }

    #[test]
    fn unregistered_exchange_is_parse_error() {
        // Ok 侧是 &dyn AdapterProvider（无 Debug），取 err 侧断言而非 unwrap_err。
        let err = provider_for("bybit").err().unwrap();
        assert!(matches!(err, crate::error::ExchangeError::ParseError(_)));
    }

    #[tokio::test]
    async fn create_session_binds_named_session() {
        // 会话构造无网络副作用，可直接验证"注册名 → 品牌会话"接线。
        for (name, exchange_id, rest) in [
            (
                "binance",
                crate::types::ExchangeId::Binance,
                "https://testnet.binancefuture.com",
            ),
            ("okx", crate::types::ExchangeId::Okx, "https://www.okx.com"),
        ] {
            let config = ExchangeConfig {
                exchange_id,
                api_key: "k".into(),
                api_secret: "s".into(),
                passphrase: None,
                testnet: true,
                rest_base_url: rest.into(),
                ws_url: "wss://example.com/ws".into(),
                rate_limit: crate::types::RateLimitConfig {
                    requests_per_second: 10,
                    orders_per_minute: 60,
                    ws_messages_per_second: 50,
                },
                reconnect: crate::types::ReconnectConfig {
                    max_retries: 1,
                    initial_backoff: std::time::Duration::from_millis(100),
                    max_backoff: std::time::Duration::from_secs(1),
                    backoff_multiplier: 2.0,
                    circuit_breaker_threshold: 1,
                    circuit_breaker_reset: std::time::Duration::from_secs(1),
                },
                proxy: None,
                position_endpoint: "/fapi/v2/positionRisk".into(),
                fapi_base_url: None,
                spot_base_url: None,
            };
            let session = provider_for(name)
                .unwrap()
                .create_session(config)
                .await
                .unwrap();
            assert_eq!(session.exchange().to_string(), name);
        }
    }
}
