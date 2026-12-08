//! testnet 真网冒烟：Binance **USDⓈ-M 合约 testnet**（`testnet.binancefuture.com`）
//!
//! `ExchangeGateway`（async adapter → sync gateway）+ `LiveSink` 全链路。
//!
//! 默认 `#[ignore]`，只有显式 `--ignored` 才会发真网请求：
//!
//! ```bash
//! BINANCE_API_KEY=... BINANCE_API_SECRET=... \
//!   cargo test -p axon-worker --test testnet_smoke -- --ignored --nocapture
//! ```
//!
//! 凭证必须是**合约 testnet** 的 key（现货 `testnet.binance.vision` 会返回 -2015）。
//!
//! 覆盖：连接（`/fapi/v1/ping`）→ 订阅行情 → 把账户切成单向持仓 → 标记价 97% 的
//! 限价挂单 → 撤单 → 市价单成交 → 持仓 / 账户对账 → 收尾（撤销未成交单 +
//! disconnect）→ 平掉冒烟开的仓。
//!
//! # 与现货版的差异
//!
//! - 数量 0.001 BTCUSDT（合约 testnet 的 LOT_SIZE 是 0.0001 步长，MIN_NOTIONAL 50 USDT）；
//! - 限价单不能再用「现价 × 0.5」：实测会 `-4164 Order's notional must be no smaller
//!   than 50`（0.001 × 半价 ≈ 40 USDT），另外合约还有 `PERCENT_PRICE` 0.95~1.05 的
//!   限制，所以改用标记价 × 0.97（远离盘口、又能过 notional）；
//! - 合约账户默认可能处于**双向持仓**（`dualSidePosition=true`），此时下单必须带
//!   `positionSide`，否则 `-4061`。adapter 不传 `positionSide`（单向模式约定），
//!   所以本测试先把账户切成单向持仓，收尾再平仓，保证可重复运行；
//! - 对账的持仓来自 `/fapi/v2/positionRisk` 的 `positionAmt`；现金用
//!   `/fapi/v2/account` 的 **`totalWalletBalance`**（钱包余额）。
//!
//! # 合约钱包口径（`AccountingMode::Wallet`）
//!
//! 合约开仓不扣名义价值、只占用保证金，钱包余额只受**手续费**与**已实现盈亏**
//! 影响。因此影子账本必须切到 [`axon_oms::AccountingMode::Wallet`]，现金起点与
//! 对账基准都用 `totalWalletBalance`；若沿用现货口径（`Cash`），本地会多扣一整笔
//! 名义价值（实测约 75 USDT），现金对账必然偏差。
//!
//! # 成交 / 撤单终态只认 OMS 账本（即 user data stream 链路）
//!
//! 本测试的关键断言全部落在 `LiveSink` 的 OMS 上：市价单 / 撤单的终态必须是
//! **WS 回报驱动**出来的，而不是测试自己用 REST 兜出来的。REST 查询只做交叉
//! 校验（交易所侧确实成交 / 确实撤销）。
//!
//! 现金对账要求**归零**：容差只留 f64 往返的相对误差（`1e-6 × max(1, |cash|)`），
//! 不按保证金 / 名义价值放宽。若仍有差，把 `totalWalletBalance` /
//! `totalUnrealizedProfit` / `availableBalance` 与 OMS cash 一起打印出来。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::thread::sleep;
use std::time::{Duration, Instant};

use axon_core::market::Side as CoreSide;
use axon_core::types::{Instrument, Price, Quantity, SpotInstrument, SwapSettle, Symbol};
use axon_core::{Event, OrderAction};
// 内核 OrderSpec（OrderIntent 载荷）与四域契约 OrderSpec 同名异型，后者取别名区分
use axon_exchange::ability::ExchangeSession;
use axon_exchange::ability::types::{
    AmendOrder, ExchangeEvent, OrderRef, OrderSpec as AbilityOrderSpec,
};
use axon_exchange::session::binance::BinanceSession;
use axon_exchange::types::{
    ExchangeConfig, ExchangeId, OrderId as AdapterOrderId, OrderStatus as AdapterOrderStatus,
    OrderType as AdapterOrderType, RateLimitConfig, ReconnectConfig, Side as ExchangeSide,
    Symbol as ExchangeSymbol, Ticker, TimeInForce as AdapterTif, WsMessage,
};
use axon_exchange::{build_http_client, sign_binance};
use axon_kernel::{ExecutionSink, HostCtx, KernelConfig, KernelCore, OrderIntent, OrderSpec};
use axon_oms::{AccountingMode, OrderId as OmsOrderId, OrderStatus as OmsOrderStatus};
use axon_worker::reconcile::{LocalSnapshot, ReconcileConfig, VenueSnapshot, reconcile};
use axon_worker::{ExchangeGateway, LiveSink};
use rust_decimal::Decimal;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use serde_json::Value;
use tokio::runtime::Runtime;

const SYMBOL: &str = "BTCUSDT";
const BASE: &str = "BTC";
const QUOTE: &str = "USDT";
/// 冒烟数量：0.001 BTCUSDT（合约 stepSize 0.0001，币价 ≈ 8 万时 notional 远高于 50 USDT）
const SMOKE_QTY: f64 = 0.001;
/// 限价单挂在标记价的 97%：合约 PERCENT_PRICE 只允许 0.95~1.05 倍，
/// 而 0.5 倍会先撞 MIN_NOTIONAL（实测 -4164）
const LIMIT_PRICE_RATIO: f64 = 0.97;
/// 市价单 / 平仓单等待成交的上限
const FILL_TIMEOUT: Duration = Duration::from_secs(15);
/// 等 user data stream 回报（成交 / 撤单终态）的上限
const STREAM_TIMEOUT: Duration = Duration::from_secs(10);
/// 等 WS ticker 的上限
const TICKER_TIMEOUT: Duration = Duration::from_secs(20);
/// 订单 / 余额事件等待上限（计划 Task 1.3 步骤 19~20）
const EVENT_TIMEOUT: Duration = Duration::from_secs(5);
/// 合约 BTCUSDT 的 tickSize 是 0.10
const PRICE_DP: u32 = 1;

#[test]
#[ignore = "需要合约 testnet 网络与 BINANCE_API_KEY / BINANCE_API_SECRET"]
fn testnet_smoke_limit_cancel_market_reconcile() {
    let Ok(api_key) = std::env::var("BINANCE_API_KEY") else {
        panic!("缺少 BINANCE_API_KEY / BINANCE_API_SECRET，请先设置环境变量再跑冒烟测试");
    };
    let Ok(api_secret) = std::env::var("BINANCE_API_SECRET") else {
        panic!("缺少 BINANCE_API_KEY / BINANCE_API_SECRET，请先设置环境变量再跑冒烟测试");
    };
    assert!(
        !api_key.is_empty() && !api_secret.is_empty(),
        "BINANCE_API_KEY / BINANCE_API_SECRET 不能为空"
    );

    // connect 是 async 的，用独立运行时驱动；必须 multi-thread，否则 block_on 返回后
    // adapter 的 WS 监督任务不会被继续轮询。
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("构建冒烟测试运行时失败");
    let config = testnet_config(api_key, api_secret);

    // ── 账户前置：清遗留挂单 → 单向持仓 → 空仓 ──────────────────────────
    cancel_stale_open_orders(&runtime, &config);
    ensure_one_way_mode(&runtime, &config);
    let leftover = position_amount(&runtime, &config);
    if leftover != Decimal::ZERO {
        println!("[smoke] 发现遗留持仓 {leftover}，先平掉再跑");
        flatten_position(&runtime, &config);
    }

    // 构造网关必须在 runtime 之外（内部取走 session 的单消费者行情通道）。
    // BinanceSession::new 是 async 契约（内部纯同步、无网络副作用），用上面
    // 建好的 runtime 驱动。
    let session = runtime
        .block_on(BinanceSession::new(config.clone()))
        .expect("构建 BinanceSession 失败");
    let mut gateway = ExchangeGateway::new(Box::new(session)).expect("构造 ExchangeGateway 失败");
    // connect 里的 REST ping 也可能被 testnet 丢连接，重试几次（失败时 WS 还没起，重试安全）
    let mut connected = false;
    let mut connect_err = String::new();
    for attempt in 1..=REST_ATTEMPTS {
        match runtime.block_on(gateway.connect()) {
            Ok(()) => {
                connected = true;
                break;
            }
            Err(err) => {
                connect_err = err;
                println!("[smoke] 连接第 {attempt} 次失败，重试: {connect_err}");
                sleep(Duration::from_millis(500 * attempt as u64));
            }
        }
    }
    assert!(
        connected,
        "合约 testnet 连接失败（检查 key / 网络 / proxy）: {connect_err}"
    );
    println!("[smoke] 合约 testnet 已连接（REST ping /fapi/v1/ping）");

    // ── 行情：WS ticker + 合约 klines ────────────────────────────────────
    gateway
        .subscribe(&[ExchangeSymbol::new(SYMBOL)], "1m")
        .expect("订阅 BTCUSDT 行情失败");
    let ticker = wait_ticker(&gateway, TICKER_TIMEOUT);
    println!(
        "[smoke] {} 最新价 {}（bid {} / ask {}）",
        SYMBOL, ticker.last, ticker.bid, ticker.ask
    );
    let bars = gateway
        .fetch_ohlcv(&ExchangeSymbol::new(SYMBOL), "1m", 5)
        .expect("fetch_ohlcv 失败");
    assert_eq!(bars.len(), 5, "应返回 5 根 1m K 线");
    println!(
        "[smoke] 5 根 1m K 线，最后一根 close = {}",
        bars.last().expect("应有 K 线").close
    );

    // ── 影子账本起点：交易所 USDT 钱包余额（totalWalletBalance）────────────
    // 合约钱包口径：开仓不扣名义价值，钱包余额只受手续费 / 已实现盈亏影响。
    let opening = account_balances(&runtime, &config);
    let opening_cash = opening.wallet;
    // fills 对账窗口起点：只覆盖本 run 的成交。前置的平遗留仓（会产生交易所
    // 成交但本地 OMS 看不到）已被排除在窗口外；收尾挂单不会成交、平仓发生在
    // 对账之后，均不污染窗口。
    let trade_window_start = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("系统时钟不应早于 1970")
        .as_millis() as i64;
    println!(
        "[smoke] 账户 totalWalletBalance {} / totalUnrealizedProfit {} / availableBalance {} {QUOTE}",
        opening.wallet, opening.unrealized, opening.available
    );
    assert!(
        opening_cash > Decimal::ZERO,
        "合约 testnet 账户没有可用保证金，先领测试币"
    );
    let mut sink =
        LiveSink::new(Box::new(gateway), opening_cash).with_accounting_mode(AccountingMode::Wallet);
    let mut core = KernelCore::new(&KernelConfig {
        initial_cash: opening_cash.to_f64().unwrap_or(0.0),
        ..KernelConfig::default()
    });

    // ── 1) 标记价 97% 的限价买单 → 应被接受且不成交 ────────────────────
    let mark = mark_price(&runtime, &config);
    let limit_price = limit_price_below(mark);
    assert!(
        limit_price < ticker.last,
        "限价必须低于盘口才不会立即成交（limit {limit_price} / last {}）",
        ticker.last
    );
    sink.submit(
        OrderIntent::Submit(OrderSpec {
            instrument_id: btc().legacy_routing_id(),
            instrument: btc(),
            side: CoreSide::Buy,
            quantity: Quantity::from_f64(SMOKE_QTY),
            price: Some(Price::from_f64(limit_price.to_f64().expect("限价可转 f64"))),
        }),
        &mut core,
        &HostCtx::default(),
    )
    .expect("限价挂单应被合约 testnet 接受");
    let limit_id = latest_order_id(&sink);
    println!(
        "[smoke] 限价买单已受理 client=…{} 数量 {SMOKE_QTY} 价格 {limit_price}",
        tail6(&limit_id.to_string())
    );

    // ── 2) poll 若干次：远离盘口不应产生成交 ───────────────────────────
    for round in 0..3 {
        let events = sink.poll().expect("poll 不应失败");
        assert!(events.is_empty(), "远离盘口的限价单不应有成交回报");
        sleep(Duration::from_millis(200));
        println!("[smoke] poll 第 {} 次：0 条回报", round + 1);
    }
    let (status, executed) = order_status(&runtime, &config, &limit_id);
    assert_eq!(status, "NEW", "限价单应停在 NEW（实际 {status}）");
    assert_eq!(executed, Decimal::ZERO, "挂单不应有成交量");

    // ── 3) 撤单：REST 撤单，终态必须由 user data stream 回报驱动 OMS ────
    signed_delete(
        &runtime,
        &config,
        "/fapi/v1/order",
        &format!("symbol={SYMBOL}&origClientOrderId={limit_id}"),
    );
    let (cancel_events, cancel_status) = wait_oms_terminal(&mut sink, &limit_id, STREAM_TIMEOUT);
    assert!(
        matches!(
            cancel_status,
            Some(OmsOrderStatus::Cancelled { filled_qty }) if filled_qty == Decimal::ZERO
        ),
        "OMS 未在 {}s 内收到 Cancelled 回报（当前 {:?}）",
        STREAM_TIMEOUT.as_secs(),
        cancel_status
    );
    assert!(
        cancel_events.iter().any(
            |e| matches!(e, Event::Order(oe) if matches!(oe.action, OrderAction::Cancelled(_)))
        ),
        "撤单回报必须回流内核事件: {cancel_events:?}"
    );
    let (status, executed) = order_status(&runtime, &config, &limit_id);
    assert_eq!(
        status, "CANCELED",
        "交易所侧应终态 CANCELED（实际 {status}）"
    );
    assert_eq!(executed, Decimal::ZERO);
    println!("[smoke] 限价单已撤销，OMS 收到 Cancelled（WS 回报）");

    // ── 4) 市价买单 → 轮询 LiveSink 直到 OMS 收到 Filled ─────────────────
    sink.submit(
        OrderIntent::Submit(OrderSpec {
            instrument_id: btc().legacy_routing_id(),
            instrument: btc(),
            side: CoreSide::Buy,
            quantity: Quantity::from_f64(SMOKE_QTY),
            price: None,
        }),
        &mut core,
        &HostCtx::default(),
    )
    .expect("市价单应被合约 testnet 接受");
    let market_id = latest_order_id(&sink);
    println!(
        "[smoke] 市价买单已受理 client=…{} 数量 {SMOKE_QTY}",
        tail6(&market_id.to_string())
    );

    let (market_events, market_status) = wait_oms_terminal(&mut sink, &market_id, STREAM_TIMEOUT);
    let oms_filled = matches!(
        market_status,
        Some(OmsOrderStatus::Filled {
            filled_qty,
            ..
        }) if filled_qty == Decimal::from_f64(SMOKE_QTY).expect("SMOKE_QTY 可转 Decimal")
    );
    assert!(
        oms_filled,
        "OMS 未在 {}s 内收到该市价单的 Filled（当前 {:?}）",
        STREAM_TIMEOUT.as_secs(),
        market_status
    );
    assert!(
        market_events.iter().any(|e| matches!(e, Event::Fill(_))),
        "成交回报必须回流 Fill 事件: {market_events:?}"
    );
    if let Some(OmsOrderStatus::Filled {
        filled_qty,
        avg_price,
    }) = market_status
    {
        println!("[smoke] OMS 收到 Filled：成交量 {filled_qty} 均价 {avg_price}");
    }

    // REST 交叉校验：交易所侧确实成交（不是 OMS 凭空记的）
    let (venue_status, executed) = order_status(&runtime, &config, &market_id);
    assert_eq!(
        venue_status, "FILLED",
        "交易所侧应 FILLED（实际 {venue_status}）"
    );
    assert!(executed > Decimal::ZERO, "市价单成交量应为正");
    println!("[smoke] 交易所侧 executedQty = {executed}");

    // 合约特有：成交必须体现在 positionRisk 上（现货是查余额，合约是查持仓）
    let position = position_amount(&runtime, &config);
    assert!(
        position > Decimal::ZERO,
        "市价买入后应有正持仓，实际 {position}"
    );
    assert_eq!(
        position, executed,
        "positionRisk 的 positionAmt 应等于成交量"
    );
    println!("[smoke] positionRisk 持仓 positionAmt = {position}");

    // ── 5) 对账：本地 OMS 影子账本 vs 交易所快照 ─────────────────────────
    let local = local_snapshot(&sink);
    let venue_balances = account_balances(&runtime, &config);
    let venue = venue_snapshot(&runtime, &config, &venue_balances, trade_window_start);
    let report = reconcile(&local, &venue, &ReconcileConfig::default());
    println!("[smoke] LocalSnapshot = {local:?}");
    println!("[smoke] VenueSnapshot = {venue:?}");
    println!("[smoke] ReconcileReport = {report:#?}");
    // 成交已由 user data stream 落进 OMS：持仓对账必须干净，不放宽容差。
    assert!(
        report.position_breaks.is_empty(),
        "OMS 持仓与 positionRisk 不一致: {report:#?}"
    );
    assert!(
        report.frozen_instruments.is_empty(),
        "持仓干净时不应冻结任何品种: {report:#?}"
    );
    // 现金必须归零：容差只留 f64 往返的相对误差（1e-6 × max(1, |cash|)），
    // 不按保证金 / 名义价值放宽。
    let cash_diff = report.cash_break.as_ref().map_or(0.0, |b| b.diff);
    let cash_tolerance = 1e-6 * local.cash.abs().max(1.0);
    if let Some(cash_break) = &report.cash_break {
        println!(
            "[smoke] 现金差异 local {} / venue {} / diff {}（容差 {cash_tolerance}）",
            cash_break.local, cash_break.venue, cash_break.diff
        );
        println!(
            "[smoke] 交易所账户 totalWalletBalance {} / totalUnrealizedProfit {} / availableBalance {}",
            venue_balances.wallet, venue_balances.unrealized, venue_balances.available
        );
    } else {
        println!(
            "[smoke] 现金对账归零：local {} / venue {}",
            local.cash, venue.cash
        );
    }
    assert!(
        cash_diff.abs() <= cash_tolerance,
        "现金对账未归零: diff {cash_diff} > 容差 {cash_tolerance}（local {} / venue {}）",
        local.cash,
        venue.cash
    );
    // 三路对账的最后一路：fills 交叉比对。两侧同源于撮合成交号
    // （WS `o.t` ⇄ REST userTrades `id`），任何漏记 / 多记都会在这里爆出。
    assert!(
        report.missing_fills.is_empty() && report.extra_fills.is_empty(),
        "fills 对账未闭合: missing={:?} extra={:?}",
        report.missing_fills,
        report.extra_fills
    );

    // ── 6) 收尾：留一笔未成交挂单，验证 shutdown 会撤单 + disconnect ─────
    sink.submit(
        OrderIntent::Submit(OrderSpec {
            instrument_id: btc().legacy_routing_id(),
            instrument: btc(),
            side: CoreSide::Buy,
            quantity: Quantity::from_f64(SMOKE_QTY),
            price: Some(Price::from_f64(limit_price.to_f64().expect("限价可转 f64"))),
        }),
        &mut core,
        &HostCtx::default(),
    )
    .expect("收尾前的挂单应被接受");
    let resting_id = latest_order_id(&sink);
    // 市价单已由回报落为 Filled（终态），shutdown 只撤未完成订单，不会再撞 -2011。
    sink.shutdown().expect("shutdown 必须成功");
    println!("[smoke] 收尾完成：未成交单已撤销，连接已关闭");
    let (status, _) = order_status(&runtime, &config, &resting_id);
    assert_eq!(
        status, "CANCELED",
        "shutdown 必须撤掉未成交单（实际 {status}）"
    );
    // shutdown 之后交易所侧不应残留任何活动单
    let residual = open_orders(&runtime, &config);
    assert!(residual.is_empty(), "shutdown 后仍残留活动单: {residual:?}");
    println!("[smoke] 交易所侧活动单数 = 0");

    // ── 7) 平掉冒烟开的仓，恢复空仓（下一次运行才能继续切持仓模式）────────
    flatten_position(&runtime, &config);
    let final_position = position_amount(&runtime, &config);
    assert_eq!(
        final_position,
        Decimal::ZERO,
        "冒烟结束应恢复空仓，实际 {final_position}"
    );
    println!("[smoke] 已平仓，账户恢复空仓");
}

