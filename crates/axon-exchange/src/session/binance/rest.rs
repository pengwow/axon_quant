//! REST 共享层：签名 / 公共请求 / fapi 包装（旧冻结壳 `adapters/binance.rs`
//! L125-289 与辅助 impl 的 REST 段落归位）。
//!
//! 方法体逐行沿用冻结壳原实现，仅 `self` 的类型从 `BinanceAdapter` 换为
//! `BinanceSession`（字段面 1:1 承接）；四域文件直接经 `self.xxx()` 调用。

use std::sync::atomic::Ordering;

use hmac::{Hmac, Mac};
use sha2::Sha256;

use crate::error::ExchangeError;
use crate::session::binance::BinanceSession;

type HmacSha256 = Hmac<Sha256>;

/// WS 流类型别名（market.rs 与 user.rs 共用，收在底层避免两处重复声明）。
pub(crate) type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
pub(crate) type WsSink =
    futures_util::stream::SplitSink<WsStream, tokio_tungstenite::tungstenite::Message>;
pub(crate) type WsRead = futures_util::stream::SplitStream<WsStream>;

impl BinanceSession {
    /// HMAC-SHA256 签名
    pub(crate) fn sign(&self, query: &str) -> Result<String, ExchangeError> {
        let mut mac = HmacSha256::new_from_slice(self.config.api_secret.as_bytes())
            .map_err(|e| ExchangeError::AuthenticationFailed(e.to_string()))?;
        mac.update(query.as_bytes());
        Ok(hex::encode(mac.finalize().into_bytes()))
    }

    /// 本机当前时间（毫秒）+ connect 时测得的交易所偏移
    pub(crate) fn now_ms(&self) -> i64 {
        // 统一走 types::now_ms（中立化后的唯一时间入口），带别不过时钟入口
        crate::types::now_ms() + self.time_offset_ms.load(Ordering::Relaxed)
    }

    /// 从交易所 /time 端点校准时钟偏移（毫秒）
    ///
    /// 用往返前后两次本机时间的均值抵消传输时延。失败只告警不阻断连接：
    /// 校准只是降低 -1021 概率的最佳手段，不是下单前置条件。
    pub(crate) async fn calibrate_time_offset(&self) {
        let path = if self.is_futures() {
            "/fapi/v1/time"
        } else {
            "/api/v3/time"
        };
        let url = format!("{}{path}", self.trading_base_url());
        let local_before = crate::types::now_ms();
        let resp = match self.client.get(&url).send().await {
            Ok(resp) => resp,
            Err(_) => {
                tracing::warn!("Binance 时间校准请求失败，签名时间戳继续用本机时钟");
                return;
            }
        };
        let local_after = crate::types::now_ms();
        let body: serde_json::Value = match resp.json().await {
            Ok(body) => body,
            Err(_) => {
                tracing::warn!("Binance 时间校准响应解析失败，签名时间戳继续用本机时钟");
                return;
            }
        };
        if let Some(server) = body["serverTime"].as_i64() {
            let offset = server - (local_before + local_after) / 2;
            self.time_offset_ms.store(offset, Ordering::Relaxed);
            if offset.abs() > 1_000 {
                tracing::warn!(
                    offset_ms = offset,
                    "Binance 本机时钟与交易所偏差超过 1s，已校准签名时间戳"
                );
            }
        }
    }

    /// 构造带签名的查询字符串
    pub(crate) fn signed_query(&self, params: &str) -> Result<String, ExchangeError> {
        let timestamp = self.now_ms();
        let query = if params.is_empty() {
            format!("timestamp={timestamp}")
        } else {
            format!("{params}&timestamp={timestamp}")
        };
        let signature = self.sign(&query)?;
        Ok(format!("{query}&signature={signature}"))
    }

    /// 签名请求核心：发送 + 统一响应解析（429 限流 / 错误体脱敏）
    ///
    /// 时间戳与签名在内部经 `signed_query` 生成，重试时天然拿到新时间戳。
    pub(crate) async fn do_signed(
        &self,
        method: reqwest::Method,
        base_url: &str,
        path: &str,
        params: &str,
    ) -> Result<serde_json::Value, ExchangeError> {
        let query = self.signed_query(params)?;
        let url = format!("{base_url}{path}?{query}");
        let resp = self
            .client
            .request(method, &url)
            .header("X-MBX-APIKEY", self.config.api_key.as_str())
            .send()
            .await
            .map_err(sanitize_network_err)?;
        if resp.status().as_u16() == 429 {
            return Err(rate_limited_from(&resp));
        }
        let status = resp.status();
        // json 解码错误同样会带 URL（含 signature），一并脱敏
        let body: serde_json::Value = resp.json().await.map_err(sanitize_network_err)?;
        if !status.is_success() {
            let code = body["code"].as_i64().unwrap_or(-1);
            let msg = body["msg"].as_str().unwrap_or("unknown error");
            return Err(ExchangeError::ApiError {
                code: code as i32,
                message: msg.to_string(),
            });
        }
        Ok(body)
    }

