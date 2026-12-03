//! 传输层共享设施：WSS 连接（rustls/代理/超时）与跨交易所共享解析器。
//!
//! - `okx`：OKX V5 会话内的 WSS/REST 细节
//! - 本模块自身是共享底座：`connect_wss`（rustls 显式 provider + HTTP CONNECT 代理）、
//!   `MARKET_STREAM_READY_TIMEOUT`、`parse_positions_from_json`
//!
//! 品牌会话实现已归位 `session/<交易所>/`（Task 0.9），此处不再挂品牌模块。

pub mod okx;

use crate::types::{Position, Side, Symbol};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite;

/// WSS 握手超时。tokio-tungstenite 的 TCP/TLS 握手默认无超时：SYN 黑洞
/// （域名路由级丢包，实测 testnet stream/fstream 域名会独立发生）会让
/// connect_async 无限挂起，上层只能靠看门狗兜底且错误信息为空。
/// 15s 覆盖实测最慢的健康握手（5.4s）再留余量。
const WSS_HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// CONNECT 隧道建立超时（TCP + CONNECT 往返）。
const PROXY_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// 行情流就绪等待窗口：connect 在此窗口内等不到行情 WS 建立即失败（fail-fast）。
/// 行情不通时若照旧「spawn 监督任务就返回 Ok」，交易循环拿不到任何 bar，
/// worker 状态 running 却永不动单（假活）。20s = 一次 WSS 握手超时(15s，
/// 见 connect_wss) + 一次初始退避的余量；慢网络下的健康握手（实测 5.4s）
/// 不受影响，真黑洞场景由 Python 侧 connect 重试衔接。
pub(crate) const MARKET_STREAM_READY_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(20);

/// 从 reqwest/ExchangeConfig 的 proxy URL 里解析 host:port。
///
/// reqwest proxy 支持 `http://host:port` / `http://user:pass@host:port` / `host:port` 三种格式；
/// 只提取连接隧道需要的 host:port，忽略 scheme（CONNECT 隧道的目标协议在 WSS URL 里）。
fn proxy_host_port(proxy_url: &str) -> Option<(&str, u16)> {
    // 先剥掉 scheme
    let stripped = proxy_url
        .strip_prefix("http://")
        .or_else(|| proxy_url.strip_prefix("https://"))
        .unwrap_or(proxy_url);
    // 再剥掉 user:pass@
    let host_part = stripped
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(stripped);
    // 最后 host:port
    host_part
        .split_once(':')
        .and_then(|(h, p)| p.parse::<u16>().ok().map(|port| (h, port)))
}

/// 从 tungstenite ClientRequest 里提取目标 host 和 port。
fn target_host_port<R: tungstenite::client::IntoClientRequest + Unpin + Clone>(
    request: &R,
) -> Option<(String, u16)> {
    let req = tungstenite::client::IntoClientRequest::into_client_request(request.clone()).ok()?;
    let uri = req.uri();
    let host = uri.host()?.to_string();
    // WSS 默认 443
    let port = uri.port_u16().unwrap_or(443);
    Some((host, port))
}

/// 建立 HTTP CONNECT 隧道：TCP 连代理 → 发 CONNECT → 等 200 → 返回已打通的 TcpStream。
///
/// 之后调用方在这条 socket 上做 TLS + WSS，代理只负责透传。
async fn connect_via_proxy(
    proxy_url: &str,
    target_host: &str,
    target_port: u16,
) -> std::io::Result<tokio::net::TcpStream> {
    let (proxy_host, proxy_port) = proxy_host_port(proxy_url).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid proxy url: {proxy_url}"),
        )
    })?;

    let mut stream = tokio::time::timeout(
        PROXY_CONNECT_TIMEOUT,
        tokio::net::TcpStream::connect((proxy_host, proxy_port)),
    )
    .await
    .map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("proxy tcp connect timeout ({PROXY_CONNECT_TIMEOUT:?})"),
        )
    })??;

    let connect_req = format!(
        "CONNECT {target_host}:{target_port} HTTP/1.1\r\nHost: {target_host}:{target_port}\r\n\r\n"
    );
    stream.write_all(connect_req.as_bytes()).await?;

    // 读响应头直到 \r\n\r\n
    let mut buf = Vec::with_capacity(512);
    let mut tmp = [0u8; 1];
    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "proxy closed during CONNECT handshake",
            ));
        }
        buf.push(tmp[0]);
        if buf.ends_with(b"\r\n\r\n") {
            break;
        }
        if buf.len() > 2048 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "proxy CONNECT response too large",
            ));
        }
    }

    // 校验第一行 `HTTP/1.1 200 ...`
    let resp_str = String::from_utf8_lossy(&buf);
    let first_line = resp_str.lines().next().unwrap_or("");
    if !first_line.contains("200") {
        return Err(std::io::Error::other(format!(
            "proxy CONNECT rejected: {first_line}"
        )));
    }

    Ok(stream)
}

