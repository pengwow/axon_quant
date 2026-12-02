//! 执行域：下单（LOT_SIZE 量化防线）/ 撤单 / 成交明细 / 挂单与历史。
//!
//! 旧冻结壳 `adapters/binance.rs` L1647-1746（send_order/cancel_order）、
//! L2050-2171（userTrades/openOrders/allOrders/原生撤单）与辅助
//! `lot_step_for`/`quantize_to_step`/`parse_lot_steps`/`order_to_binance_params`/`order_path`
//! 归位（Task 0.9 搬运表）。方法体逐行沿用，仅 `&mut self` → `&self`
//! （BinanceSession 是共享对象，内部可变性由自带锁字段承担）。

use std::collections::HashMap;

use rust_decimal::Decimal;

use crate::error::ExchangeError;
use crate::session::binance::{
    BinanceSession, binance_rest_symbol, decimal_field, normalized_futures_trade_id,
    require_futures,
};
use crate::types::{ExchangeOrder, Order, OrderId, Side, Symbol, UserTrade};

impl BinanceSession {
    /// 发送订单（trait 方法体自冻结壳归位，语义不变，仅不再持 &mut self）
    pub(crate) async fn send_order(&self, order: Order) -> Result<OrderId, ExchangeError> {
        if !*self.connected.lock().await {
            return Err(ExchangeError::ConnectionFailed("not connected".into()));
        }

        // 记录 client_order_id -> symbol，供后续撤单使用
        self.order_symbols
            .lock()
            .await
            .insert(order.client_order_id.to_string(), order.symbol.to_string());

        // 数量按 LOT_SIZE stepSize floor 量化：策略权益换算的 f64 长尾数量
        // （如 0.00489318...）未量化会被交易所 -1111 拒绝。拉不到 stepSize
        //（exchangeInfo 抖动等）时本地拒绝而不裸发：12.3 恢复演练实测，
        // 裸发长尾数量必然 -1111 还白烧 2 次重试，拒绝后下一根 bar 的 tick
        // 自然重试（sink tick 单次异常只记日志继续）。ponytail: 暂不区分
        // 「网络失败」与「无此品种」，两者都拒绝，升级路径是让 lot_step_for
        // 返回结构化错误。
        // 缓存 key 与 parse_lot_steps 的 key 一致，都是连写大写（BTCUSDT），
        // 必须经 binance_rest_symbol 归一，`BTC/USDT`（BASE/QUOTE 口径）直查必 miss。
        let symbol_key = binance_rest_symbol(&order.symbol);
        let quantity = match self.lot_step_for(&symbol_key).await {
            Some(step) => quantize_to_step(order.quantity, step).ok_or_else(|| {
                ExchangeError::OrderRejected {
                    reason: format!(
                        "{symbol_key} quantity {} floor to stepSize {step} is zero (insufficient notional)",
                        order.quantity
                    ),
                }
            })?,
            None => {
                return Err(ExchangeError::OrderRejected {
                    reason: format!(
                        "{symbol_key} LOT_SIZE stepSize unavailable (exchangeInfo fetch failed or symbol unknown), \
                         original quantity {} NOT sent to venue",
                        order.quantity
                    ),
                });
            }
        };

        let params = order_to_binance_params(&order, quantity);
        let resp = self
            .rest_post(order_path(self.is_futures()), &params)
            .await?;

        let exchange_order_id = resp["orderId"]
            .as_i64()
            .ok_or_else(|| ExchangeError::ParseError("missing orderId".into()))?
            .to_string();

        tracing::info!(
            "Order sent: client_id={}, exchange_id={}, symbol={}, qty={}",
            order.client_order_id,
            exchange_order_id,
            symbol_key,
            quantity
        );

        Ok(order.client_order_id)
    }