    /// 所有签名端点的统一出口（REST GET/POST/DELETE、fapi 域）。
    ///
    /// -1021（时间戳超出 recvWindow）自愈：宿主机时钟被跳变式校正（睡眠唤醒 /
    /// NTP 步进）后，connect 期一次性的时间校准会失效，签到请求会连续失败。
    /// 命中 -1021 时重校准交易所时间差再重试一次（时间戳重新生成）；校准请求
    /// 失败不影响重试——用原偏移再试一次也算尽力。仅重试一次，不做退避循环。
    pub(crate) async fn signed_request(
        &self,
        method: reqwest::Method,
        base_url: &str,
        path: &str,
        params: &str,
    ) -> Result<serde_json::Value, ExchangeError> {
        match self.do_signed(method.clone(), base_url, path, params).await {
            Err(ExchangeError::ApiError {
                code: -1021,
                message,
            }) => {
                tracing::warn!(
                    path,
                    error = %message,
                    "Binance -1021 recvWindow 拒绝，重校准时间差后重试一次"
                );
                self.calibrate_time_offset().await;
                self.do_signed(method, base_url, path, params).await
            }
            other => other,
        }
    }

    /// REST GET 请求（签名端点，域随 is_futures 切换）
    pub(crate) async fn rest_get(
        &self,
        path: &str,
        params: &str,
    ) -> Result<serde_json::Value, ExchangeError> {
        self.signed_request(reqwest::Method::GET, self.trading_base_url(), path, params)
            .await
    }

    /// REST POST 请求（下单）
    ///
    /// 参数全部放在 query string 里：Binance 的签名覆盖「query + form body」的
    /// 全部参数，只把 timestamp 放进 query、其余放 body 会导致签名与交易所算出的
    /// 不一致（-1022）。query 方式现货与合约端点都接受。
    pub(crate) async fn rest_post(
        &self,
        path: &str,
        params: &str,
    ) -> Result<serde_json::Value, ExchangeError> {
        self.signed_request(reqwest::Method::POST, self.trading_base_url(), path, params)
            .await
    }

    /// REST DELETE 请求（撤单）
    pub(crate) async fn rest_delete(
        &self,
        path: &str,
        params: &str,
    ) -> Result<serde_json::Value, ExchangeError> {
        self.signed_request(
            reqwest::Method::DELETE,
            self.trading_base_url(),
            path,
            params,
        )
        .await
    }

    /// REST PUT 请求（cancelReplace 原子改单）
    ///
    /// 签名口径与 rest_post 相同：参数全量进 query string（仅合约 /fapi/v1/order）。
    pub(crate) async fn rest_put(
        &self,
        path: &str,
        params: &str,
    ) -> Result<serde_json::Value, ExchangeError> {
        self.signed_request(reqwest::Method::PUT, self.trading_base_url(), path, params)
            .await
    }

    /// 是否走合约端点（USDⓈ-M）。判定收口在 `BinanceEndpoints::from_config`
    /// （品牌判定属品牌区），会话内只读。
    pub(crate) fn is_futures(&self) -> bool {
        self.endpoints.futures_rest
    }

    /// 交易域基础 URL：合约走 fapi，现货保持 `rest_base_url`
    ///
    /// 签名类端点（下单 / 撤单 / 持仓）跟 `is_futures()` 一起切换域；这样
    /// `rest_base_url` 写现货域的配置也不会串域。
    pub(crate) fn trading_base_url(&self) -> &str {
        if self.is_futures() {
            &self.endpoints.fapi_base_url
        } else {
            &self.config.rest_base_url
        }
    }

    /// 拿合约 base URL（推断收口在 endpoints，签名请求统一经此取值）
    pub(crate) fn fapi_base_url(&self) -> &str {
        &self.endpoints.fapi_base_url
    }

    /// 签名 GET 请求到 fapi（统一走 signed_request，含 -1021 自愈）
    pub(crate) async fn fapi_get(
        &self,
        path: &str,
        params: &str,
    ) -> Result<serde_json::Value, ExchangeError> {
        self.signed_request(reqwest::Method::GET, self.fapi_base_url(), path, params)
            .await
    }

    /// 签名 POST 请求到 fapi（统一走 signed_request，含 -1021 自愈）
    pub(crate) async fn fapi_post(
        &self,
        path: &str,
        params: &str,
    ) -> Result<serde_json::Value, ExchangeError> {
        self.signed_request(reqwest::Method::POST, self.fapi_base_url(), path, params)
            .await
    }

    /// 公共 GET(无签名)用于公开端点如 fundingRate / openInterest
    pub(crate) async fn fapi_get_public(
        &self,
        path: &str,
        params: &str,
    ) -> Result<serde_json::Value, ExchangeError> {
        let url = if params.is_empty() {
            format!("{}{path}", self.fapi_base_url())
        } else {
            format!("{}{path}?{params}", self.fapi_base_url())
        };
        let resp = self.client.get(&url).send().await?;
        let status = resp.status();
        let body: serde_json::Value = resp.json().await?;
        if !status.is_success() {
            return Err(ExchangeError::ApiError {
                code: status.as_u16() as i32,
                message: body.to_string(),
            });
        }
        Ok(body)
    }
}

/// reqwest 错误 → Network：清掉 URL 再透出
///
/// reqwest 错误的 Display 会带完整请求 URL，签名端点 URL 里含 signature，
/// 直接透出会把签名泄露进日志 / 错误链路（WS 侧已脱敏，REST 同样要脱）。
pub(crate) fn sanitize_network_err(e: reqwest::Error) -> ExchangeError {
    ExchangeError::Network(e.without_url())
}

/// 429 限流响应 → RateLimited：带 Retry-After（缺失兜底 1s）
pub(crate) fn rate_limited_from(resp: &reqwest::Response) -> ExchangeError {
    let wait_ms = resp
        .headers()
        .get("Retry-After")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse().ok())
        .map(|s: u64| s * 1000)
        .unwrap_or(1000);
    ExchangeError::RateLimited { wait_ms }
}