/// 共享 rustls ClientConfig 构造（有/无 proxy 两条路径复用）。
fn build_rustls_config() -> std::sync::Arc<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    std::sync::Arc::new(
        rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .expect("ring provider 必然支持默认版本集（TLS1.2 + TLS1.3）")
        .with_root_certificates(roots)
        .with_no_client_auth(),
    )
}

/// 建立 WSS 连接，TLS 显式使用 ring CryptoProvider
///
/// 不能用裸 `connect_async`：其内部 `ClientConfig::builder()` 依赖 rustls 的
/// crate feature 自动选择 provider，而 tokio-tungstenite 拉入的 rustls 不带任何
/// provider feature，在 pyo3 .so 构建图里首次 WSS 连接即 panic（REST 走 reqwest
/// 自带 provider 链不受影响，所以 cargo test 侧 feature unification 下从未暴露）。
/// `builder_with_provider` 显式指定后与进程级 default、全局 feature 解析均解耦。
///
/// 协议版本用 rustls 默认集（TLS1.2 + TLS1.3），不能强制 TLS1.3：
/// Binance WS 服务器（stream / fstream）默认协商 TLS1.2，强制 1.3 会在客户端
/// 本地直接报 PeerIncompatible::ServerTlsVersionIsDisabledByOurConfig 并无限
/// 重试失败（testnet 演练实测根因）。
///
/// **代理路径**：exchange_config.proxy 走 HTTP REST 时 reqwest 自动生效，但
/// tokio-tungstenite 裸连不读系统代理。proxy_url 为 Some 时先走 HTTP CONNECT
/// 隧道，再在隧道上做 TLS + WSS；None 时保持原有裸连逻辑不变。
#[allow(clippy::result_large_err)]
pub(crate) async fn connect_wss<R>(
    request: R,
    proxy_url: Option<&str>,
) -> tungstenite::Result<(
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    tungstenite::handshake::client::Response,
)>
where
    R: tungstenite::client::IntoClientRequest + Unpin,
{
    let rustls_config = build_rustls_config();

    // 无代理：原有裸连路径，直接交给 tungstenite 自己建 TCP+TLS
    let Some(proxy_url) = proxy_url else {
        return tokio::time::timeout(
            WSS_HANDSHAKE_TIMEOUT,
            tokio_tungstenite::connect_async_tls_with_config(
                request,
                None,
                false,
                Some(tokio_tungstenite::Connector::Rustls(rustls_config.clone())),
            ),
        )
        .await
        .map_err(|_| {
            tungstenite::Error::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "wss handshake timeout after 15s",
            ))
        })?;
    };

    // 有代理：手动 TCP → CONNECT 隧道 → TLS → tungstenite WSS handshake
    // 先把 request 变成 ClientRequest，同时拿到 target host（TLS SNI 和 CONNECT 都需要）
    let client_req = request
        .into_client_request()
        .map_err(|e| tungstenite::Error::Io(std::io::Error::other(e)))?;
    let (target_host, target_port) = target_host_port(&client_req).ok_or_else(|| {
        tungstenite::Error::Io(std::io::Error::other(
            "cannot extract target host from request",
        ))
    })?;

    let tcp = tokio::time::timeout(WSS_HANDSHAKE_TIMEOUT, async {
        connect_via_proxy(proxy_url, &target_host, target_port).await
    })
    .await
    .map_err(|_| {
        tungstenite::Error::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "wss proxy connect timeout after 15s",
        ))
    })??;

    // TLS 握手：在代理隧道上做 rustls，SNI 用 target host
    let tls_connector = tokio_rustls::TlsConnector::from(rustls_config);
    let domain = rustls::pki_types::ServerName::try_from(target_host.clone())
        .map_err(|e| tungstenite::Error::Io(std::io::Error::other(e)))?;
    let tls_stream =
        tokio::time::timeout(WSS_HANDSHAKE_TIMEOUT, tls_connector.connect(domain, tcp))
            .await
            .map_err(|_| {
                tungstenite::Error::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "wss tls handshake timeout through proxy after 15s",
                ))
            })??;

    // 在 TLS 流上做 tungstenite WSS handshake（用不带 tls 的 client_async，因为 TLS 已就位）
    // 先把 TlsStream 包成 MaybeTlsStream::Rustls，让返回类型对齐函数签名里的 S
    let wrapped = tokio_tungstenite::MaybeTlsStream::Rustls(tls_stream);
    let (ws_stream, response) = tokio::time::timeout(
        WSS_HANDSHAKE_TIMEOUT,
        tokio_tungstenite::client_async(client_req, wrapped),
    )
    .await
    .map_err(|_| {
        tungstenite::Error::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "wss handshake timeout through proxy after 15s",
        ))
    })??;

    Ok((ws_stream, response))
}

