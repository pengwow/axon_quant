//! Binance 品牌端点集：基址与路径推断在此收口（品牌判定属品牌区）。
//!
//! 旧 `ExchangeConfig` 的 `fapi_base_url` / `spot_base_url` / `position_endpoint`
//! 三个品牌字段已下沉到此（Task 0.9 破坏性中立化）：
//! - 合约/现货基址按 `rest_base_url` 是否直接指向合约域裁决，覆写能力随字段删除；
//!   `rest_base_url` 与 `ws_url` 指到 `binancefuture` 域时视为合约配置。
//! - 持仓端点恒为合约 positionRisk，现货场景由消费方按 `futures_rest` 主动跳过。
//! - 用户数据流 WS 基址按 `testnet` 推断（旧自由函数 `user_stream_ws_base` 收编）。

use crate::types::ExchangeConfig;

/// Binance 端点集（构造期一次性推断，会话内只读）。
pub(crate) struct BinanceEndpoints {
    /// 合约（USDⓈ-M）REST 基址
    pub fapi_base_url: String,
    /// 现货 REST 基址
    pub spot_base_url: String,
    /// 用户数据流（listenKey）WS 基址
    pub user_stream_ws: String,
    /// 持仓查询 REST 路径（合约 positionRisk）
    pub positions_path: String,
    /// `rest_base_url` 是否直接落在合约域：签名类端点（下单/撤单/持仓）据此
    /// 与现货域切分，`rest_base_url` 写现货域的配置不会串到 fapi。
    pub futures_rest: bool,
}

impl BinanceEndpoints {
    /// 从配置推导全部端点；纯字符串工作，无网络副作用。
    // ponytail: URL 常量落在本文件、config 不携带域名——多站点/自建代理时
    // 显式 override 的正路是 ExchangeConfig 增加 per-venue 段，而非恢复旧品牌字段。
    pub fn from_config(config: &ExchangeConfig) -> Self {
        let base = config.rest_base_url.trim_end_matches('/').to_string();
        // 旧 is_futures 的裁决口径：rest_base_url / ws_url 任一指向 binancefuture
        // 域，或（旧字段的）显式 fapi 覆写——显式字段随中立化删除，这里保留两条
        // URL 嗅探。
        let futures_rest = base.contains("fapi")
            || base.contains("binancefuture")
            || config.ws_url.contains("binancefuture");
        let fapi_base_url = if futures_rest {
            base.clone()
        } else if config.testnet {
            "https://testnet.binancefuture.com".into()
        } else {
            "https://fapi.binance.com".into()
        };
        // 现货基址：rest_base_url 已是现货域时直接复用（代理/备用域名场景现货与
        // 账户查询同主机）；否则按 testnet 推断。旧 `spot_base_url_or_default`
        // 的显式覆写分支随字段删除。
        let spot_base_url = if futures_rest {
            if config.testnet {
                "https://testnet.binance.vision".into()
            } else {
                "https://api.binance.com".into()
            }
        } else {
            base
        };
        // 用户数据流 WS 入口：testnet 实测可用的是 fstream.binancefuture.com，
        // 生产是 fstream.binance.com；两者路径都是 /ws/<listenKey>（原自由函数
        // user_stream_ws_base 收编，URL 逐字符保真）。
        let user_stream_ws = if config.testnet {
            "wss://fstream.binancefuture.com/ws".into()
        } else {
            "wss://fstream.binance.com/ws".into()
        };
        Self {
            fapi_base_url,
            spot_base_url,
            user_stream_ws,
            positions_path: "/fapi/v2/positionRisk".into(),
            futures_rest,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{RateLimitConfig, ReconnectConfig};
    use std::time::Duration;

    fn base_config(rest: &str, ws: &str, testnet: bool) -> ExchangeConfig {
        ExchangeConfig {
            exchange_id: crate::types::ExchangeId::Binance,
            api_key: "k".into(),
            api_secret: "s".into(),
            passphrase: None,
            testnet,
            rest_base_url: rest.into(),
            ws_url: ws.into(),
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
        }
    }

    /// 旧 is_futures 的两条 URL 嗅探语义保真：rest_base_url / ws_url 指到
    /// binancefuture 域即合约配置。
    #[test]
    fn futures_rest_true_when_rest_base_url_is_binancefuture() {
        let cfg = base_config(
            "https://testnet.binancefuture.com",
            "wss://example.com/ws",
            true,
        );
        let ep = BinanceEndpoints::from_config(&cfg);
        assert!(ep.futures_rest);
        assert_eq!(ep.fapi_base_url, "https://testnet.binancefuture.com");
    }

    #[test]
    fn futures_rest_true_when_ws_url_is_binancefuture() {
        let cfg = base_config(
            "https://api.binance.com",
            "wss://stream.binancefuture.com/ws",
            false,
        );
        assert!(BinanceEndpoints::from_config(&cfg).futures_rest);
    }

    #[test]
    fn futures_rest_false_when_spot_rest_base_url() {
        let cfg = base_config(
            "https://api.binance.com",
            "wss://stream.binance.com/ws",
            false,
        );
        let ep = BinanceEndpoints::from_config(&cfg);
        assert!(!ep.futures_rest);
        // 现货域配置：合约基址按 testnet 推断，现货直接复用 rest_base_url
        assert_eq!(ep.fapi_base_url, "https://fapi.binance.com");
        assert_eq!(ep.spot_base_url, "https://api.binance.com");
    }

    #[test]
    fn spot_inferred_from_testnet_when_rest_is_futures() {
        let cfg = base_config(
            "https://testnet.binancefuture.com",
            "wss://example.com/ws",
            true,
        );
        let ep = BinanceEndpoints::from_config(&cfg);
        assert_eq!(ep.spot_base_url, "https://testnet.binance.vision");
        assert_eq!(ep.user_stream_ws, "wss://fstream.binancefuture.com/ws");
    }

    #[test]
    fn prod_user_stream_ws_inferred() {
        let cfg = base_config("https://fapi.binance.com", "wss://example.com/ws", false);
        assert_eq!(
            BinanceEndpoints::from_config(&cfg).user_stream_ws,
            "wss://fstream.binance.com/ws"
        );
    }
}