    /// 按 client_order_id 撤单：本地 symbol 映射 → 签名 DELETE
    pub(crate) async fn cancel_order(&self, order_id: OrderId) -> Result<(), ExchangeError> {
        if !*self.connected.lock().await {
            return Err(ExchangeError::ConnectionFailed("not connected".into()));
        }

        // Binance 撤单需要 symbol + (orderId 或 clientOrderId)
        // 从本地映射查找订单对应的 symbol
        let symbol = self
            .order_symbols
            .lock()
            .await
            .get(&order_id.to_string())
            .cloned();

        // Binance 撤单需要 symbol + (orderId 或 origClientOrderId)；合约与现货
        // 都不认裸 `clientOrderId`（合约返回 -1102）。
        let params = match symbol {
            Some(sym) => format!("symbol={sym}&origClientOrderId={order_id}"),
            None => {
                tracing::warn!(
                    "cancel_order: no symbol mapping for client_order_id={order_id}, \
                     Binance API requires symbol; consider providing it via order meta"
                );
                return Err(ExchangeError::OrderNotFound(order_id.to_string()));
            }
        };
        self.rest_delete(order_path(self.is_futures()), &params)
            .await?;

        // 清理映射
        self.order_symbols
            .lock()
            .await
            .remove(&order_id.to_string());

        tracing::info!("Order cancelled: {}", order_id);
        Ok(())
    }