// ── 配置 ─────────────────────────────────────────────────────────────

fn testnet_config(api_key: String, api_secret: String) -> ExchangeConfig {
    ExchangeConfig {
        exchange_id: ExchangeId::Binance,
        api_key,
        api_secret,
        passphrase: None,
        testnet: true,
        // 合约 testnet 的 REST 域只服务 /fapi/*：/api/v3/* 是 301 重定向到
        // demo 营销页（demo.binance.com，跟随重定向会连接超时）。现货签名端点
        // 在 testnet.binance.vision，合约 key 在那边过不了鉴权（-2015）
        rest_base_url: "https://testnet.binancefuture.com".into(),
        // 实测 `wss://testnet.binancefuture.com/ws` 不接受握手，合约 testnet 的
        // 官方行情流是 fstream 域
        ws_url: "wss://fstream.binancefuture.com/ws".into(),
        rate_limit: RateLimitConfig {
            requests_per_second: 10,
            orders_per_minute: 60,
            ws_messages_per_second: 50,
        },
        reconnect: ReconnectConfig {
            max_retries: 5,
            initial_backoff: Duration::from_millis(500),
            max_backoff: Duration::from_secs(10),
            backoff_multiplier: 2.0,
            circuit_breaker_threshold: 5,
            circuit_breaker_reset: Duration::from_secs(60),
        },
        proxy: None,
    }
}

// ── REST 查询（adapter 未暴露订单 / 账户查询，测试直接用同一份配置发签名请求）──

/// 合约 testnet（CloudFront）偶发丢连接 / 握手超时，测试侧对**传输层**错误重试；
/// 交易所返回的业务错误（非 2xx）不重试 —— 那才是要观察的结果。
/// 传输层重试次数：testnet 域名在部分网络下会间歇性 TCP reset（curl 实测
/// 连续失败后可恢复），4 次短退避不足以覆盖抖动。可用环境变量下调。
const REST_ATTEMPTS: usize = 8;
/// 退避基数（毫秒）：线性增长并封顶 3s，避免长时间空等。
const REST_BACKOFF_BASE_MS: u64 = 500;
const REST_BACKOFF_CAP_MS: u64 = 3_000;

fn retry_sleep(attempt: usize) {
    let millis = (REST_BACKOFF_BASE_MS * attempt as u64).min(REST_BACKOFF_CAP_MS);
    sleep(Duration::from_millis(millis));
}

/// 签名 query 统一带上 recvWindow：testnet 偶发时钟抖动会报 -1021
fn signed_with_window(params: &str) -> String {
    if params.is_empty() {
        "recvWindow=60000".into()
    } else {
        format!("{params}&recvWindow=60000")
    }
}

/// 发一次请求，返回 (HTTP 状态, JSON body)；传输层错误返回 `Err(错误描述)`
fn try_send(
    runtime: &Runtime,
    config: &ExchangeConfig,
    method: &str,
    url: String,
    api_key: Option<&str>,
) -> Result<(u16, Value), String> {
    let client = build_http_client(config);
    // 请求（含 reqwest 的超时 timer）必须在 runtime 上下文里构造：`send()` 的
    // future 会 eager 地创建 `tokio::time::Sleep`，在 block_on 外面构造会 panic。
    let response = runtime
        .block_on(async move {
            let mut request = match method {
                "POST" => client.post(&url),
                "DELETE" => client.delete(&url),
                _ => client.get(&url),
            };
            if let Some(key) = api_key {
                request = request.header("X-MBX-APIKEY", key);
            }
            request.send().await
        })
        .map_err(|e| sanitize_transport_error(&e.to_string()))?;
    let status = response.status().as_u16();
    let body = runtime
        .block_on(response.json::<Value>())
        .map_err(|e| format!("响应不是 JSON: {e}"))?;
    Ok((status, body))
}

/// reqwest 的传输错误会带上完整 URL，而签名 query 含 `signature=`。
/// 输出前把签名值打码，避免测试日志/报告泄漏可重放的请求签名。
fn sanitize_transport_error(msg: &str) -> String {
    let Some(start) = msg.find("signature=") else {
        return msg.to_string();
    };
    let value_start = start + "signature=".len();
    let rest = &msg[value_start..];
    let value_end = rest.find(['&', ')', ' ']).unwrap_or(rest.len());
    format!("{}signature=***{}", &msg[..start], &rest[value_end..])
}

fn check_status(path: &str, status: u16, body: &Value) -> Value {
    if !(200..300).contains(&status) {
        panic!(
            "testnet REST {path} 返回 {status}: code={} msg={}",
            body["code"], body["msg"]
        );
    }
    body.clone()
}

/// 签名请求；每次重试都重新生成 timestamp 与签名
fn signed_request(
    runtime: &Runtime,
    config: &ExchangeConfig,
    path: &str,
    params: &str,
    method: &str,
) -> Value {
    let mut last_err = String::new();
    for attempt in 1..=REST_ATTEMPTS {
        let timestamp_ms = chrono::Utc::now().timestamp_millis();
        let signed = sign_binance::signed_query(
            &signed_with_window(params),
            &config.api_secret,
            timestamp_ms,
        );
        let url = format!("{}{path}?{signed}", config.rest_base_url);
        match try_send(runtime, config, method, url, Some(&config.api_key)) {
            Ok((status, body)) => return check_status(path, status, &body),
            Err(err) => {
                last_err = err;
                println!("[smoke] {path} 第 {attempt} 次传输失败，重试: {last_err}");
                retry_sleep(attempt);
            }
        }
    }
    panic!("testnet REST {path} {REST_ATTEMPTS} 次传输均失败: {last_err}");
}

fn signed_get(runtime: &Runtime, config: &ExchangeConfig, path: &str, query: &str) -> Value {
    signed_request(runtime, config, path, query, "GET")
}

fn signed_post(runtime: &Runtime, config: &ExchangeConfig, path: &str, params: &str) -> Value {
    signed_request(runtime, config, path, params, "POST")
}

fn signed_delete(runtime: &Runtime, config: &ExchangeConfig, path: &str, params: &str) -> Value {
    signed_request(runtime, config, path, params, "DELETE")
}

/// 公开 GET（无签名），用于标记价
fn public_get(runtime: &Runtime, config: &ExchangeConfig, path: &str, query: &str) -> Value {
    let url = format!("{}{path}?{query}", config.rest_base_url);
    let mut last_err = String::new();
    for attempt in 1..=REST_ATTEMPTS {
        match try_send(runtime, config, "GET", url.clone(), None) {
            Ok((status, body)) => return check_status(path, status, &body),
            Err(err) => {
                last_err = err;
                println!("[smoke] {path} 第 {attempt} 次传输失败，重试: {last_err}");
                retry_sleep(attempt);
            }
        }
    }
    panic!("testnet REST {path} {REST_ATTEMPTS} 次传输均失败: {last_err}");
}

/// `/fapi/v1/depth` 快照的买/卖一价（`bids[0][0]` / `asks[0][0]`）
fn top_level_price(body: &Value, side: &str) -> Option<Decimal> {
    body.get(side)?
        .as_array()?
        .first()?
        .get(0)?
        .as_str()?
        .parse()
        .ok()
}

/// `/fapi/v2/account` 中与现金对账相关的三项 USDT 余额
#[derive(Debug, Clone, Copy)]
struct AccountBalances {
    /// 钱包余额：只受手续费 / 已实现盈亏 / 划转影响（不含未实现盈亏）
    wallet: Decimal,
    /// 未实现盈亏
    unrealized: Decimal,
    /// 可用保证金（已扣初始保证金与手续费）
    available: Decimal,
}

fn account_balances(runtime: &Runtime, config: &ExchangeConfig) -> AccountBalances {
    let body = signed_get(runtime, config, "/fapi/v2/account", "");
    let field = |key: &str| -> Decimal {
        body[key]
            .as_str()
            .unwrap_or_else(|| panic!("账户响应缺 {key}: {body}"))
            .parse()
            .expect("账户余额不是合法小数")
    };
    AccountBalances {
        wallet: field("totalWalletBalance"),
        unrealized: field("totalUnrealizedProfit"),
        available: field("availableBalance"),
    }
}

/// 标记价（公开端点，限价单要避开盘口又要过 PERCENT_PRICE）
fn mark_price(runtime: &Runtime, config: &ExchangeConfig) -> Decimal {
    let body = public_get(
        runtime,
        config,
        "/fapi/v1/premiumIndex",
        &format!("symbol={SYMBOL}"),
    );
    body["markPrice"]
        .as_str()
        .unwrap_or_else(|| panic!("premiumIndex 缺 markPrice: {body}"))
        .parse()
        .expect("markPrice 不是合法小数")
}

/// 当前持仓数量（`positionRisk` 的 `positionAmt`，净持仓口径）
fn position_amount(runtime: &Runtime, config: &ExchangeConfig) -> Decimal {
    let body = signed_get(
        runtime,
        config,
        "/fapi/v2/positionRisk",
        &format!("symbol={SYMBOL}"),
    );
    body.as_array()
        .unwrap_or_else(|| panic!("positionRisk 响应不是数组: {body}"))
        .iter()
        .find(|entry| entry["symbol"].as_str() == Some(SYMBOL))
        .and_then(|entry| entry["positionAmt"].as_str())
        .and_then(|s| s.parse().ok())
        .unwrap_or_default()
}

/// 交易所侧活动单（`/fapi/v1/openOrders`），shutdown 后必须为空
fn open_orders(runtime: &Runtime, config: &ExchangeConfig) -> Vec<Value> {
    let body = signed_get(
        runtime,
        config,
        "/fapi/v1/openOrders",
        &format!("symbol={SYMBOL}"),
    );
    body.as_array()
        .unwrap_or_else(|| panic!("openOrders 响应不是数组: {body}"))
        .to_vec()
}