/// 共享的持仓 JSON 解析器
///
/// 支持两种 schema：
/// - OKX：`{ "instId": "BTC-USDT", "posSide": "long", "pos": "0.1", "avgPx": "50000", "upl": "10" }`
/// - Binance 合约：`{ "symbol": "BTCUSDT", "positionAmt": "0.1", "entryPrice": "50000", "unRealizedProfit": "10" }`
///
/// 解析失败（字段缺失或类型错误）的条目会被静默跳过，不影响其他条目。
pub fn parse_positions_from_json(arr: &[serde_json::Value]) -> Vec<Position> {
    arr.iter().filter_map(parse_one_position).collect()
}

/// 解析单条持仓
fn parse_one_position(d: &serde_json::Value) -> Option<Position> {
    // 优先识别 OKX 字段，其次 Binance
    let inst_id = d
        .get("instId")
        .and_then(|v| v.as_str())
        .or_else(|| d.get("symbol").and_then(|v| v.as_str()))?;

    // 数量：OKX 用 "pos"，Binance 用 "positionAmt"
    let pos_str = d
        .get("pos")
        .and_then(|v| v.as_str())
        .or_else(|| d.get("positionAmt").and_then(|v| v.as_str()))?;
    let qty_raw: rust_decimal::Decimal = pos_str.parse().ok()?;
    if qty_raw.is_zero() {
        return None;
    }

    // 方向：OKX 用 posSide，Binance 由 positionAmt 符号推断
    let side = if let Some(s) = d.get("posSide").and_then(|v| v.as_str()) {
        match s {
            "long" => Side::Buy,
            "short" => Side::Sell,
            // net / 其他：按数量符号推断
            _ => {
                if qty_raw >= rust_decimal::Decimal::ZERO {
                    Side::Buy
                } else {
                    Side::Sell
                }
            }
        }
    } else if qty_raw >= rust_decimal::Decimal::ZERO {
        Side::Buy
    } else {
        Side::Sell
    };

    // 平均入场价：OKX avgPx / Binance entryPrice
    let avg_entry_price: rust_decimal::Decimal = d
        .get("avgPx")
        .and_then(|v| v.as_str())
        .or_else(|| d.get("entryPrice").and_then(|v| v.as_str()))?
        .parse()
        .ok()?;

    // 未实现盈亏：OKX upl / Binance unRealizedProfit
    let unrealized_pnl: rust_decimal::Decimal = d
        .get("upl")
        .and_then(|v| v.as_str())
        .or_else(|| d.get("unRealizedProfit").and_then(|v| v.as_str()))
        .and_then(|s| s.parse().ok())
        .unwrap_or_default();

    // 富化字段：字段缺失（现货 / 旧版本回报）时保持 None，不阻塞基本持仓语义
    let dec_or_none = |keys: &[&str]| -> Option<rust_decimal::Decimal> {
        keys.iter().find_map(|k| {
            d.get(*k)
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse().ok())
        })
    };
    let leverage = dec_or_none(&["leverage"]); // OKX: lever 暂不映射，见下
    let leverage = leverage.or_else(|| dec_or_none(&["lever"]));
    let mark_price = dec_or_none(&["markPrice", "markPx"]);
    let liquidation_price = dec_or_none(&["liquidationPrice", "liqPx"]);
    let break_even_price = dec_or_none(&["breakEvenPrice"]); // OKX 无对应字段
    // OKX 初始保证金原生字段是 imr；margin 是保证金余额（逐仓下含已结算调整），
    // 口径偏大，不能做 initial_margin 的回退
    let initial_margin = dec_or_none(&["initialMargin", "imr"]);

    Some(Position {
        symbol: Symbol::new(inst_id),
        side,
        // 数量取绝对值，方向由 side 字段表达
        quantity: qty_raw.abs(),
        avg_entry_price,
        unrealized_pnl,
        leverage,
        mark_price,
        liquidation_price,
        break_even_price,
        initial_margin,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal::Decimal;
    use std::str::FromStr;

    #[test]
    fn test_parse_okx_long_position() {
        let arr = vec![serde_json::json!({
            "instId": "BTC-USDT",
            "posSide": "long",
            "pos": "0.1",
            "avgPx": "50000",
            "upl": "10.5"
        })];
        let positions = parse_positions_from_json(&arr);
        assert_eq!(positions.len(), 1);
        let p = &positions[0];
        assert_eq!(p.symbol, Symbol::new("BTC-USDT"));
        assert_eq!(p.side, Side::Buy);
        assert_eq!(p.quantity, Decimal::from_str("0.1").unwrap());
        assert_eq!(p.avg_entry_price, Decimal::from_str("50000").unwrap());
        assert_eq!(p.unrealized_pnl, Decimal::from_str("10.5").unwrap());
    }

    #[test]
    fn test_parse_okx_short_position() {
        let arr = vec![serde_json::json!({
            "instId": "ETH-USDT",
            "posSide": "short",
            "pos": "-0.5",
            "avgPx": "3000",
            "upl": "-5"
        })];
        let positions = parse_positions_from_json(&arr);
        assert_eq!(positions.len(), 1);
        let p = &positions[0];
        assert_eq!(p.side, Side::Sell);
        assert_eq!(p.quantity, Decimal::from_str("0.5").unwrap()); // abs
    }

    #[test]
    fn test_parse_binance_contract_position() {
        let arr = vec![serde_json::json!({
            "symbol": "BTCUSDT",
            "positionAmt": "0.01",
            "entryPrice": "60000",
            "unRealizedProfit": "5"
        })];
        let positions = parse_positions_from_json(&arr);
        assert_eq!(positions.len(), 1);
        let p = &positions[0];
        assert_eq!(p.symbol, Symbol::new("BTCUSDT"));
        assert_eq!(p.side, Side::Buy);
        assert_eq!(p.quantity, Decimal::from_str("0.01").unwrap());
    }

    #[test]
    fn test_parse_skips_zero_position() {
        let arr = vec![serde_json::json!({
            "instId": "XRP-USDT",
            "posSide": "net",
            "pos": "0",
            "avgPx": "0.5",
            "upl": "0"
        })];
        let positions = parse_positions_from_json(&arr);
        assert!(positions.is_empty());
    }

    #[test]
    fn test_parse_skips_malformed() {
        // 缺少 instId/symbol
        let arr = vec![serde_json::json!({"pos": "0.1"})];
        let positions = parse_positions_from_json(&arr);
        assert!(positions.is_empty());
    }
}