    /// 成交明细（/fapi/v1/userTrades；含富化字段，fill id 与 WS 同源）
    pub(crate) async fn fetch_my_trades(
        &self,
        symbol: &Symbol,
        since_ms: Option<i64>,
        limit: u32,
    ) -> Result<Vec<UserTrade>, ExchangeError> {
        // 成交是签名端点；现货 /api/v3/myTrades 字段与合约不同，当前只接合约
        if !self.is_futures() {
            return Err(ExchangeError::ApiError {
                code: -1,
                message: "fetch_my_trades 仅支持合约(USDⓈ-M)适配器".into(),
            });
        }
        let mut params = format!("symbol={}&limit={limit}", binance_rest_symbol(symbol));
        if let Some(since) = since_ms {
            params.push_str(&format!("&startTime={since}"));
        }
        let body = self.fapi_get("/fapi/v1/userTrades", &params).await?;
        let rows = body.as_array().ok_or_else(|| {
            ExchangeError::ParseError("userTrades: response is not an array".into())
        })?;
        rows.iter()
            .map(|row| {
                let symbol_str = row["symbol"].as_str().unwrap_or_default();
                let side = match row["side"].as_str().unwrap_or("") {
                    "BUY" => crate::types::Side::Buy,
                    "SELL" => crate::types::Side::Sell,
                    other => {
                        return Err(ExchangeError::ParseError(format!(
                            "userTrades: 未知 side {other:?}"
                        )));
                    }
                };
                Ok(UserTrade {
                    // 与 ORDER_TRADE_UPDATE 的 `t` 同源，两侧 id 天然一致
                    trade_id: normalized_futures_trade_id(
                        symbol_str,
                        row["id"].as_i64().unwrap_or(0),
                    ),
                    symbol: symbol_str.to_string(),
                    order_id: row["orderId"]
                        .as_i64()
                        .map(|v| v.to_string())
                        .unwrap_or_default(),
                    side,
                    price: decimal_field(row, "price"),
                    qty: decimal_field(row, "qty"),
                    quote_qty: decimal_field(row, "quoteQty"),
                    commission: decimal_field(row, "commission"),
                    commission_asset: row["commissionAsset"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                    realized_pnl: decimal_field(row, "realizedPnl"),
                    // userTrades 回报通常不带 clientOrderId / orderType（挂单方
                    // 备查锚：有就带上，没有保持空/None，消费方按缺省兜住）
                    client_order_id: row["clientOrderId"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                    position_side: row["positionSide"].as_str().map(|s| s.to_string()),
                    order_type: row["orderType"].as_str().map(|s| s.to_string()),
                    time_ms: row["time"].as_i64().unwrap_or_default(),
                })
            })
            .collect()
    }

    /// 当前挂单（/fapi/v1/openOrders）
    pub(crate) async fn get_open_orders(
        &self,
        symbol: Option<&str>,
    ) -> Result<Vec<ExchangeOrder>, ExchangeError> {
        require_futures(self.is_futures(), "get_open_orders")?;
        let params = symbol.map(|s| format!("symbol={s}")).unwrap_or_default();
        let body = self.fapi_get("/fapi/v1/openOrders", &params).await?;
        parse_binance_order_list(&body)
    }

    /// 历史订单（/fapi/v1/allOrders，limit 上限 1000）
    pub(crate) async fn fetch_order_history(
        &self,
        symbol: &str,
        limit: u32,
    ) -> Result<Vec<ExchangeOrder>, ExchangeError> {
        require_futures(self.is_futures(), "fetch_order_history")?;
        let params = format!("symbol={symbol}&limit={}", limit.min(1000));
        let body = self.fapi_get("/fapi/v1/allOrders", &params).await?;
        parse_binance_order_list(&body)
    }

    /// 按原生订单号 / 原始客户端单号撤单（消费者直连交易所场景）
    pub(crate) async fn cancel_exchange_order(
        &self,
        symbol: &str,
        order_id: Option<&str>,
        orig_client_order_id: Option<&str>,
    ) -> Result<(), ExchangeError> {
        require_futures(self.is_futures(), "cancel_exchange_order")?;
        // 币安强制要求 orderId / origClientOrderId 至少其一（否则 -1102）；
        // 缺省时本地拒绝，省一次注定失败的签名往返，把契约从 docstring 提升为运行时校验
        if order_id.is_none() && orig_client_order_id.is_none() {
            return Err(ExchangeError::ApiError {
                code: -1,
                message: "cancel_exchange_order requires orderId or origClientOrderId".into(),
            });
        }
        let mut kv: Vec<String> = vec![format!("symbol={symbol}")];
        if let Some(oid) = order_id {
            kv.push(format!("orderId={oid}"));
        }
        if let Some(cid) = orig_client_order_id {
            kv.push(format!("origClientOrderId={cid}"));
        }
        self.signed_request(
            reqwest::Method::DELETE,
            self.fapi_base_url(),
            "/fapi/v1/order",
            &kv.join("&"),
        )
        .await?;
        Ok(())
    }

    /// 查 symbol 的 LOT_SIZE stepSize；本地缓存未命中时从 exchangeInfo 拉取
    ///
    /// exchangeInfo 是公开端点（无需签名，同 connect 的 ping），一次全量返回
    /// 所有品种，解析结果全部入缓存。拉取 / 解析失败返回 None：调用方
    /// （send_order）必须本地拒绝下单，绝不把未量化数量直发交易所——
    /// 12.3 恢复演练实测该路径必然被 -1111 拒。
    pub(crate) async fn lot_step_for(&self, symbol: &str) -> Option<Decimal> {
        if let Some(step) = self.lot_steps.lock().await.get(symbol) {
            return Some(*step);
        }
        let path = if self.is_futures() {
            "/fapi/v1/exchangeInfo"
        } else {
            "/api/v3/exchangeInfo"
        };
        let url = format!("{}{path}", self.trading_base_url());
        let resp = self.client.get(&url).send().await.ok()?;
        let body: serde_json::Value = resp.json().await.ok()?;
        let steps = parse_lot_steps(&body);
        if steps.is_empty() {
            return None;
        }
        let target = steps.get(symbol).copied();
        {
            let mut cached = self.lot_steps.lock().await;
            // 合并而非覆盖：等待期可能有并发写入
            for (k, v) in steps {
                cached.entry(k).or_insert(v);
            }
        }
        target
    }
}

/// 下单 / 撤单端点：合约 `/fapi/v1/order`，现货 `/api/v3/order`
pub(crate) fn order_path(is_futures: bool) -> &'static str {
    if is_futures {
        "/fapi/v1/order"
    } else {
        "/api/v3/order"
    }
}

/// 把数量 floor 到 LOT_SIZE stepSize 的整数倍
///
/// 交易所要求下单数量既是步长倍数又 ≥ minQty（否则 -1111 / -1013）。
/// 这里只做步长 floor：数量不足一个步长（量化后为 0）或步长非法时返回
/// None，由调用方转成明确的拒绝错误而不是把垃圾参数发到交易所。
/// minQty / minNotional 不在此检查——资金约束属策略层，交易所自然会拒。
pub(crate) fn quantize_to_step(qty: Decimal, step: Decimal) -> Option<Decimal> {
    if step <= Decimal::ZERO {
        return None;
    }
    let units = (qty / step).floor();
    if units <= Decimal::ZERO {
        return None;
    }
    Some(units * step)
}

/// 从 exchangeInfo JSON 提取 symbol -> LOT_SIZE stepSize
///
/// 公开端点一次返回全部品种（现货与合约同构），所以全量解析入缓存，
/// 之后任何品种下单都无需再发请求。
pub(crate) fn parse_lot_steps(body: &serde_json::Value) -> HashMap<String, Decimal> {
    let mut steps = HashMap::new();
    if let Some(symbols) = body["symbols"].as_array() {
        for s in symbols {
            let Some(name) = s["symbol"].as_str() else {
                continue;
            };
            let step = s["filters"]
                .as_array()
                .and_then(|filters| {
                    filters
                        .iter()
                        .find(|f| f["filterType"] == "LOT_SIZE")
                        .and_then(|f| f["stepSize"].as_str())
                })
                .and_then(|v| v.parse::<Decimal>().ok());
            if let Some(step) = step {
                steps.insert(name.to_string(), step);
            }
        }
    }
    steps
}

/// 将 axon Order 转换为 Binance REST 请求参数
///
/// quantity 由调用方按 LOT_SIZE 步长量化后传入，本函数不做数值处理，
/// 保持纯函数且与交易所精度规则解耦。
pub(crate) fn order_to_binance_params(order: &Order, quantity: Decimal) -> String {
    let symbol = binance_rest_symbol(&order.symbol);
    let side = match order.side {
        crate::types::Side::Buy => "BUY",
        crate::types::Side::Sell => "SELL",
    };
    let order_type = match order.order_type {
        crate::types::OrderType::Market => "MARKET",
        crate::types::OrderType::Limit => "LIMIT",
        crate::types::OrderType::StopLoss => "STOP_LOSS",
        crate::types::OrderType::StopLimit => "STOP_LIMIT",
    };
    let tif = match order.time_in_force {
        crate::types::TimeInForce::Gtc => "GTC",
        crate::types::TimeInForce::Ioc => "IOC",
        crate::types::TimeInForce::Fok => "FOK",
    };

    let mut params = format!("symbol={symbol}&side={side}&type={order_type}&quantity={quantity}");

    // 只有限价类订单要 timeInForce：Binance 对 MARKET 携带该参数会返回
    // -1106 `Parameter 'timeInForce' sent when not required.`
    if matches!(
        order.order_type,
        crate::types::OrderType::Limit | crate::types::OrderType::StopLimit
    ) {
        params.push_str(&format!("&timeInForce={tif}"));
    }

    if let Some(price) = order.price {
        params.push_str(&format!("&price={price}"));
    }

    if let Some(client_id) = order.meta.get("client_order_id") {
        params.push_str(&format!("&newClientOrderId={client_id}"));
    } else {
        params.push_str(&format!("&newClientOrderId={}", order.client_order_id));
    }

    params
}

/// 单条 openOrders / allOrders 记录 → ExchangeOrder（字段集一致，复用同一解析）
pub(crate) fn parse_binance_order(row: &serde_json::Value) -> Result<ExchangeOrder, ExchangeError> {
    let symbol = row["symbol"].as_str().unwrap_or_default();
    if symbol.is_empty() {
        return Err(ExchangeError::ParseError("order: missing symbol".into()));
    }
    let side = match row["side"].as_str().unwrap_or("") {
        "BUY" => Side::Buy,
        "SELL" => Side::Sell,
        other => {
            return Err(ExchangeError::ParseError(format!(
                "order: unknown side {other:?}"
            )));
        }
    };
    Ok(ExchangeOrder {
        symbol: symbol.to_string(),
        order_id: row["orderId"]
            .as_i64()
            .map(|v| v.to_string())
            .unwrap_or_default(),
        client_order_id: row["clientOrderId"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        side,
        order_type: row["type"].as_str().unwrap_or_default().to_string(),
        price: decimal_field(row, "price"),
        quantity: decimal_field(row, "origQty"),
        filled_qty: decimal_field(row, "executedQty"),
        status: row["status"].as_str().unwrap_or_default().to_string(),
        position_side: row["positionSide"].as_str().map(|s| s.to_string()),
        time_ms: row["time"].as_i64().unwrap_or_default(),
    })
}

pub(crate) fn parse_binance_order_list(
    body: &serde_json::Value,
) -> Result<Vec<ExchangeOrder>, ExchangeError> {
    body.as_array()
        .ok_or_else(|| ExchangeError::ParseError("expected order array".into()))?
        .iter()
        .map(parse_binance_order)
        .collect()
}