/// 撤销交易所侧所有遗留挂单
///
/// 上一次运行中途崩溃可能留下挂单，会让「shutdown 后无活动单」的断言误报。
fn cancel_stale_open_orders(runtime: &Runtime, config: &ExchangeConfig) {
    let stale = open_orders(runtime, config);
    if stale.is_empty() {
        return;
    }
    println!("[smoke] 发现 {} 笔遗留挂单，先撤销", stale.len());
    for order in stale {
        let Some(order_id) = order["orderId"].as_i64() else {
            continue;
        };
        let client_order_id = order["clientOrderId"].as_str().unwrap_or_default();
        signed_delete(
            runtime,
            config,
            "/fapi/v1/order",
            &format!("symbol={SYMBOL}&orderId={order_id}"),
        );
        println!(
            "[smoke] 已撤销遗留挂单 client=…{} 数量 {}",
            tail6(client_order_id),
            order["origQty"]
        );
    }
    assert!(open_orders(runtime, config).is_empty(), "遗留挂单未清干净");
}

/// 把账户切成单向持仓（adapter 下单不带 positionSide）
///
/// 已经是单向时 Binance 返回 -4059 `No need to change position side`，视为成功。
fn ensure_one_way_mode(runtime: &Runtime, config: &ExchangeConfig) {
    let dual = signed_get(runtime, config, "/fapi/v1/positionSide/dual", "");
    if dual["dualSidePosition"].as_bool() == Some(false) {
        println!("[smoke] 账户已是单向持仓模式");
        return;
    }
    let body = signed_post(
        runtime,
        config,
        "/fapi/v1/positionSide/dual",
        "dualSidePosition=false",
    );
    // signed_post 对非 2xx 直接 panic，这里只可能是 200 / -4059 两条路
    println!("[smoke] 持仓模式已切换为单向: {body}");
}

/// 用市价单把净持仓平掉（开多则卖出、开空则买入），并等到持仓归零
fn flatten_position(runtime: &Runtime, config: &ExchangeConfig) {
    let position = position_amount(runtime, config);
    if position == Decimal::ZERO {
        return;
    }
    let (side, quantity) = if position > Decimal::ZERO {
        ("SELL", position)
    } else {
        ("BUY", -position)
    };
    let body = signed_post(
        runtime,
        config,
        "/fapi/v1/order",
        &format!("symbol={SYMBOL}&side={side}&type=MARKET&quantity={quantity}"),
    );
    let order_id = body["orderId"].as_i64().unwrap_or_default().to_string();
    println!(
        "[smoke] 平仓市价单已受理 orderId=…{} 数量 {quantity}",
        tail6(&order_id)
    );

    let deadline = Instant::now() + FILL_TIMEOUT;
    while Instant::now() < deadline {
        if position_amount(runtime, config) == Decimal::ZERO {
            return;
        }
        sleep(Duration::from_millis(300));
    }
    panic!("平仓后 {}s 内持仓未归零", FILL_TIMEOUT.as_secs());
}

/// 按 client order id 查订单状态与累计成交量（合约 `/fapi/v1/order`）
fn order_status(
    runtime: &Runtime,
    config: &ExchangeConfig,
    client_order_id: &OmsOrderId,
) -> (String, Decimal) {
    let query = format!("symbol={SYMBOL}&origClientOrderId={client_order_id}");
    let body = signed_get(runtime, config, "/fapi/v1/order", &query);
    let status = body["status"].as_str().unwrap_or_default().to_string();
    let executed: Decimal = body["executedQty"]
        .as_str()
        .unwrap_or("0")
        .parse()
        .unwrap_or_default();
    (status, executed)
}

// ── 小工具 ───────────────────────────────────────────────────────────

/// 轮询 `LiveSink`，直到 OMS 里该订单进入终态（或超时）
///
/// 只靠 `sink.poll()` 推动：终态必须由交易所回报驱动，测试不自己改 OMS 状态。
fn wait_oms_terminal(
    sink: &mut LiveSink,
    id: &OmsOrderId,
    timeout: Duration,
) -> (Vec<Event>, Option<OmsOrderStatus>) {
    let deadline = Instant::now() + timeout;
    let mut events = Vec::new();
    loop {
        events.extend(sink.poll().expect("poll 不应失败"));
        let status = oms_order_status(sink, id);
        if status.as_ref().is_some_and(|s| s.is_terminal()) || Instant::now() >= deadline {
            return (events, status);
        }
        sleep(Duration::from_millis(200));
    }
}

/// 从 OMS 订单历史里读某笔订单的当前状态
fn oms_order_status(sink: &LiveSink, id: &OmsOrderId) -> Option<OmsOrderStatus> {
    sink.oms()
        .snapshot()
        .order_history
        .iter()
        .rev()
        .find(|record| record.order.id == *id)
        .map(|record| record.order.status.clone())
}

fn wait_ticker(gateway: &ExchangeGateway, timeout: Duration) -> Ticker {
    let symbol = ExchangeSymbol::new(SYMBOL);
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(ticker) = gateway.ticker(&symbol)
            && ticker.last > Decimal::ZERO
        {
            return ticker;
        }
        if Instant::now() >= deadline {
            panic!(
                "{}s 内未收到 {} 的 WS ticker，检查合约 testnet WS 是否可达",
                timeout.as_secs(),
                SYMBOL
            );
        }
        sleep(Duration::from_millis(250));
    }
}

/// 标记价的 97%，按合约 tickSize（0.10）取整
fn limit_price_below(mark: Decimal) -> Decimal {
    let ratio = Decimal::from_f64(LIMIT_PRICE_RATIO).expect("ratio 可转 Decimal");
    (mark * ratio).round_dp(PRICE_DP)
}

fn btc() -> Instrument {
    Instrument::Spot(SpotInstrument {
        base: Symbol::from(BASE),
        quote: Symbol::from(QUOTE),
    })
}

/// 合约 testnet 的内核品种口径：与 LiveDriver 的 USDⓈ-M 永续配置一致。
fn btc_swap() -> Instrument {
    axon_kernel::InstrumentMode::Swap {
        settle: SwapSettle::UsdMargin,
        contract_size: 1.0,
    }
    .instrument(&format!("{BASE}/{QUOTE}"))
}

fn latest_order_id(sink: &LiveSink) -> OmsOrderId {
    sink.oms()
        .snapshot()
        .order_history
        .last()
        .expect("OMS 里应有刚提交的订单")
        .order
        .id
}

fn local_snapshot(sink: &LiveSink) -> LocalSnapshot {
    let balance = sink.oms().snapshot_balance();
    let positions = sink
        .oms()
        .snapshot_positions()
        .into_iter()
        .filter_map(|position| {
            let quantity = position.quantity.to_f64()?;
            (quantity.abs() > f64::EPSILON).then_some((position.instrument_id, quantity))
        })
        .collect();
    let fill_ids = sink
        .oms()
        .snapshot()
        .order_history
        .iter()
        .flat_map(|record| record.fills.iter().map(|fill| fill.fill_id.clone()))
        .collect();
    LocalSnapshot {
        positions,
        cash: balance
            .cash
            .get(QUOTE)
            .and_then(|v| v.to_f64())
            .unwrap_or(0.0),
        fill_ids,
        // smoke 场景不做在挂单比对，填空集合（venue 侧同样为空）
        open_order_ids: BTreeSet::new(),
    }
}

fn venue_snapshot(
    runtime: &Runtime,
    config: &ExchangeConfig,
    balances: &AccountBalances,
    fills_since_ms: i64,
) -> VenueSnapshot {
    let mut positions = BTreeMap::new();
    // 合约持仓看 positionRisk；positionAmt 为净持仓，空头是负数
    let quantity = position_amount(runtime, config);
    if let Some(quantity) = quantity.to_f64()
        && quantity.abs() > f64::EPSILON
    {
        positions.insert(format!("{BASE}/{QUOTE}"), quantity);
    }
    // 交易所侧成交：REST /fapi/v1/userTrades，与 user stream 互为独立数据源。
    // trade_id 是 adapter 归一号（binfut:{symbol}:{id}），与 WS 回报同源，
    // 独立 session 实例即可查询（签名端点不依赖 connect）。
    let trade_session = runtime
        .block_on(BinanceSession::new(config.clone()))
        .expect("构建 BinanceSession 失败");
    let venue_fills = runtime
        .block_on(
            trade_session
                .execution()
                .my_trades(SYMBOL, Some(fills_since_ms), None, 1000),
        )
        .expect("my_trades 不应失败");
    let fill_ids: BTreeSet<String> = venue_fills.iter().map(|t| t.trade_id.clone()).collect();
    println!(
        "[smoke] userTrades（窗口内）{} 笔：{fill_ids:?}",
        venue_fills.len()
    );
    VenueSnapshot {
        positions,
        // 合约钱包口径：与 OMS `AccountingMode::Wallet` 的 cash 对齐
        cash: balances.wallet.to_f64().unwrap_or(0.0),
        fill_ids,
        // 网关暂无 fetch_open_orders 接口，与 venue 快照主路径同语义：
        // 空集合且声明不可验证，reconcile 跳过挂单差集比对
        open_order_ids: BTreeSet::new(),
        open_orders_verified: false,
    }
}

fn tail6(id: &str) -> &str {
    &id[id.len().saturating_sub(6)..]
}

// ═══════════════════════════════════════════════════════════════════════
// E2E：Session 签名链路端到端（绕过 Gateway/LiveSink 编排，直驱 BinanceSession）
//
// 冒烟主测试覆盖「网关 + 内核 + 对账」编排链路；本测试针对 session 的全部
// 签名方法（本次变更面），逐个发真实 testnet 请求并断言字段契约：
//
//   1) connect（带重试，验证链路稳定性）         ExchangeSession::connect
//   2) 合约余额 USDT available > 0              account().futures_balances
//   3) 现货域拒绝合约 key（-2015 业务错误）      account().spot_balances
//   4) 订单历史可查                             execution().order_history
//   5) 资金流水可查                             income_ledger（过桥通道）
//   6) 前置清理（撤遗留单/单向持仓/平遗留仓）    raw REST
//   7) 限价开仓（97% 标记价 LIMIT 买）           execution().submit_order
//   8) 挂单查询字段逐项断言                     execution().open_orders
//   9) 负向：撤单双 id 缺省 → 本地拒绝（不发网）  execution().cancel_order
//  10) 负向：撤未知单 → 交易所 -2011 传播        execution().cancel_order
//  11) 撤单后 openOrders 消失 + CANCELED         execution().cancel_order
//  12) 市价开仓 FILLED                          submit_order(MARKET)
//  13) 持仓查询 side/qty 与成交量一致            account().positions
//  14) 成交明细 trade_id 归一前缀                execution().my_trades
//  15) 市价平仓 FILLED 且数量对齐                submit_order(MARKET SELL)
//  16) 持仓归零（session + raw 双侧）            account().positions
//  17) 流水窗口内必有 COMMISSION                income_ledger（过桥通道）
//  18) WS 订单事件：LIMIT 挂单 → OrderUpdate 回报 → 撤单（计划 Task 1.3 步骤 19）
//  19) WS 余额事件：市价成交 → ExchangeEvent::Balance（计划 Task 1.3 步骤 20）
//  20) 原位改单：LIMIT 挂单 → amend 改价 → 同 cid 保持 NEW 且交易所侧 price 更新
//                                              （计划 Task 2.4 步骤 21）
//  21) 批量撤：连挂 3 单 → cancel_batch 逐单 CANCELED（计划 Task 2.4 步骤 22）
//  22) 精确查单：cancel_all 后 fetch_order → CANCELED（计划 Task 2.4 步骤 23）
//  23) 盘口一致性：subscribe_book + REST depth 每 2s 交叉验证（计划 Task 3.3 步骤 24）
//  24) 收尾清理 + 断连                           disconnect
//
// 每步记录结果与耗时，全部完成后打报告；失败步数 > 0 则 panic。
// 凭证仅从 BINANCE_API_KEY / BINANCE_API_SECRET 环境变量读，代码与输出不出现明文。
// ═══════════════════════════════════════════════════════════════════════

/// E2E 步骤报告：每步（名称 / 结果 / 耗时 / 错误备注），结束时统一打表。
/// ws_order_evt / ws_balance_evt 是计划 Task 1.3 要求的用户事件流验证位：
/// 报告无 JSON 序列化（stdout 打表即终局形态），字段落在报告尾部直接打印。
struct E2eReport {
    entries: Vec<(&'static str, bool, u128, String)>,
    /// 步骤 18：收到新挂单的 WS 订单事件（WsMessage::OrderUpdate NEW/Acknowledged）
    ws_order_evt: bool,
    /// 步骤 19：市价成交后收到账户流余额事件（ExchangeEvent::Balance）
    ws_balance_evt: bool,
    /// 步骤 20：原位改单（同一 cid 保持 NEW，交易所侧 price 已更新）
    amend_ok: bool,
    /// 步骤 21：批量撤单（连挂 3 单逐单 CANCELED）
    batch_cancel_ok: bool,
    /// 步骤 22：cancel_all 后用 fetch_order 精确查单 → CANCELED
    fetch_order_ok: bool,
    /// 步骤 23：盘口视图与 REST depth 对齐判据（lag==0 时 ±1 tick）
    book_consistent: bool,
    /// 步骤 23：期间收到的 DepthDepleted 事件数（只计数，不判失败）
    depth_depleted: u32,
    /// 步骤 25：account_view 与原始签名 REST（account/positionRisk）交叉验证一致
    margin_info_ok: bool,
    /// 步骤 26：10s 窗口内收到的 MarkPrice 推流批次（判据 ≥1）
    mark_price_events: u32,
    /// 步骤 27：OI 轮询一次，openInterest > 0
    oi_positive: bool,
    /// 步骤 28：REST premiumIndex 与推流 r/T 字段交叉一致
    funding_record: bool,
}

impl E2eReport {
    fn record(&mut self, name: &'static str, pass: bool, ms: u128, note: String) {
        self.entries.push((name, pass, ms, note));
    }

    fn failed_count(&self) -> usize {
        self.entries.iter().filter(|(_, pass, _, _)| !pass).count()
    }

    fn print(&self) {
        println!("\n----------- E2E 测试报告 -----------");
        for (name, pass, ms, note) in &self.entries {
            println!(
                "{:<14} {} {:>6}ms {}",
                name,
                if *pass { "PASS" } else { "FAIL" },
                ms,
                note
            );
        }
        println!(
            "----------- 用户事件流：ws_order_evt={} / ws_balance_evt={} -----------",
            self.ws_order_evt, self.ws_balance_evt
        );
        println!(
            "----------- 改单/批撤/查单：amend_ok={} / batch_cancel_ok={} / fetch_order_ok={} -----------",
            self.amend_ok, self.batch_cancel_ok, self.fetch_order_ok
        );
        println!(
            "----------- 盘口：book_consistent={} / depth_depleted={} -----------",
            self.book_consistent, self.depth_depleted
        );
        println!(
            "----------- 账户总览：margin_info_ok={} -----------",
            self.margin_info_ok
        );
        println!(
            "----------- 衍生推流：mark_price_events={} / oi_positive={} / funding_record={} -----------",
            self.mark_price_events, self.oi_positive, self.funding_record
        );
        println!(
            "----------- 共 {} 步：PASS {} / FAIL {} -----------",
            self.entries.len(),
            self.entries.len() - self.failed_count(),
            self.failed_count()
        );
    }
}

/// 执行一步并计时：body 返回 Result<T, String>。
/// Ok → 记 PASS 并求值为 Some(value)；Err → 记 FAIL 并求值 None（不 panic，
/// 让后续步骤尽量继续，保证报告完整）。硬前置依赖用 match 显式跳过而非 panic。
macro_rules! e2e_step {
    ($report:expr, $name:literal, $body:expr) => {{
        let start = Instant::now();
        // 显式钉死错误类型为 String：步骤体内的 ?/Err 统一 String，
        // 免去每个步骤体手写 Ok::<_, String> 标注（E0282）
        let outcome: Result<_, String> = $body;
        let ms = start.elapsed().as_millis();
        match outcome {
            Ok(value) => {
                println!("[e2e] {:<14} PASS（{}ms）", $name, ms);
                $report.record($name, true, ms, String::new());
                Some(value)
            }
            Err(err) => {
                println!("[e2e] {:<14} FAIL（{}ms）：{err}", $name, ms);
                $report.record($name, false, ms, err);
                None
            }
        }
    }};
}

#[test]
#[ignore = "需要合约 testnet 网络与 BINANCE_API_KEY / BINANCE_API_SECRET"]
fn testnet_e2e_signed_chain() {
    let Ok(api_key) = std::env::var("BINANCE_API_KEY") else {
        panic!("缺少 BINANCE_API_KEY / BINANCE_API_SECRET，请先设置环境变量再跑 E2E");
    };
    let Ok(api_secret) = std::env::var("BINANCE_API_SECRET") else {
        panic!("缺少 BINANCE_API_KEY / BINANCE_API_SECRET，请先设置环境变量再跑 E2E");
    };
    assert!(
        !api_key.is_empty() && !api_secret.is_empty(),
        "凭证不能为空"
    );

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("构建 E2E 运行时失败");

    let e2e_config = testnet_config(api_key, api_secret);
    // 现货余额步不显式指定 spot_base_url：合约 testnet 域不服务 /api/v3/*
    //（/api/v3/* 是 301 → demo 营销页，跟随重定向会连接超时），spot_base_url
    // 保持 None 走 spot_base_url_or_default 推断的现货域 testnet.binance.vision。

    // E2E 时间窗起点：成交明细 / 资金流水只看窗口内，不受历史数据干扰
    let run_start_ms = chrono::Utc::now().timestamp_millis();

    let mut session = runtime
        .block_on(BinanceSession::new(e2e_config.clone()))
        .expect("构建 BinanceSession 失败");
    // 两条事件接收面都必须在 connect 前取走并持有（单次配发语义，无人消费时
    // 满队后 WS 发送失败）：
    // - market_rx：WsMessage 通道。订单域事件走这里（网关从里面筛 OrderUpdate）
    // - event_rx：统一事件口。账户域事件（Balance/Position/MarginCall）走这里
    let mut market_rx = session
        .market_data()
        .take_market_rx()
        .expect("行情通道装配失败");
    let mut event_rx = session.take_event_rx().expect("统一事件口装配失败");

    let mut report = E2eReport {
        entries: Vec::new(),
        ws_order_evt: false,
        ws_balance_evt: false,
        amend_ok: false,
        batch_cancel_ok: false,
        fetch_order_ok: false,
        book_consistent: false,
        depth_depleted: 0,
        margin_info_ok: false,
        mark_price_events: 0,
        oi_positive: false,
        funding_record: false,
    };

    // ── 1) connect：REST ping + 双 WS 建立，带重试（链路稳定性） ────
    let connected = e2e_step!(report, "connect", {
        let mut last_err = String::new();
        let mut ok = false;
        for attempt in 1..=REST_ATTEMPTS {
            match runtime.block_on(session.connect()) {
                Ok(()) => {
                    ok = true;
                    break;
                }
                Err(err) => {
                    last_err = err.to_string();
                    println!("[e2e] connect 第 {attempt} 次失败，重试: {last_err}");
                    sleep(Duration::from_millis(500 * attempt as u64));
                }
            }
        }
        if ok {
            Ok(())
        } else {
            Err(format!("重试 {REST_ATTEMPTS} 次仍失败: {last_err}"))
        }
    });
    let Some(()) = connected else {
        report.print();
        panic!("E2E 中止：connect 失败，无法继续后续步骤");
    };

    // ── 2) 合约余额（/fapi/v2/balance） ────
    e2e_step!(report, "合约余额", {
        runtime.block_on(async {
            let mut balances = session
                .account()
                .futures_balances()
                .await
                .map_err(|e| e.to_string())?;
            let usdt = balances.remove("USDT").ok_or_else(|| {
                format!(
                    "响应无 USDT 条目（键集 {:?}）",
                    balances.keys().collect::<Vec<_>>()
                )
            })?;
            if usdt.available <= Decimal::ZERO {
                return Err(format!(
                    "USDT 可用保证金 {} ≤ 0，先领测试币",
                    usdt.available
                ));
            }
            println!(
                "[e2e]   USDT available={} locked={}",
                usdt.available, usdt.locked
            );
            Ok(usdt.available)
        })
    });

    // ── 3) 现货余额（/api/v3/account，默认推断现货域） ────
    // 合约 testnet key 未在现货 testnet 注册：预期 -2015 业务错误。拿到业务码
    // 恰恰证明「签名请求已正确路由到现货域并被交易所校验拒绝」，链路本身是通的；
    // 若得到网络错误 / 其他异常，才是真故障。
    e2e_step!(report, "现货余额", {
        runtime.block_on(async {
            let result = session.account().spot_balances().await;
            match result {
                Ok(balances) => Err(format!(
                    "合约 key 不应能通过现货域鉴权，但查到币种数 {}",
                    balances.len()
                )),
                Err(err) => {
                    let msg = err.to_string();
                    if msg.contains("-2015") {
                        println!("[e2e]   现货域拒绝合约 key（预期业务错误）：{msg}");
                        Ok(())
                    } else {
                        Err(format!("预期 -2015 业务错误，实际：{msg}"))
                    }
                }
            }
        })
    });

    // ── 4) 订单历史（/fapi/v1/allOrders） ────
    e2e_step!(report, "历史订单", {
        runtime.block_on(async {
            let history = session
                .execution()
                .order_history(SYMBOL, None, None, 20)
                .await
                .map_err(|e| e.to_string())?;
            println!("[e2e]   最近订单 {} 笔", history.len());
            Ok(())
        })
    });

    // ── 5) 资金流水（/fapi/v1/income） ────
    e2e_step!(report, "资金流水", {
        runtime.block_on(async {
            // get_income 是会话内联的 py 对账专用通道（资金账本未纳入四域契约）
            let incomes = session
                .get_income(Some(SYMBOL), None, Some(run_start_ms - 3_600_000), None, 50)
                .await
                .map_err(|e| e.to_string())?;
            println!("[e2e]   近 1h 流水 {} 笔", incomes.len());
            Ok(())
        })
    });

    // ── 6) 前置清理：撤遗留单 / 单向持仓 / 平遗留仓（raw REST，保证可重复跑） ────
    e2e_step!(report, "前置清理", {
        cancel_stale_open_orders(&runtime, &e2e_config);
        ensure_one_way_mode(&runtime, &e2e_config);
        if position_amount(&runtime, &e2e_config) != Decimal::ZERO {
            println!("[e2e]   发现遗留持仓，先平掉");
            flatten_position(&runtime, &e2e_config);
        }
        Ok::<(), String>(())
    });

    // ── 7) 限价开仓：标记价 97% LIMIT 买单（远离盘口不成交，过 PERCENT_PRICE） ────
    let mark = mark_price(&runtime, &e2e_config);
    let limit_price = limit_price_below(mark);
    let limit_qty = Decimal::from_f64(SMOKE_QTY).expect("SMOKE_QTY 可转 Decimal");
    // 下单意图用四域契约 AbilityOrderSpec（exchanges 中立）；reduce_only/post_only 保持
    // 默认 false——过桥 order_from_spec 对 true 是显式拒绝而非静默丢弃
    let limit_accepted = e2e_step!(report, "限价开仓", {
        runtime
            .block_on(session.execution().submit_order(AbilityOrderSpec {
                client_order_id: AdapterOrderId::new(),
                symbol: ExchangeSymbol::new(SYMBOL),
                side: ExchangeSide::Buy,
                order_type: AdapterOrderType::Limit,
                price: Some(limit_price),
                quantity: limit_qty,
                time_in_force: Some(AdapterTif::Gtc),
                reduce_only: false,
                post_only: false,
                stop_price: None,
                callback_rate: None,
                working_type: None,
            }))
            .map_err(|e| e.to_string())
    });

    // ── 8) 挂单查询：openOrders 契约字段逐项断言 ────
    // 四域 open_orders 返回中立 OrderUpdate，不再携带 symbol/side/type/price/quantity
    // 字段面：品种过滤由查询入参、价格/数量由步骤 7 的 OrderSpec 入参保证；在此
    // 断言契约可表达项（NEW→Acknowledged、client 号匹配、未成交零回执）。
    let venue_limit_id = e2e_step!(report, "挂单查询", {
        match limit_accepted.as_ref().map(|ack| ack.client_order_id) {
            Some(cl) => runtime.block_on(async {
                // 挂单出现在 openOrders 有亚秒级延迟，轮询等待
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut found = None;
                while found.is_none() {
                    let orders = session
                        .execution()
                        .open_orders(Some(SYMBOL))
                        .await
                        .map_err(|e| e.to_string())?;
                    found = orders.iter().find(|o| o.client_order_id == cl).cloned();
                    if found.is_some() {
                        break;
                    }
                    if Instant::now() >= deadline {
                        return Err(format!(
                            "openOrders 5s 内未出现挂单 client=…{}",
                            tail6(&cl.to_string())
                        ));
                    }
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
                let order = found.expect("循环保证非空");
                let checks = [
                    (
                        "status",
                        matches!(order.status, AdapterOrderStatus::Acknowledged),
                        format!("={:?}", order.status),
                    ),
                    (
                        "filled_qty",
                        order.filled_qty == Decimal::ZERO,
                        format!("={}", order.filled_qty),
                    ),
                ];
                let bad: Vec<String> = checks
                    .iter()
                    .filter(|(_, ok, _)| !ok)
                    .map(|(name, _, v)| format!("{name}{v}"))
                    .collect();
                if !bad.is_empty() {
                    return Err(format!("openOrders 字段不一致: {}", bad.join(", ")));
                }
                println!(
                    "[e2e]   挂单在所（orderId={}），status=NEW 契约字段全部一致",
                    order.order_id
                );
                Ok(order.order_id.clone())
            }),
            None => Err("前置限价开仓失败，挂单查询步骤跳过".into()),
        }
    });

    // ── 9) 负向：cancel_order 双 id 缺省 → 本地拒绝（不发网） ────
    e2e_step!(report, "撤单缺参拒绝", {
        let t0 = Instant::now();
        let result = runtime.block_on(session.execution().cancel_order(OrderRef {
            symbol: ExchangeSymbol::new(SYMBOL),
            venue_order_id: None,
            client_order_id: None,
        }));
        let ms = t0.elapsed().as_millis();
        match result {
            Err(err)
                if err
                    .to_string()
                    .contains("neither client nor venue order id") =>
            {
                println!("[e2e]   本地拒绝（{ms}ms，未发网）: {err}");
                Ok(())
            }
            Err(err) => Err(format!("错误文案不符（期望双 id 缺省拒绝）: {err}")),
            Ok(_) => Err("双 id 缺省应被本地拒绝，却返回 Ok".into()),
        }
    });

    // ── 10) 负向：撤不存在的订单 → 交易所 -2011 原样传播 ────
    e2e_step!(report, "撤未知单-2011", {
        let result = runtime.block_on(session.execution().cancel_order(OrderRef::by_venue(
            ExchangeSymbol::new(SYMBOL),
            "99999999999".into(),
        )));
        match result {
            Err(err) if err.to_string().contains("-2011") => {
                println!("[e2e]   交易所拒绝: {err}");
                Ok(())
            }
            Err(err) => Err(format!("期望 -2011 Unknown order，实际: {err}")),
            Ok(_) => Err("撤不存在的单应失败，却返回 Ok".into()),
        }
    });

    // ── 11) 撤单：按交易所 orderId 撤限价单，等终态确认 ────
    e2e_step!(report, "撤单", {
        match venue_limit_id.clone() {
            Some(oid) => runtime.block_on(async {
                session
                    .execution()
                    .cancel_order(OrderRef::by_venue(ExchangeSymbol::new(SYMBOL), oid.clone()))
                    .await
                    .map_err(|e| e.to_string())?;
                // 终态确认：openOrders 消失 + allOrders 里 CANCELED
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    let orders = session
                        .execution()
                        .open_orders(Some(SYMBOL))
                        .await
                        .map_err(|e| e.to_string())?;
                    if orders.iter().any(|o| o.order_id == oid) {
                        if Instant::now() >= deadline {
                            return Err(format!("撤单后 5s openOrders 仍含 orderId={oid}"));
                        }
                        tokio::time::sleep(Duration::from_millis(300)).await;
                        continue;
                    }
                    let history = session
                        .execution()
                        .order_history(SYMBOL, None, None, 50)
                        .await
                        .map_err(|e| e.to_string())?;
                    let entry = history
                        .iter()
                        .find(|o| o.order_id == oid)
                        .ok_or_else(|| format!("allOrders 未找到订单 {oid}"))?;
                    if matches!(entry.status, AdapterOrderStatus::Cancelled { .. }) {
                        println!("[e2e]   orderId={oid} 已 CANCELED，openOrders 无此单");
                        return Ok(());
                    }
                    return Err(format!("订单状态 {:?}，期望 CANCELED", entry.status));
                }
            }),
            None => Err("前置挂单查询失败，撤单步骤跳过".into()),
        }
    });

    // ── 12) 市价开仓：MARKET 买 0.001 → 轮询 allOrders 到 FILLED ────
    let market_client = AdapterOrderId::new();
    let market_filled = e2e_step!(report, "市价开仓", {
        runtime.block_on(async {
            session
                .execution()
                .submit_order(AbilityOrderSpec {
                    client_order_id: market_client,
                    symbol: ExchangeSymbol::new(SYMBOL),
                    side: ExchangeSide::Buy,
                    order_type: AdapterOrderType::Market,
                    price: None,
                    quantity: limit_qty,
                    time_in_force: Some(AdapterTif::Gtc),
                    reduce_only: false,
                    post_only: false,
                    stop_price: None,
                    callback_rate: None,
                    working_type: None,
                })
                .await
                .map_err(|e| e.to_string())?;
            let deadline = Instant::now() + FILL_TIMEOUT;
            loop {
                let history = session
                    .execution()
                    .order_history(SYMBOL, None, None, 20)
                    .await
                    .map_err(|e| e.to_string())?;
                if let Some(order) = history.iter().find(|o| o.client_order_id == market_client) {
                    // EXPIRED 在契约里与 CANCELED 同归 Cancelled（含已成交量）
                    if let AdapterOrderStatus::Filled { filled_qty, .. } = order.status.clone() {
                        println!(
                            "[e2e]   市价单 FILLED：executedQty={filled_qty} orderId={}",
                            order.order_id
                        );
                        return Ok(filled_qty);
                    }
                    if matches!(
                        order.status,
                        AdapterOrderStatus::Cancelled { .. } | AdapterOrderStatus::Rejected { .. }
                    ) {
                        return Err(format!(
                            "市价单异常终态 {:?}（filled={}）",
                            order.status, order.filled_qty
                        ));
                    }
                }
                if Instant::now() >= deadline {
                    return Err(format!("{}s 内市价单未 FILLED", FILL_TIMEOUT.as_secs()));
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        })
    });

    // ── 13) 持仓查询：side=Buy、数量=成交量；对不上用 raw positionRisk 交叉 ────
    e2e_step!(report, "持仓查询", {
        match market_filled {
            Some(filled) => {
                // adapter 侧断言（? 只能在 async 块内用）；raw 交叉定位放在外面，
                // position_amount 内部 block_on，不能进 runtime.block_on 嵌套
                let adapter_out: Result<(), String> = runtime.block_on(async {
                    // testnet 持仓视图复制可能滞后于成交回报（2026-12-02 轮实测：
                    // 成交已回报、raw positionRisk 有仓，session 读视图 10s 内仍
                    // 不含该品种），轮询等待而非单次即判；side/qty 判据本身不变。
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
                    loop {
                        let positions = session
                            .account()
                            .positions()
                            .await
                            .map_err(|e| e.to_string())?;
                        match positions.iter().find(|p| p.symbol.0 == SYMBOL) {
                            Some(p) if p.side == ExchangeSide::Buy && p.quantity == filled => {
                                println!(
                                    "[e2e]   持仓 {:?} 数量={} 均价={}",
                                    p.side, p.quantity, p.avg_entry_price
                                );
                                return Ok(());
                            }
                            Some(p) => {
                                return Err(format!(
                                    "持仓 {:?} qty={} ≠ 成交量 {}",
                                    p.side, p.quantity, filled
                                ));
                            }
                            None if tokio::time::Instant::now() >= deadline => {
                                return Err(
                                    "get_positions 未返回 BTCUSDT（可能吞错返空）".to_string()
                                );
                            }
                            None => tokio::time::sleep(Duration::from_millis(500)).await,
                        }
                    }
                });
                match adapter_out {
                    Ok(()) => Ok(()),
                    Err(msg) => {
                        let raw = position_amount(&runtime, &e2e_config);
                        Err(format!("{msg}（raw positionAmt={raw}）"))
                    }
                }
            }
            None => Err("前置市价开仓失败，持仓查询步骤跳过".into()),
        }
    });

    // ── 14) 成交明细：trade_id 均为 binfut:SYMBOL: 归一格式（与 WS 回报同源） ────
    e2e_step!(report, "成交明细", {
        runtime.block_on(async {
            let trades = session
                .execution()
                .my_trades(SYMBOL, Some(run_start_ms), None, 200)
                .await
                .map_err(|e| e.to_string())?;
            if trades.is_empty() {
                return Err("窗口内应至少有 1 笔市价成交".into());
            }
            let prefix = format!("binfut:{SYMBOL}:");
            let malformed: Vec<&str> = trades
                .iter()
                .map(|t| t.trade_id.as_str())
                .filter(|id| !id.starts_with(&prefix))
                .collect();
            if !malformed.is_empty() {
                return Err(format!("trade_id 归一格式异常: {malformed:?}"));
            }
            let first = &trades[0];
            println!(
                "[e2e]   {} 笔成交，样例 {}: qty={} price={} side={:?}",
                trades.len(),
                first.trade_id,
                first.qty,
                first.price,
                first.side
            );
            Ok(())
        })
    });

    // ── 15) 市价平仓：MARKET 卖出等量 → 轮询 FILLED ────
    let close_client = AdapterOrderId::new();
    e2e_step!(report, "市价平仓", {
        match market_filled {
            Some(filled) => runtime.block_on(async {
                session
                    .execution()
                    .submit_order(AbilityOrderSpec {
                        client_order_id: close_client,
                        symbol: ExchangeSymbol::new(SYMBOL),
                        side: ExchangeSide::Sell,
                        order_type: AdapterOrderType::Market,
                        price: None,
                        quantity: filled,
                        time_in_force: Some(AdapterTif::Gtc),
                        reduce_only: false,
                        post_only: false,
                        stop_price: None,
                        callback_rate: None,
                        working_type: None,
                    })
                    .await
                    .map_err(|e| e.to_string())?;
                let deadline = Instant::now() + FILL_TIMEOUT;
                loop {
                    let history = session
                        .execution()
                        .order_history(SYMBOL, None, None, 20)
                        .await
                        .map_err(|e| e.to_string())?;
                    if let Some(order) = history.iter().find(|o| o.client_order_id == close_client)
                    {
                        if let AdapterOrderStatus::Filled { filled_qty, .. } = order.status.clone()
                        {
                            if filled_qty != filled {
                                return Err(format!("平仓量 {filled_qty} ≠ 开仓量 {filled}"));
                            }
                            println!(
                                "[e2e]   平仓单 FILLED：executedQty={filled_qty}（与开仓量对齐）"
                            );
                            return Ok(());
                        }
                        if matches!(
                            order.status,
                            AdapterOrderStatus::Cancelled { .. }
                                | AdapterOrderStatus::Rejected { .. }
                        ) {
                            return Err(format!("平仓单异常终态 {:?}", order.status));
                        }
                    }
                    if Instant::now() >= deadline {
                        return Err(format!("{}s 内平仓单未 FILLED", FILL_TIMEOUT.as_secs()));
                    }
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
            }),
            None => Err("前置市价开仓失败，平仓步骤跳过".into()),
        }
    });

    // ── 16) 持仓归零（session + raw 双侧） ────
    e2e_step!(report, "持仓归零", {
        let raw = position_amount(&runtime, &e2e_config);
        match runtime.block_on(session.account().positions()) {
            Ok(positions) => {
                if let Some(p) = positions.iter().find(|p| p.symbol.0 == SYMBOL) {
                    Err(format!("平仓后 session 仍返回持仓 {:?}", p))
                } else if raw != Decimal::ZERO {
                    Err(format!("raw positionRisk positionAmt={raw}，未归零"))
                } else {
                    println!("[e2e]   session 与 raw 侧持仓均为 0");
                    Ok(())
                }
            }
            Err(err) => Err(err.to_string()),
        }
    });

    // ── 17) 资金流水含手续费：窗口内必有 COMMISSION ────
    e2e_step!(report, "流水含手续费", {
        runtime.block_on(async {
            let incomes = session
                .get_income(Some(SYMBOL), None, Some(run_start_ms), None, 200)
                .await
                .map_err(|e| e.to_string())?;
            let fees: Vec<String> = incomes
                .iter()
                .filter(|r| r.income_type == "COMMISSION")
                .map(|r| format!("{}{}", r.income, r.asset))
                .collect();
            if fees.is_empty() {
                return Err(format!(
                    "窗口内 {} 笔流水未见 COMMISSION（成交必有手续费）",
                    incomes.len()
                ));
            }
            println!(
                "[e2e]   窗口内流水 {} 笔，手续费: {}",
                incomes.len(),
                fees.join(", ")
            );
            Ok(())
        })
    });

    // ── 18) WS 订单事件（计划 Task 1.3 步骤 19）：新 LIMIT 挂单 → 等回报 ────
    // 订单域回报走 WsMessage 通道（session 内复用 market_tx），接收面即 connect 前
    // 持有的 market_rx；统一事件口不含 Order。limit_price 复用步骤 7 的 97%
    // 标记价（远离盘口不会成交），5s 内等 NEW→Acknowledged，随后撤单清理现场。
    // 通道里积压着步骤 7~15 产生的历史订单回报，按 client_order_id 过滤跳过。
    let order_event_client = AdapterOrderId::new();
    let order_event = e2e_step!(report, "订单事件", {
        runtime.block_on(async {
            session
                .execution()
                .submit_order(AbilityOrderSpec {
                    client_order_id: order_event_client,
                    symbol: ExchangeSymbol::new(SYMBOL),
                    side: ExchangeSide::Buy,
                    order_type: AdapterOrderType::Limit,
                    price: Some(limit_price),
                    quantity: limit_qty,
                    time_in_force: Some(AdapterTif::Gtc),
                    reduce_only: false,
                    post_only: false,
                    stop_price: None,
                    callback_rate: None,
                    working_type: None,
                })
                .await
                .map_err(|e| e.to_string())?;
            let wait_ack = async {
                loop {
                    match market_rx.recv().await {
                        Some(WsMessage::OrderUpdate(update))
                            if update.client_order_id == order_event_client
                                && matches!(update.status, AdapterOrderStatus::Acknowledged) =>
                        {
                            return Ok(update);
                        }
                        // 本单的非 ack 回报 / 历史订单回报 / 行情帧：都不是要等的事件
                        Some(_) => {}
                        None => return Err("WS 通道已关闭".to_string()),
                    }
                }
            };
            let update = tokio::time::timeout(EVENT_TIMEOUT, wait_ack)
                .await
                .map_err(|_| {
                    format!(
                        "{EVENT_TIMEOUT:?} 内未收到新挂单的 Ack 回报（client=…{}）",
                        tail6(&order_event_client.to_string())
                    )
                })??;
            println!(
                "[e2e]   订单事件 orderId={} status={:?} filled={}",
                update.order_id, update.status, update.filled_qty
            );
            // 撤单清理现场；撤单终态回报留在通道里由收尾步骤兜底
            session
                .execution()
                .cancel_order(OrderRef::by_client(
                    ExchangeSymbol::new(SYMBOL),
                    order_event_client,
                ))
                .await
                .map_err(|e| e.to_string())?;
            Ok(())
        })
    });
    report.ws_order_evt = order_event.is_some();

    // ── 19) WS 余额事件（计划 Task 1.3 步骤 20）：市价成交 → Balance ────
    // 账户域事件走统一事件口。先抽干历史缓冲事件，再市价开仓：其后收到的首个
    // Balance 必然由本步成交驱动，不会误吃步骤 12/15 成交的残留事件。
    let balance_event = e2e_step!(report, "余额事件", {
        runtime.block_on(async {
            let mut drained = 0usize;
            // 抽干 connect 以来的历史缓冲事件，保证其后首个 Balance 由本步成交驱动
            while let Ok(event) = event_rx.try_recv() {
                drained += 1;
                println!("[e2e]   抽干历史事件：{event:?}");
            }
            session
                .execution()
                .submit_order(AbilityOrderSpec {
                    client_order_id: AdapterOrderId::new(),
                    symbol: ExchangeSymbol::new(SYMBOL),
                    side: ExchangeSide::Buy,
                    order_type: AdapterOrderType::Market,
                    price: None,
                    quantity: limit_qty,
                    time_in_force: Some(AdapterTif::Gtc),
                    reduce_only: false,
                    post_only: false,
                    stop_price: None,
                    callback_rate: None,
                    working_type: None,
                })
                .await
                .map_err(|e| e.to_string())?;
            let wait_balance = async {
                loop {
                    match event_rx.recv().await {
                        Some(ExchangeEvent::Balance(balance)) => return Ok(balance),
                        // 诊断：非 Balance 的账户域事件逐条打印，定位事件流状态
                        Some(other) => println!("[e2e]   等待余额：收到 {other:?}"),
                        None => return Err("统一事件口已关闭".to_string()),
                    }
                }
            };
            let balance = tokio::time::timeout(EVENT_TIMEOUT, wait_balance)
                .await
                .map_err(|_| format!("{EVENT_TIMEOUT:?} 内未收到 ExchangeEvent::Balance"))??;
            println!(
                "[e2e]   余额事件 {}：wallet={} change={}（先抽干历史事件 {drained} 条）",
                balance.asset, balance.wallet, balance.change
            );
            Ok(())
        })
    });
    report.ws_balance_evt = balance_event.is_some();

    // ── 20) 原位改单（计划 Task 2.4 步骤 21）：LIMIT 挂单 → amend 改价 ────
    // 期货 Modify Order 是原位修改：订单保持同一 client/venue id，改后重新入
    // 撮合队列（没有 cancelReplace / 新 cid）。改价只下移一个 tick（PRICE_DP=0.1），
    // 仍在标记价 97% 附近，远离盘口不成交。
    // 断言：回执 cid 与原 cid 一致 + 同一 cid 查到 NEW 且交易所侧 price 已变更。
    let amended_cid = e2e_step!(report, "原位改单", {
        // 原 cid 与改价目标定义在 async 块外：block_on 之后的同步轮询
        // （状态收敛 + raw 查价）也要用它们
        let orig_cid = AdapterOrderId::new();
        let amended_price = (limit_price - Decimal::new(1, PRICE_DP)).round_dp(PRICE_DP);
        runtime.block_on(async {
            session
                .execution()
                .submit_order(AbilityOrderSpec {
                    client_order_id: orig_cid,
                    symbol: ExchangeSymbol::new(SYMBOL),
                    side: ExchangeSide::Buy,
                    order_type: AdapterOrderType::Limit,
                    price: Some(limit_price),
                    quantity: limit_qty,
                    time_in_force: Some(AdapterTif::Gtc),
                    reduce_only: false,
                    post_only: false,
                    stop_price: None,
                    callback_rate: None,
                    working_type: None,
                })
                .await
                .map_err(|e| e.to_string())?;
            // 改单打在「尚未在簿上可见」的订单上会直接 -2013：改单前先轮询
            // 确认原单已到 NEW（fetch 短暂 -2013 视为未就绪继续等）
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let check = session
                    .execution()
                    .fetch_order(OrderRef::by_client(ExchangeSymbol::new(SYMBOL), orig_cid))
                    .await;
                match check {
                    Ok(order) if matches!(&order.status, AdapterOrderStatus::Acknowledged) => break,
                    Ok(order) => {
                        if Instant::now() >= deadline {
                            return Err(format!("原单 5s 内未到 NEW：{:?}", order.status));
                        }
                    }
                    Err(err) => {
                        if Instant::now() >= deadline {
                            return Err(format!("原单 5s 内不可查：{err}"));
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            let ack = session
                .execution()
                .amend_order(AmendOrder {
                    locate: OrderRef::by_client(ExchangeSymbol::new(SYMBOL), orig_cid),
                    side: ExchangeSide::Buy,
                    order_type: AdapterOrderType::Limit,
                    quantity: limit_qty,
                    price: Some(amended_price),
                    time_in_force: Some(AdapterTif::Gtc),
                })
                .await
                .map_err(|e| e.to_string())?;
            Ok::<_, String>(ack.client_order_id)
        })
        .and_then(|ack_cid| {
            // 原位语义：回执必须回流同一个 client order id
            if ack_cid != orig_cid {
                return Err(format!(
                    "改单回执 cid…{} 与原 cid…{} 不一致（期货改单应为原位修改）",
                    tail6(&ack_cid.to_string()),
                    tail6(&orig_cid.to_string())
                ));
            }
            // 改单终态在 testnet 有亚秒级延迟：同步轮询同一 cid 的状态与交易所侧
            // 价格（OrderUpdate 不带价格字段，price 用 raw 查单核对）；
            // 查单短暂 -2013 不中断轮询，到截止仍不收敛才判失败
            let deadline = Instant::now() + STREAM_TIMEOUT;
            loop {
                let status = runtime.block_on(async {
                    session
                        .execution()
                        .fetch_order(OrderRef::by_client(ExchangeSymbol::new(SYMBOL), orig_cid))
                        .await
                });
                let raw = signed_get(
                    &runtime,
                    &e2e_config,
                    "/fapi/v1/order",
                    &format!("symbol={SYMBOL}&origClientOrderId={orig_cid}"),
                );
                let venue_price = raw
                    .get("price")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<Decimal>().ok());
                let still_new = matches!(
                    status.as_ref().map(|order| &order.status),
                    Ok(AdapterOrderStatus::Acknowledged)
                );
                if still_new && venue_price == Some(amended_price) {
                    println!(
                        "[e2e]   cid…{} 原位改价 {}（仍 NEW，交易所侧 price 已更新）",
                        tail6(&orig_cid.to_string()),
                        amended_price
                    );
                    return Ok(orig_cid);
                }
                if Instant::now() >= deadline {
                    let described = match &status {
                        Ok(order) => format!("{:?}", order.status),
                        Err(err) => format!("查单错误 {err}"),
                    };
                    return Err(format!(
                        "10s 内原位改单未收敛：状态 {described}，交易所侧 price {venue_price:?}（期望 {amended_price}）"
                    ));
                }
                std::thread::sleep(Duration::from_millis(300));
            }
        })
    });
    report.amend_ok = amended_cid.is_some();

    // ── 21) 批量撤（计划 Task 2.4 步骤 22）：连挂 3 单 → cancel_batch ────
    // 逐单核对 CancelReport：ok 且撤后状态 CANCELED。回执未带状态时用
    // fetch_order 精确查单兜底确认（不降级为 skip）；失败单打印交易所原文。
    let batch_cids = e2e_step!(report, "批量撤单", {
        runtime.block_on(async {
            let mut cids = Vec::new();
            for _ in 0..3 {
                let cid = AdapterOrderId::new();
                session
                    .execution()
                    .submit_order(AbilityOrderSpec {
                        client_order_id: cid,
                        symbol: ExchangeSymbol::new(SYMBOL),
                        side: ExchangeSide::Buy,
                        order_type: AdapterOrderType::Limit,
                        price: Some(limit_price),
                        quantity: limit_qty,
                        time_in_force: Some(AdapterTif::Gtc),
                        reduce_only: false,
                        post_only: false,
                        stop_price: None,
                        callback_rate: None,
                        working_type: None,
                    })
                    .await
                    .map_err(|e| e.to_string())?;
                cids.push(cid);
            }
            let locates: Vec<OrderRef> = cids
                .iter()
                .map(|cid| OrderRef::by_client(ExchangeSymbol::new(SYMBOL), *cid))
                .collect();
            let reports = session
                .execution()
                .cancel_batch(locates)
                .await
                .map_err(|e| e.to_string())?;
            if reports.len() != cids.len() {
                return Err(format!(
                    "批撤回执数 {} 与下单数 {} 不一致",
                    reports.len(),
                    cids.len()
                ));
            }
            // 逐单核对，收集全部问题后一次性报告（不因首单失败丢掉其余单证据）
            let mut problems = Vec::new();
            for (cid, cancel_report) in cids.iter().zip(reports.iter()) {
                let cid_text = cid.to_string();
                let tag = tail6(&cid_text);
                if !cancel_report.ok {
                    problems.push(format!(
                        "cid…{tag} 撤单失败: {}",
                        cancel_report.error.as_deref().unwrap_or("无错误原文")
                    ));
                    continue;
                }
                // 回执状态可能缺失：缺失时走精确查单确认终态
                let canceled = match cancel_report.status.as_ref() {
                    Some(AdapterOrderStatus::Cancelled { .. }) => true,
                    _ => {
                        let detail = session
                            .execution()
                            .fetch_order(OrderRef::by_client(ExchangeSymbol::new(SYMBOL), *cid))
                            .await
                            .map_err(|e| e.to_string())?;
                        matches!(&detail.status, AdapterOrderStatus::Cancelled { .. })
                    }
                };
                if canceled {
                    println!(
                        "[e2e]   cid…{tag} → CANCELED（回执状态 {:?}）",
                        cancel_report.status
                    );
                } else {
                    problems.push(format!(
                        "cid…{tag} 状态 {:?}，期望 CANCELED",
                        cancel_report.status
                    ));
                }
            }
            if !problems.is_empty() {
                return Err(problems.join("; "));
            }
            Ok(cids)
        })
    })
    .unwrap_or_default();
    report.batch_cancel_ok = batch_cids.len() == 3;

    // ── 22) 精确查单（计划 Task 2.4 步骤 23）：cancel_all 后 fetch_order ────
    // 步骤 20 改单后的订单仍挂在簿上（原位改单不换 cid），用 cancel_all 全撤后
    // 按该 cid 精确查单；步骤 20 失败时退回步骤 21 的首单 cid（该单已被批撤，
    // 状态同为 CANCELED）。
    let probe_cid = amended_cid.or_else(|| batch_cids.first().copied());
    let fetch_step = e2e_step!(report, "精确查单", {
        match probe_cid {
            Some(cid) => runtime.block_on(async {
                let canceled_count = session
                    .execution()
                    .cancel_all(SYMBOL)
                    .await
                    .map_err(|e| e.to_string())?;
                println!("[e2e]   cancel_all 撤销 {canceled_count} 张挂单");
                // testnet 读视图复制滞后于撤单回执（2026-12-02 轮实测：回执已
                // Cancelled、间隔 <1s 的单次 fetch 仍读到 Acknowledged），轮询
                // 等待终态而非单次即判；终态判据本身不变。
                let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
                let detail = loop {
                    let d = session
                        .execution()
                        .fetch_order(OrderRef::by_client(ExchangeSymbol::new(SYMBOL), cid))
                        .await
                        .map_err(|e| e.to_string())?;
                    if matches!(&d.status, AdapterOrderStatus::Cancelled { .. }) {
                        break d;
                    }
                    if tokio::time::Instant::now() >= deadline {
                        return Err(format!(
                            "fetch_order cid…{} 状态 {:?}，期望 CANCELED",
                            tail6(&cid.to_string()),
                            d.status
                        ));
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                };
                println!(
                    "[e2e]   fetch_order cid…{} → CANCELED（orderId={}）",
                    tail6(&cid.to_string()),
                    detail.order_id
                );
                Ok(())
            }),
            None => Err("前置改单/批撤均失败，精确查单缺少可查 cid".into()),
        }
    });
    report.fetch_order_ok = fetch_step.is_some();

    // ── 23) 盘口一致性（计划 Task 3.3 步骤 24）──
    // subscribe_book 内部最多等 15s 首个快照；随后每 2s 拉一次 REST depth（公开端点）
    // 与共享簿 best_bid/best_ask 交叉验证。
    // 判据（2026-12 真网三轮共 ~50 轮实测定稿）：
    //   引擎修复前断链/死簿 0 轮一致，修复后流活性正常（零断链、luid 持续推进）。
    //   e2e8 分诊轮实测定音：双侧 luid 完全对齐（lag = rest_luid − book_luid == 0）的
    //   5 轮全部逐点一致；lag>0 或 lag<0 的轮几乎必超容差，且 book 恰为上一轮 REST
    //   值（R5→R6、R10→R11 复现）——纯差分 depth 流 100ms 聚合 + 代理链路 ~600ms
    //   时延的传导滞后，两侧时延独立抖动（lag ∈ [-2156, 10768]），与引擎合成正确性
    //   无关。因此：
    //   1) 死簿必杀：book.last_update_id 连续 8 轮不推进 → 立即判负（增量流已死）；
    //   2) 唯一有效判据：lag==0（双方覆盖同一事件点）时双侧 top1 必须一致——
    //      直接检验引擎合成正确性（死簿/错档/漏更新时该判据恒不命中）；
    //   3) DepthDepleted/逐点抵消率/lag 极值只记录，不判成败（时延抖动噪声）。
    //   窗口 60s：lag==0 命中率 ~30%（时延巧合对齐），40s 窗期望 4~5 次，60s 余量足。
    // DepthDepleted 计数提升到步骤体外：无论步骤成败都如实写入报告
    let mut depth_depleted: u32 = 0;
    let book_step = e2e_step!(report, "盘口一致性", {
        runtime.block_on(async {
            // 首订阅 ready 窗口仅 15s，网络差（代理/REST 反复传输失败）时不够；
            // 维护任务超时后仍在重试、快照就绪为原地覆盖同一 RwLock（占位 Arc
            // 自动变活）、任务放弃分支会清表允许重spawn——三种情况轮询订阅
            // + last_update_id > 0 都能正确收敛。
            let book = {
                let deadline = Instant::now() + Duration::from_secs(40);
                loop {
                    if let Ok(b) = session
                        .market_data()
                        .subscribe_book(ExchangeSymbol::new(SYMBOL))
                        .await
                        && b.read().await.last_update_id > 0
                    {
                        break b;
                    }
                    if Instant::now() >= deadline {
                        return Err(
                            "40s 内未完成首个快照同步：luid 仍为 0 或订阅持续失败".to_string()
                        );
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            };
            let tick = Decimal::new(1, PRICE_DP);
            let depth_url = format!(
                "{}/fapi/v1/depth?symbol={SYMBOL}&limit=5",
                e2e_config.rest_base_url.trim_end_matches('/')
            );
            let client = build_http_client(&e2e_config);
            let deadline = Instant::now() + Duration::from_secs(60);
            let mut round: u32 = 0;
            let mut strong_rounds: u32 = 0;
            let mut max_tick_diff = Decimal::ZERO;
            let mut last_luid: i64 = -1;
            let mut stall: u32 = 0;
            let mut lag0_consistent: u32 = 0; // lag==0 且双侧 top1 一致 = 引擎正确性直接证据
            // lag 极值只作分诊归档（时延抖动噪声，不判成败）
            let mut lag_min: i64 = i64::MAX;
            let mut lag_max: i64 = i64::MIN;
            // 失败时回显最后一轮的四方数值，定位是簿滞后还是 REST 慢
            let mut last: (
                Option<Decimal>,
                Option<Decimal>,
                Option<Decimal>,
                Option<Decimal>,
            ) = (None, None, None, None);
            while Instant::now() < deadline {
                // 先抽事件口：维护任务的断链自愈会连发 DepthDepleted，只计数不判失败
                while let Ok(event) = event_rx.try_recv() {
                    if let ExchangeEvent::DepthDepleted { symbol, reason } = event {
                        depth_depleted += 1;
                        println!("[e2e]   DepthDepleted: {symbol} {reason}");
                        if depth_depleted == 3 {
                            println!(
                                "[e2e]   提示：DepthDepleted 已 3 次（>2，网络不稳，人工评估）"
                            );
                        }
                    }
                }
                round += 1;
                // REST 快照与 WS 增量互为独立数据源；网络/解析失败只算本轮不一致
                let (rest_bid, rest_ask, rest_luid) = match client.get(&depth_url).send().await {
                    Ok(resp) if resp.status().is_success() => match resp.json::<Value>().await {
                        Ok(body) => (
                            top_level_price(&body, "bids"),
                            top_level_price(&body, "asks"),
                            body["lastUpdateId"].as_i64(),
                        ),
                        Err(_) => (None, None, None),
                    },
                    _ => (None, None, None),
                };
                let (book_bid, book_ask, book_luid) = {
                    let view = book.read().await;
                    (view.best_bid(), view.best_ask(), view.last_update_id)
                };
                let close = |lhs: Option<Decimal>, rhs: Option<Decimal>| match (lhs, rhs) {
                    (Some(a), Some(b)) => (a - b).abs() <= tick,
                    _ => false,
                };
                let consistent = close(book_bid, rest_bid) && close(book_ask, rest_ask);
                strong_rounds += consistent as u32;
                // 价差刻度（tick 数）：定界「档位级滞后」与「死簿级久离」
                let tick_diff = |lhs: Option<Decimal>, rhs: Option<Decimal>| match (lhs, rhs) {
                    (Some(a), Some(b)) => (a - b).abs() / tick,
                    _ => Decimal::ZERO,
                };
                max_tick_diff = max_tick_diff
                    .max(tick_diff(book_bid, rest_bid))
                    .max(tick_diff(book_ask, rest_ask));
                // 流活性：last_update_id 连续 8 轮不推进 → 死簿，立即判负
                if book_luid == last_luid {
                    stall += 1;
                } else {
                    stall = 0;
                }
                last_luid = book_luid;
                if stall >= 8 {
                    return Err(format!(
                        "book.last_update_id 连续 {stall} 轮未推进（last={book_luid}），增量流已死"
                    ));
                }
                // lag = rest_luid − book_luid：正值 = book 落后 REST，负值 = book 领先
                let lag = rest_luid.map(|r| r - book_luid);
                if let Some(l) = lag {
                    lag_min = lag_min.min(l);
                    lag_max = lag_max.max(l);
                }
                if lag == Some(0) && consistent {
                    lag0_consistent += 1;
                }
                println!(
                    "[e2e]   盘口 round {round}: book {book_bid:?}/{book_ask:?} (luid={book_luid}) \
                     vs rest {rest_bid:?}/{rest_ask:?} (luid={rest_luid:?}, lag={lag:?}) → {}",
                    if consistent { "强一致" } else { "超容差" }
                );
                if book_bid.is_none() || book_ask.is_none() {
                    println!("[e2e]   共享簿暂无盘口（快照未就绪），本轮按超容差处理");
                }
                last = (book_bid, book_ask, rest_bid, rest_ask);
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            let strong_rate = Decimal::from(strong_rounds) / Decimal::from(round);
            if round >= 8 && lag0_consistent >= 3 {
                return Ok(true);
            }
            let lag_note = if lag_min <= lag_max {
                format!("lag 范围 [{lag_min}, {lag_max}]")
            } else {
                "lag 无数据".to_string()
            };
            Err(format!(
                "盘口一致性未达标（共 {round} 轮，对齐一致 {lag0_consistent} 轮（需 ≥3），\
                 逐点一致 {strong_rounds} 轮 = {strong_rate}，最大价差 {max_tick_diff} tick，\
                 {lag_note}，DepthDepleted {depth_depleted} 次，\
                 最后 book {:?}/{:?} vs rest {:?}/{:?}）",
                last.0, last.1, last.2, last.3
            ))
        })
    });
    report.depth_depleted = depth_depleted;
    if let Some(consistent) = book_step {
        report.book_consistent = consistent;
    }

    // ── 25) 账户总览一致性（M4 Task 4.2）：account_view 与原始签名 REST 交叉验证 ────
    // ① info.total_balance 与 REST /fapi/v2/account totalMarginBalance 相对差 ≤1e-3：
    //    引擎映射取 totalMarginBalance（= wallet + upnl，account.rs L88 有踩坑注释），
    //    计划文案原写 totalWalletBalance 系笔误——wallet 口径与引擎「含未实现盈亏」
    //    语义在有持仓时必然不等，判据跟实际数据源对齐；
    //    判据 v2（1e-9 → 相对差 1e-3）：两边是两次独立 REST 快照，testnet 账户有
    //    非本测试导入的历史残留仓（如 ETH/LTC），totalMarginBalance 内嵌 upnl 随
    //    mark 逐秒波动（实测 7.7s 步骤内漂 0.013 USDT = 3.4e-6 相对）。1e-9 绝对差
    //    把市场漂移误判为引擎错；1e-3 保留分辨「字段映射错」（如错映射 wallet，
    //    有仓时差 = upnl ≈ 8.5e-3 相对），丢弃 tick 级时序噪声；
    // ② symbol_margins 与 /fapi/v2/positionRisk 联表：notional 同为 |positionAmt|×mark
    //    的两次取数，相对差同判 1e-3（markPrice 在两次快照间漂移）；
    // ③ 活跃品种集合双向硬一致（时序无感）：REST 活跃品种 engine 必须有条目，
    //    engine 条目必须在 REST 活跃集合内（防"引擎臆造持仓"——原判据只在
    //    双侧全空分支防住单向）。
    // signed_get（内部 block_on）不能进 async 块：两份签名 REST 在同步上下文先拉好，
    // 与「原位改单」步骤的 chase 循环同一模式
    let rest_account = signed_get(&runtime, &e2e_config, "/fapi/v2/account", "");
    let rest_positions = signed_get(&runtime, &e2e_config, "/fapi/v2/positionRisk", "");
    // 判据 v2 统一相对阈：总余额与 notional 均为"两次快照"的量级一致性断言
    let rel_tol = Decimal::new(1, 3);
    let margin_step = e2e_step!(report, "margin_view", runtime.block_on(async {
        let view = session
            .account()
            .account_view()
            .await
            .map_err(|e| format!("account_view: {e}"))?;

        let total_margin = rest_account["totalMarginBalance"]
            .as_str()
            .ok_or("REST /fapi/v2/account 缺 totalMarginBalance")?
            .parse::<Decimal>()
            .map_err(|e| format!("totalMarginBalance 解析失败: {e}"))?;
        let margin_diff = (view.info.total_balance - total_margin).abs();
        let margin_denom = view.info.total_balance.abs().max(total_margin.abs());
        let margin_rel = if margin_denom == Decimal::ZERO {
            Decimal::ZERO
        } else {
            margin_diff / margin_denom
        };
        if margin_rel > rel_tol {
            return Err(format!(
                "账户总余额相对差超阈：account_view={} vs REST totalMarginBalance={total_margin}（差 {margin_diff}，rel={margin_rel}）；\
                 若为外部导入仓位的市场漂移请核对 mark 波动",
                view.info.total_balance
            ));
        }

        let rows = rest_positions
            .as_array()
            .ok_or("REST /fapi/v2/positionRisk 应为数组")?;
        // 诊断输出：engine 聚合视图与 REST 行数基数（用于失配时分诊）
        println!(
            "[e2e]   联表基数：account_view 品种数={}，REST 行数={}",
            view.symbol_margins.len(),
            rows.len()
        );
        println!(
            "[e2e]   account_view 品种：{:?}",
            view.symbol_margins
                .iter()
                .map(|m| m.symbol.0.clone())
                .collect::<Vec<_>>()
        );
        let mut rest_active = std::collections::HashSet::new();
        let mut checked = 0usize;
        for row in rows {
            let sym = row["symbol"].as_str().unwrap_or_default();
            if sym.is_empty() {
                continue;
            }
            // positionRisk 空仓行（positionAmt=0）不参与联表
            let amt = row["positionAmt"]
                .as_str()
                .unwrap_or("0")
                .parse::<Decimal>()
                .map_err(|e| format!("{sym} positionAmt 解析失败: {e}"))?;
            if amt == Decimal::ZERO {
                continue;
            }
            let mark = row["markPrice"]
                .as_str()
                .unwrap_or("0")
                .parse::<Decimal>()
                .map_err(|e| format!("{sym} markPrice 解析失败: {e}"))?;
            let Some(engine) = view
                .symbol_margins
                .iter()
                .find(|m| m.symbol.0 == sym)
            else {
                return Err(format!("account_view 缺品种 {sym} 的保证金明细"));
            };
            let rest_notional = amt.abs() * mark;
            let denom = engine.notional.max(rest_notional);
            let rel = if denom == Decimal::ZERO {
                Decimal::ZERO
            } else {
                (engine.notional - rest_notional).abs() / denom
            };
            if rel >= rel_tol {
                return Err(format!(
                    "{sym} notional 相对差超阈：account_view={} vs positionRisk {rest_notional}（rel={rel}）",
                    engine.notional
                ));
            }
            rest_active.insert(sym.to_string());
            checked += 1;
        }
        // ③ 反向：engine 条目必须都在 REST 活跃集合内（防"引擎臆造持仓"）
        for m in &view.symbol_margins {
            if !rest_active.contains(m.symbol.0.as_str()) {
                return Err(format!(
                    "positionRisk 无活跃持仓 {} 但 account_view 报该品种明细",
                    m.symbol.0
                ));
            }
        }
        if checked == 0 {
            println!("[e2e]   账户总览联表：无活跃持仓，两侧均为空集，一致");
        } else {
            println!("[e2e]   账户总览联表：{checked} 个活跃品种 集合/notional 全部一致");
        }
        Ok(())
    }));
    report.margin_info_ok = margin_step.is_some();

    // ── 26) 推流标记价（M5 步骤 26）：10s 窗口内事件口 ≥1 条 MarkPrice ────
    // markPrice 走单品种流、随品种订阅落在市场 WS 上。E2E 到本步从未订阅市场
    // WS（前置步骤的消息都不经事件口），故先 subscribe 再抽干存量、开 10s
    // 窗口只数「新增」批次——连通性的实时性证明。此刻已过全部用户事件步骤，
    // 行情/衍生流灌入通道不影响判据（满即弃）。存量最后批留作步骤 28 的
    // funding 交叉源（窗口内若有新批则被最新批覆盖）。
    let mut latest_mark_price: Option<serde_json::Value> = None;
    let mut mark_price_events: u32 = 0;
    e2e_step!(report, "推流标记价", {
        runtime.block_on(async {
            // Binance 对同一连接允许多次 SUBSCRIBE 追加流
            session
                .market_data()
                .subscribe(ExchangeSymbol::new(SYMBOL), "1m")
                .await
                .map_err(|e| format!("{SYMBOL} 市场流订阅失败: {e}"))?;
            let mut drained: u32 = 0;
            while let Ok(ev) = event_rx.try_recv() {
                drained += 1;
                if let ExchangeEvent::MarkPrice { payload, .. } = ev {
                    latest_mark_price = Some(payload);
                }
            }
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            loop {
                let wait = deadline.saturating_duration_since(tokio::time::Instant::now());
                if wait.is_zero() {
                    break;
                }
                // recv 带 deadline 剩余时长做超时：窗口满即停，不额外等一拍
                match tokio::time::timeout(wait, event_rx.recv()).await {
                    Ok(Some(ExchangeEvent::MarkPrice { payload, .. })) => {
                        mark_price_events += 1;
                        latest_mark_price = Some(payload);
                    }
                    Ok(Some(_)) => { /* 其他事件（对账/账户域残帧）不参与判据 */ }
                    Ok(None) | Err(_) => break,
                }
            }
            println!(
                "[e2e]   抽干存量 {drained} 条后，10s 窗口新增 {mark_price_events} 批 MarkPrice"
            );
            if mark_price_events == 0 || latest_mark_price.is_none() {
                return Err("10s 窗口内未收到新增 MarkPrice 推流事件".to_string());
            }
            Ok(())
        })
    });
    report.mark_price_events = mark_price_events;

    // ── 27) OI 轮询（M5 步骤 27a）：REST 单点拉一次，openInterest > 0 ────
    //（计划原文把 OI 与 funding 交叉列为步骤 27 的两个判据；实现拆为 27a/27b
    // 两个报告位，任一失败时分诊边界更清楚）
    let oi_step = e2e_step!(
        report,
        "OI轮询",
        runtime.block_on(async {
            let oi = session
                .derivatives()
                .open_interest(SYMBOL)
                .await
                .map_err(|e| format!("{SYMBOL} open_interest: {e}"))?;
            println!(
                "[e2e]   {SYMBOL} openInterest = {}（ts {}）",
                oi.contracts, oi.timestamp_ms
            );
            if oi.contracts == 0 {
                return Err(format!("{SYMBOL} openInterest 为 0，轮询判据失败"));
            }
            Ok(())
        })
    );
    report.oi_positive = oi_step.is_some();

    // ── 28) funding 交叉（M5 步骤 27b）：REST premiumIndex vs 推流 r/T ────
    // premiumIndex 是公开端点；public_get（内部 block_on）必须留在 async 块外
    // 拉取（同 margin_view 的 signed_get 摆位）。判据：同源实时值，nextFundingTime
    // 相等（同源整数）+ rate 绝对差 < 1e-9（推流 r 与 REST lastFundingRate 是
    // 同一实时量的两次读数，粒度 1s；若 testnet 维护节奏带进可测差值，再实证修订）。
    let premium = public_get(
        &runtime,
        &e2e_config,
        "/fapi/v1/premiumIndex",
        &format!("symbol={SYMBOL}"),
    );
    let funding_step = e2e_step!(report, "funding交叉", runtime.block_on(async {
        let payload = latest_mark_price
            .as_ref()
            .ok_or("步骤 26 未缓存 MarkPrice payload，无从交叉")?;
        let items: Vec<&serde_json::Value> = match payload {
            serde_json::Value::Array(arr) => arr.iter().collect(),
            v => vec![v],
        };
        let row = items
            .iter()
            .find(|i| i["s"] == SYMBOL)
            .ok_or_else(|| format!("推流最后批次（{} 条）无 {SYMBOL} 条目", items.len()))?;
        let ws_rate = row["r"]
            .as_str()
            .ok_or("推流条目缺 r 字段")?
            .parse::<Decimal>()
            .map_err(|e| format!("r 解析失败: {e}"))?;
        let ws_next = row["T"].as_i64().ok_or("推流条目缺 T 字段")?;
        let rest_rate = premium["lastFundingRate"]
            .as_str()
            .ok_or("premiumIndex 缺 lastFundingRate")?
            .parse::<Decimal>()
            .map_err(|e| format!("lastFundingRate 解析失败: {e}"))?;
        let rest_next = premium["nextFundingTime"]
            .as_i64()
            .ok_or("premiumIndex 缺 nextFundingTime")?;
        let rate_diff = (ws_rate - rest_rate).abs();
        println!(
            "[e2e]   funding 交叉：rate ws={ws_rate} / rest={rest_rate}（差 {rate_diff}），nextFunding ws={ws_next} / rest={rest_next}"
        );
        if ws_next != rest_next {
            return Err(format!(
                "nextFundingTime 不一致：推流 {ws_next} vs REST {rest_next}"
            ));
        }
        if rate_diff >= Decimal::new(1, 9) {
            return Err(format!(
                "资金费率差 ≥1e-9：推流 {ws_rate} vs REST {rest_rate}（差 {rate_diff}）"
            ));
        }
        Ok(())
    }));
    report.funding_record = funding_step.is_some();

    // ── 24) 收尾：清残留 + 断连（无论前面成败都执行，保证不留仓位/挂单） ────
    e2e_step!(report, "收尾清理", {
        cancel_stale_open_orders(&runtime, &e2e_config);
        if position_amount(&runtime, &e2e_config) != Decimal::ZERO {
            flatten_position(&runtime, &e2e_config);
        }
        match runtime.block_on(session.disconnect()) {
            Ok(()) => {
                println!("[e2e]   残留单/仓为 0，连接已关闭");
                Ok(())
            }
            Err(err) => Err(err.to_string()),
        }
    });

    // ── 报告汇总 ────
    report.print();
    let failed = report.failed_count();
    assert_eq!(failed, 0, "E2E 有 {failed} 步失败，详见上方报告");
    println!(
        "[e2e] 交易所签名链路（含开仓/挂单/撤单/平仓/持仓/流水/用户事件流）{} 步全部通过",
        report.entries.len()
    );
}

/// testnet P0 事件地基验证：完整簿取样 + on_quote + OMS 回报驱动的
/// on_order/on_fill + strategy_positions 与交易所持仓一致。
///
/// 数量固定 0.001 BTCUSDT，结束市价平仓并撤单。默认 ignored，需合约 testnet 凭证。
#[test]
#[ignore = "需要合约 testnet 网络与 BINANCE_API_KEY / BINANCE_API_SECRET"]
fn testnet_book_and_strategy_callbacks() {
    use std::sync::{Arc, Mutex};

    use axon_kernel::{
        BookSnapshot, HostCtx, InstrumentMode, OrderIntent, StrategyHost, TradeEvent,
    };
    use axon_worker::book_sampler::BookSampler;
    use axon_worker::pump::KernelPump;
    use tokio::sync::mpsc;

    let api_key = std::env::var("BINANCE_API_KEY").expect("缺少 BINANCE_API_KEY");
    let api_secret = std::env::var("BINANCE_API_SECRET").expect("缺少 BINANCE_API_SECRET");
    assert!(!api_key.is_empty() && !api_secret.is_empty());

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let config = testnet_config(api_key, api_secret);
    // 失败也必须清理：守卫在 panic 展开时撤挂单并平仓，避免遗留真实风险。
    struct Cleanup<'a> {
        runtime: &'a Runtime,
        config: &'a ExchangeConfig,
        armed: bool,
    }
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            if !self.armed {
                return;
            }
            // Drop 里不能 panic（可能正处于 panic 展开）；清理失败只打印，
            // 由调用方在正常路径上的显式断言保证"无遗留"。
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                cancel_stale_open_orders(self.runtime, self.config);
                flatten_position(self.runtime, self.config);
            }));
            if result.is_err() {
                println!("[events] 警告：失败清理未完成，请立即检查 testnet 挂单/持仓");
            }
        }
    }
    let mut cleanup = Cleanup {
        runtime: &runtime,
        config: &config,
        armed: true,
    };
    // 前置清理放在任何下单之前；本用例只允许 0.001 的开仓与等额平仓。
    cancel_stale_open_orders(&runtime, &config);
    ensure_one_way_mode(&runtime, &config);
    flatten_position(&runtime, &config);

    // fan-out：网关把 depth/trade 等行情复制给 pump，与 LiveDriver 同一条链路。
    let (fanout_tx, fanout_rx) = mpsc::channel(4096);
    let session = runtime
        .block_on(BinanceSession::new(config.clone()))
        .expect("session");
    let gateway = ExchangeGateway::new(Box::new(session))
        .expect("gateway")
        .with_market_data_fanout(fanout_tx);
    let mut gateway = Some(gateway);
    let mut connected = false;
    let mut connect_err = String::new();
    for attempt in 1..=REST_ATTEMPTS {
        match runtime.block_on(gateway.as_mut().expect("gateway").connect()) {
            Ok(()) => {
                connected = true;
                break;
            }
            Err(err) => {
                connect_err = err;
                println!("[events] 连接第 {attempt} 次失败: {connect_err}");
                retry_sleep(attempt);
            }
        }
    }
    assert!(connected, "testnet 连接失败: {connect_err}");
    let gateway_ref = gateway.as_mut().expect("gateway");
    gateway_ref
        .subscribe(&[ExchangeSymbol::new(SYMBOL)], "1m")
        .expect("订阅主行情");

    // 1) 完整簿：subscribe_book 返回 session 维护的快照+增量簿
    let book = gateway_ref
        .subscribe_book(&ExchangeSymbol::new(SYMBOL))
        .expect("subscribe_book");
    let mut sampler = BookSampler::default();
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut snapshot: Option<BookSnapshot> = None;
    while Instant::now() < deadline {
        if let Some(s) = sampler.sample("BTC/USDT", &book, Instant::now())
            && s.best_bid().is_some()
            && s.best_ask().is_some()
        {
            snapshot = Some(s);
            break;
        }
        sleep(Duration::from_millis(300));
    }
    let snapshot = snapshot.expect("30s 内未拿到非空完整盘口");
    assert!(snapshot.bids.len() <= 20 && snapshot.asks.len() <= 20);
    println!(
        "[events] 簿快照 bid={:?} ask={:?} levels={}/{} seq={:?}",
        snapshot.best_bid(),
        snapshot.best_ask(),
        snapshot.bids.len(),
        snapshot.asks.len(),
        snapshot.sequence
    );

    // 2) Kernel + LiveSink + 真实 pump。策略只计数；订单由测试线程显式提交，
    //    这样能分别验证「撤单 → on_order」与「成交 → on_fill」。
    let opening = account_balances(&runtime, &config);
    let sink = LiveSink::new(Box::new(gateway.take().expect("gateway")), opening.wallet)
        .with_accounting_mode(AccountingMode::Wallet)
        .with_instrument_mode(InstrumentMode::Swap {
            settle: SwapSettle::UsdMargin,
            contract_size: 1.0,
        });

    #[derive(Default)]
    struct Counts {
        quote: u32,
        trade: u32,
        order: u32,
        fill: u32,
        last_ctx_position: f64,
        fill_ctx_position: f64,
        books_seen: usize,
    }
    struct CountingHost {
        counts: Arc<Mutex<Counts>>,
    }
    impl StrategyHost for CountingHost {
        fn name(&self) -> &str {
            "testnet-count"
        }
        fn on_event(
            &mut self,
            _ev: &axon_kernel::BarClosedEvent<'_>,
            _ctx: &HostCtx,
        ) -> Vec<OrderIntent> {
            Vec::new()
        }
        fn on_trade(&mut self, ev: &TradeEvent<'_>, ctx: &HostCtx) -> Vec<OrderIntent> {
            let mut c = self.counts.lock().unwrap();
            c.trade += 1;
            c.last_ctx_position = ctx.position(ev.instrument_id).unwrap_or(0.0);
            Vec::new()
        }
        fn on_quote(
            &mut self,
            ev: &axon_kernel::QuoteEvent<'_>,
            ctx: &HostCtx,
        ) -> Vec<OrderIntent> {
            let mut c = self.counts.lock().unwrap();
            c.quote += 1;
            c.books_seen = ctx.books.len();
            assert!(
                ctx.book(ev.instrument_id).is_some(),
                "on_quote 时 ctx.books 必须已注入同一品种"
            );
            Vec::new()
        }
        fn on_order(
            &mut self,
            ev: &axon_kernel::OrderEventView,
            ctx: &HostCtx,
        ) -> Vec<OrderIntent> {
            let mut c = self.counts.lock().unwrap();
            c.order += 1;
            c.last_ctx_position = ctx
                .position(ev.instrument_id.as_deref().unwrap_or("BTC/USDT"))
                .unwrap_or(0.0);
            println!(
                "[events] on_order order_id={} action={:?}",
                ev.order_id, ev.action
            );
            Vec::new()
        }
        fn on_fill(&mut self, ev: &axon_kernel::FillEventView, ctx: &HostCtx) -> Vec<OrderIntent> {
            let mut c = self.counts.lock().unwrap();
            c.fill += 1;
            c.fill_ctx_position = ctx
                .position(ev.instrument_id.as_deref().unwrap_or("BTC/USDT"))
                .unwrap_or(0.0);
            println!(
                "[events] on_fill price={} qty={} ctx_position={}",
                ev.price, ev.quantity, c.fill_ctx_position
            );
            Vec::new()
        }
    }

    let counts = Arc::new(Mutex::new(Counts::default()));
    let instrument_mode = InstrumentMode::Swap {
        settle: SwapSettle::UsdMargin,
        contract_size: 1.0,
    };
    let config_kernel = KernelConfig {
        initial_cash: opening.wallet.to_f64().unwrap_or(0.0),
        instrument_mode: instrument_mode.clone(),
        ..KernelConfig::default()
    };
    let mut kernel = axon_kernel::Kernel::new(config_kernel, Box::new(sink));
    kernel.add_host(Box::new(CountingHost {
        counts: counts.clone(),
    }));
    let mut pump = KernelPump::with_instrument_mode(fanout_rx, instrument_mode);

    // 每拍：先 pump 行情入队，再注入完整簿，最后 drain 回报并 step。
    // 与 LiveDriver 相同，`poll_external` 必须每拍调用，否则队列空时回报不会被拉取。
    let drive = |kernel: &mut axon_kernel::Kernel,
                 pump: &mut KernelPump,
                 sampler: &mut BookSampler,
                 book: &Arc<tokio::sync::RwLock<axon_book::Book>>| {
        for event in pump.drain().events {
            // 测试未开 journal：行情用内存队列即可，避免在 cwd 留下恢复文件。
            kernel.enqueue_in_memory(event);
        }
        sampler.sync_to_kernel(
            kernel,
            &HashMap::from([(btc_swap().legacy_routing_id(), book.clone())]),
            Instant::now(),
            None,
        );
        kernel.poll_external().expect("poll_external");
        while kernel.step().expect("step") {}
    };

    // 3) 等真实 depth/trade 推流驱动 on_quote/on_trade（不伪造行情）。
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        drive(&mut kernel, &mut pump, &mut sampler, &book);
        let c = counts.lock().unwrap();
        if c.quote > 0 && c.trade > 0 {
            break;
        }
        drop(c);
        sleep(Duration::from_millis(250));
    }
    let (quote, trade) = {
        let c = counts.lock().unwrap();
        (c.quote, c.trade)
    };
    println!("[events] 行情回调 quote={quote} trade={trade}");
    assert!(quote > 0, "未收到真实行情 on_quote（depth 推流）");
    assert!(trade > 0, "未收到真实逐笔 on_trade");

    // 4) 远离盘口的限价买单 → REST 撤单 → WS 终态回报驱动 on_order。
    //    订单经 sink 提交，宿主回调由 kernel 统一分发。
    let mark = mark_price(&runtime, &config);
    let limit_price = limit_price_below(mark);
    {
        let sink = kernel
            .sink_mut()
            .as_any_mut()
            .downcast_mut::<LiveSink>()
            .expect("LiveSink");
        let mut core = KernelCore::new(&KernelConfig::default());
        let events = sink
            .submit(
                OrderIntent::Submit(OrderSpec {
                    instrument_id: btc_swap().legacy_routing_id(),
                    instrument: btc_swap(),
                    side: CoreSide::Buy,
                    quantity: Quantity::from_f64(SMOKE_QTY),
                    price: Some(Price::from_f64(limit_price.to_f64().expect("限价可转 f64"))),
                }),
                &mut core,
                &HostCtx::default(),
            )
            .expect("限价单应被 testnet 接受");
        assert!(events.is_empty(), "live 提交不应立即合成事件");
    };
    let oms_id = latest_order_id(
        kernel
            .sink()
            .as_any()
            .downcast_ref::<LiveSink>()
            .expect("LiveSink"),
    );
    println!(
        "[events] 限价买单已受理 client=…{} price={limit_price}",
        tail6(&oms_id.to_string())
    );
    // 撤单前确保订单已在交易所侧 NEW（避免竞态：先撤可能报未知订单）。
    let (status, _) = order_status(&runtime, &config, &oms_id);
    assert_eq!(status, "NEW", "限价单应停在 NEW（实际 {status}）");
    // 故意走 REST 撤单而不是 OrderIntent::Cancel：后者会在本地立即合成
    // Cancelled 事件，无法证明 on_order 来自交易所 WS 终态回报。
    signed_delete(
        &runtime,
        &config,
        "/fapi/v1/order",
        &format!("symbol={SYMBOL}&origClientOrderId={oms_id}"),
    );
    let deadline = Instant::now() + STREAM_TIMEOUT;
    while Instant::now() < deadline {
        drive(&mut kernel, &mut pump, &mut sampler, &book);
        if counts.lock().unwrap().order > 0 {
            break;
        }
        sleep(Duration::from_millis(250));
    }
    let cancel_status = kernel
        .sink()
        .as_any()
        .downcast_ref::<LiveSink>()
        .expect("LiveSink")
        .oms()
        .snapshot()
        .order_history
        .iter()
        .find(|record| record.order.id == oms_id)
        .map(|record| record.order.status.clone());
    assert!(
        matches!(
            cancel_status,
            Some(OmsOrderStatus::Cancelled { filled_qty }) if filled_qty == Decimal::ZERO
        ),
        "OMS 未在 {}s 内收到 WS Cancelled 回报（当前 {cancel_status:?}）",
        STREAM_TIMEOUT.as_secs()
    );
    assert!(
        counts.lock().unwrap().order > 0,
        "未收到 on_order 撤单回调（OMS 终态必须经 kernel 分发）"
    );

    // 5) 市价买单 → on_fill；等累计成交量达到 0.001（可能分多笔回报）后，
    //    再核对最终 ctx 持仓，不能要求首个 on_fill 就等于全部数量。
    {
        let sink = kernel
            .sink_mut()
            .as_any_mut()
            .downcast_mut::<LiveSink>()
            .expect("LiveSink");
        let mut core = KernelCore::new(&KernelConfig::default());
        sink.submit(
            OrderIntent::Submit(OrderSpec {
                instrument_id: btc_swap().legacy_routing_id(),
                instrument: btc_swap(),
                side: CoreSide::Buy,
                quantity: Quantity::from_f64(SMOKE_QTY),
                price: None,
            }),
            &mut core,
            &HostCtx::default(),
        )
        .expect("市价单应被 testnet 接受");
    }
    let market_id = latest_order_id(
        kernel
            .sink()
            .as_any()
            .downcast_ref::<LiveSink>()
            .expect("LiveSink"),
    );
    let expected_qty = Decimal::from_f64(SMOKE_QTY).expect("SMOKE_QTY 可转 Decimal");
    let deadline = Instant::now() + FILL_TIMEOUT;
    let mut market_filled = false;
    while Instant::now() < deadline {
        drive(&mut kernel, &mut pump, &mut sampler, &book);
        let filled = kernel
            .sink()
            .as_any()
            .downcast_ref::<LiveSink>()
            .expect("LiveSink")
            .oms()
            .snapshot()
            .order_history
            .iter()
            .find(|record| record.order.id == market_id)
            .map(|record| match &record.order.status {
                OmsOrderStatus::Filled { filled_qty, .. } => *filled_qty,
                OmsOrderStatus::PartiallyFilled { filled_qty, .. } => *filled_qty,
                _ => Decimal::ZERO,
            })
            .unwrap_or(Decimal::ZERO);
        if filled >= expected_qty {
            market_filled = true;
            break;
        }
        sleep(Duration::from_millis(250));
    }
    assert!(market_filled, "OMS 未在 {FILL_TIMEOUT:?} 内累计成交 0.001");
    // 再驱动一拍，确保最后一条 Fill 事件已分发给 host。
    drive(&mut kernel, &mut pump, &mut sampler, &book);
    let c = counts.lock().unwrap();
    println!(
        "[events] quote={} trade={} order={} fill={} fill_ctx_position={} last_ctx_position={}",
        c.quote, c.trade, c.order, c.fill, c.fill_ctx_position, c.last_ctx_position
    );
    assert!(c.fill > 0, "未收到 on_fill 回调（市价单未成交？）");
    assert!(
        (c.fill_ctx_position - SMOKE_QTY).abs() < 1e-6,
        "最后一次 on_fill 的 ctx 持仓应为累计净仓 {}（实际 {}）",
        SMOKE_QTY,
        c.fill_ctx_position
    );
    drop(c);

    // 6) OMS 持仓覆盖与交易所一致；随后平仓并确认无遗留挂单。
    let local = kernel
        .sink()
        .strategy_positions()
        .and_then(|positions| positions.get(&btc_swap().legacy_routing_id()).copied())
        .unwrap_or(0.0);
    let venue = position_amount(&runtime, &config).to_f64().unwrap_or(0.0);
    println!("[events] strategy_positions BTC={local} / venue positionAmt={venue}");
    assert!((local - venue).abs() < 1e-6, "OMS 与交易所持仓不一致");

    flatten_position(&runtime, &config);
    let after = position_amount(&runtime, &config);
    assert_eq!(after, Decimal::ZERO, "收尾后仍有持仓: {after}");
    assert!(open_orders(&runtime, &config).is_empty(), "收尾后仍有挂单");
    // 正常收尾已完成；关掉守卫，避免 Drop 再发一次无意义的 REST 请求。
    cleanup.armed = false;
    println!(
        "[events] 清理完成，已平仓且无挂单（market client=…{}）",
        tail6(&market_id.to_string())
    );
}
