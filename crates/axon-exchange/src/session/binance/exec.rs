//! 执行域：下单（LOT_SIZE 量化防线）/ 撤单 / 成交明细 / 挂单与历史。
//!
//! 旧冻结壳 `adapters/binance.rs` L1647-1746（send_order/cancel_order）、
//! L2050-2171（userTrades/openOrders/allOrders/原生撤单）与辅助
//! `lot_step_for`/`quantize_to_step`/`parse_lot_steps`/`order_to_binance_params`/`order_path`
//! 归位（Task 0.9 搬运表）。方法体逐行沿用，仅 `&mut self` → `&self`
//! （BinanceSession 是共享对象，内部可变性由自带锁字段承担）。

use std::collections::{BTreeMap, HashMap};

use rust_decimal::Decimal;

use crate::ability::types::{AmendOrder, CancelReport, OrderRef, WorkingType};
use crate::error::ExchangeError;
use crate::session::binance::{
    BinanceSession, binance_rest_symbol, decimal_field, normalized_futures_trade_id,
    require_futures,
};
use crate::session::cancel_report_from;
use crate::types::{
    ExchangeOrder, Order, OrderId, OrderType, OrderUpdate, Side, Symbol, UserTrade,
};

use super::domain::exec::order_update_from;

/// 触发类订单参数（stopPrice / callbackRate / workingType）。
///
/// 源自 OrderSpec 的触发字段；`Order` 桥接形态不携带这些字段，submit 路径在
/// spec→Order 转换前摘出，随 send_order 直达到参数构造层。Binance 专属概念，
/// 不入 ability 契约面。
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct TriggerParams {
    pub(crate) stop_price: Option<Decimal>,
    pub(crate) callback_rate: Option<Decimal>,
    pub(crate) working_type: Option<WorkingType>,
}

impl TriggerParams {
    pub(crate) fn from_spec(spec: &crate::ability::types::OrderSpec) -> Self {
        Self {
            stop_price: spec.stop_price,
            callback_rate: spec.callback_rate,
            working_type: spec.working_type,
        }
    }
}

impl BinanceSession {
    /// 发送订单（trait 方法体自冻结壳归位，语义不变，仅不再持 &mut self）
    ///
    /// trigger 携带触发类订单参数（OrderSpec 触发字段摘出），MARKET/LIMIT 类
    /// 传 `TriggerParams::default()` 即可——参数构造层按 None 不下发。
    pub(crate) async fn send_order(
        &self,
        order: Order,
        trigger: TriggerParams,
    ) -> Result<OrderId, ExchangeError> {
        if !*self.connected.lock().await {
            return Err(ExchangeError::ConnectionFailed("not connected".into()));
        }

        // 记录 client_order_id -> 归一 symbol（BTCUSDT 连写口径），供撤单直拼
        // query。若存 BASE/QUOTE 原始形态，撤单的 `symbol=BTC/USDT` 必被
        // -1121 拒；这里与 amend_to_binance_params 等其余参与者同口径。
        self.order_symbols.lock().await.insert(
            order.client_order_id.to_string(),
            binance_rest_symbol(&order.symbol).to_string(),
        );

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

        let params = order_to_binance_params(&order, quantity, &trigger);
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
        // exchangeInfo 全量约 900KB（合约），抖动网络下单次下载常破全局 10s
        // 客户端超时；该端点只是元数据下载，单独放宽到 30s（下单等热路径不变）。
        // 整包超时偶发（代理链路抖动时更明显），失败再试一次；两轮都失败才返回
        // None 由调用方本地拒绝——绝不裸发未量化数量。
        let mut body: Option<serde_json::Value> = None;
        for attempt in 0..2 {
            match self
                .client
                .get(&url)
                .timeout(std::time::Duration::from_secs(30))
                .send()
                .await
            {
                Ok(resp) => match resp.json().await {
                    Ok(value) => {
                        body = Some(value);
                        break;
                    }
                    Err(err) => {
                        tracing::warn!(attempt, error = %err, "exchangeInfo 响应非法 JSON，重试")
                    }
                },
                Err(err) => {
                    tracing::warn!(attempt, error = %err, "exchangeInfo 拉取失败，重试")
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        let body = body?;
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

    /// 批量撤单：逐单回执保序返回。is_futures 两路线格式不同（交易所端点
    /// 形状必然不同）：
    ///
    /// - 期货（官方 Cancel Multiple Orders）：`DELETE /fapi/v1/batchOrders`，
    ///   query 列表参数二选一并按键型分行——client_order_id 首选入
    ///   `origClientOrderIdList=["cid",...]`（STRING 项），无双键 client 面
    ///   的单才 fallback 到 `orderIdList=[id,...]`（LONG 项）；symbol 是单值
    ///   必填参数，分片行按 (symbol, 键型) 重排，同一发只用一种列表（混两种
    ///   列表时响应项与 locate 的对应顺序交易所未承诺）。仍按
    ///   BATCH_CANCEL_MAX=10 分片多请求。
    /// - 现货：v3 无 ID 列表批撤端点，串行逐单复用既有单撤 /api/v3/order。
    ///
    /// 双键非法的单不浪费请求位：占位本地失败回执，其余单照常下发。响应
    /// 项与发送列表按顺序一一对应（batch 端点约定）；不足位（venue 返回
    /// 缩水）补占位失败回执，多余项忽略。ponytail：暂不区分「venue 缩水」
    /// 与「通讯截断」，统一按缺项失败回执，升级路径是逐项日志+重试。
    pub(crate) async fn cancel_batch_orders(
        &self,
        locates: &[OrderRef],
    ) -> Result<Vec<CancelReport>, ExchangeError> {
        if !*self.connected.lock().await {
            return Err(ExchangeError::ConnectionFailed("not connected".into()));
        }
        let mut reports = if self.is_futures() {
            self.cancel_batch_futures(locates).await?
        } else {
            self.cancel_batch_spot_serial(locates).await
        };
        // 成功回执的单出簿记（与 cancel_order 成功路径同口径），防映射泄漏
        let mut symbols = self.order_symbols.lock().await;
        for report in reports.iter_mut().filter(|r| r.ok) {
            if let Some(cid) = &report.locate.client_order_id {
                symbols.remove(&cid.to_string());
            }
        }
        Ok(reports)
    }

    /// 期货批量撤单：DELETE /fapi/v1/batchOrders 列表参数形。
    ///
    /// 分片行 key = (rest symbol, 是否 client 键)，BTreeMap 行序稳定；每行
    /// chunks(10) 独立签名请求。响应 = 逐单结果数组，与发送列表逐位 zip
    /// （成功项 = 完整订单对象，失败项 = {"code","msg"} 占位）。
    async fn cancel_batch_futures(
        &self,
        locates: &[OrderRef],
    ) -> Result<Vec<CancelReport>, ExchangeError> {
        let mut reports: Vec<Option<CancelReport>> = locates.iter().map(|_| None).collect();
        // 重排：入参顺序无关，同 (symbol, 键型) 的单收敛到同一行；行内
        // (入参下标, id 串)。同 symbol 的双键单按有无 client_order_id 各占
        // 一行（即「重排进同一发或同行分片」：client 键单进同一发
        // origClientOrderIdList，venue 键单进同一发 orderIdList，超 10 各自
        // 进同行下一片）。
        let mut rows: BTreeMap<(String, bool), Vec<(usize, String)>> = BTreeMap::new();
        for (idx, locate) in locates.iter().enumerate() {
            let (client_key, id) = match (&locate.client_order_id, &locate.venue_order_id) {
                (Some(cid), _) => (true, cid.to_string()),
                (None, Some(vid)) => (false, vid.to_string()),
                (None, None) => {
                    reports[idx] = Some(idless_cancel_report(locate));
                    continue;
                }
            };
            rows.entry((binance_rest_symbol(&locate.symbol), client_key))
                .or_default()
                .push((idx, id));
        }
        for ((symbol, client_key), row) in rows {
            for group in row.chunks(BATCH_CANCEL_MAX) {
                let ids: Vec<&str> = group.iter().map(|(_, id)| id.as_str()).collect();
                // 列表值是 JSON 数组串 + 百分号编码（签名覆盖编码后 query 原文）
                let list = batch_cancel_list_param(&ids, client_key);
                let key = if client_key {
                    "origClientOrderIdList"
                } else {
                    "orderIdList"
                };
                let params = format!("symbol={symbol}&{key}={list}");
                let body = self.rest_delete(FUTURES_BATCH_CANCEL_PATH, &params).await?;
                let items = body.as_array().ok_or_else(|| {
                    ExchangeError::ParseError("batchOrders: response is not an array".into())
                })?;
                for ((idx, _), item) in group.iter().zip(items.iter()) {
                    reports[*idx] = Some(cancel_report_from_batch_item(&locates[*idx], item));
                }
            }
        }
        Ok(finish_cancel_reports(locates, reports))
    }

    /// 现货批量撤单：v3 没有 ID 列表批撤端点，串行逐单复用既有单撤
    /// /api/v3/order 的双键参数构造（client id 优先，cancel_locate_params
    /// 同一口径）。每单独立 CancelReport，任一失败（网络/交易所拒绝）不
    /// 终止后续单。ponytail：spot 无批量端点，串行降级语义等价（N 次请求
    /// 慢于 1 次 batch，但逐单成功/失败结果与批撤一致），升级路径是跟进 v3
    /// 未来若新增的批量端点。
    async fn cancel_batch_spot_serial(&self, locates: &[OrderRef]) -> Vec<CancelReport> {
        let mut reports = Vec::with_capacity(locates.len());
        for locate in locates {
            let report = match cancel_locate_params(locate) {
                Some(params) => match self.rest_delete(order_path(false), &params).await {
                    // 单撤成功响应是完整订单对象，与 batchItems 同构复用解析
                    Ok(body) => cancel_report_from_batch_item(locate, &body),
                    Err(e) => cancel_report_from(locate.clone(), &Err(e)),
                },
                None => idless_cancel_report(locate),
            };
            reports.push(report);
        }
        reports
    }

    /// 全撤（DELETE /fapi/v1/allOpenOrders）：先查 openOrders 计数再撤，
    /// 返回撤前挂单数。计数与 DELETE 之间有并发窗口（新挂单可能逃逸本次
    /// 全撤），需要强一致的清场走逐单 cancel_batch。
    pub(crate) async fn cancel_all_open_orders(&self, symbol: &str) -> Result<u32, ExchangeError> {
        if !*self.connected.lock().await {
            return Err(ExchangeError::ConnectionFailed("not connected".into()));
        }
        let symbol = binance_rest_symbol(&Symbol::new(symbol));
        // 计数走既有 openOrders 查询（内部带 require_futures，allOpenOrders
        // 同为 /fapi 域端点）；从返回的行数取撤前挂单数
        let count = self.get_open_orders(Some(&symbol)).await?.len() as u32;
        self.rest_delete("/fapi/v1/allOpenOrders", &format!("symbol={symbol}"))
            .await?;
        Ok(count)
    }

    /// 精确查单（/fapi/v1/order | /api/v3/order）：双键定位（client id 优先，
    /// 与 cancel_order 派发口径一致）。订单不存在时交易所返回 -2013，
    /// do_signed 原样上抛 code+message 原文，供调用方按「未知订单」分支处理；
    /// 状态行解析复用 parse_binance_order + order_update_from 同一映射。
    pub(crate) async fn fetch_order_detail(
        &self,
        locate: &OrderRef,
    ) -> Result<OrderUpdate, ExchangeError> {
        if !*self.connected.lock().await {
            return Err(ExchangeError::ConnectionFailed("not connected".into()));
        }
        let symbol = binance_rest_symbol(&locate.symbol);
        let params = match (&locate.venue_order_id, locate.client_order_id) {
            (_, Some(cid)) => format!("symbol={symbol}&origClientOrderId={cid}"),
            (Some(vid), None) => format!("symbol={symbol}&orderId={vid}"),
            (None, None) => {
                return Err(ExchangeError::OrderRejected {
                    reason: "fetch locate carries neither client nor venue order id".into(),
                });
            }
        };
        let row = self
            .rest_get(order_path(self.is_futures()), &params)
            .await?;
        let order = parse_binance_order(&row)?;
        Ok(order_update_from(&order))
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

/// 批量撤单单笔请求上限：batchOrders 端点一次最多受理 10 单，>10 由
/// cancel_batch_futures 分片多发（每片独立签名请求）。
pub(crate) const BATCH_CANCEL_MAX: usize = 10;

/// 期货批量撤单端点（官方 Cancel Multiple Orders）。
///
/// 注意与单撤端点不同：现货 v3 **没有** ID 列表批撤端点（学习自 USDⓈ-M
/// 官方文档；计划稿所写 POST 形状与 /api/v3/batchOrders 均非遗留语义），
/// 现货路走 cancel_batch_spot_serial 串行降级，本常量只有期货使用。
pub(crate) const FUTURES_BATCH_CANCEL_PATH: &str = "/fapi/v1/batchOrders";

/// locate → 单笔撤单参数串（client id 优先，与 cancel_order 双键派发同
/// 口径；无双键返回 None）。现货串行批撤复用单撤参数构造即从这里取串。
pub(crate) fn cancel_locate_params(locate: &OrderRef) -> Option<String> {
    let symbol = binance_rest_symbol(&locate.symbol);
    if let Some(cid) = locate.client_order_id {
        Some(format!("symbol={symbol}&origClientOrderId={cid}"))
    } else {
        locate
            .venue_order_id
            .as_ref()
            .map(|vid| format!("symbol={symbol}&orderId={vid}"))
    }
}

/// 批撤列表参数值：id 数组 → JSON 数组串 + 百分号编码（整体 percent-encoded
/// 后进 query line）。
///
/// 两类列表的项形态不同：origClientOrderIdList 项是 STRING（带引号），
/// orderIdList 项是 LONG（无引号，官方示例 `[1234567,2345678]`）——可解析
/// 为整数的 venue id 输出数字形式，解析失败退化字符串项交由交易所拒绝
/// （不本地截断，code/msg 原样回传）。
pub(crate) fn batch_cancel_list_param(ids: &[&str], quoted: bool) -> String {
    let items: Vec<serde_json::Value> = ids
        .iter()
        .map(|id| match (quoted, id.parse::<i64>()) {
            (true, _) => serde_json::Value::String((*id).to_string()),
            (false, Ok(n)) => serde_json::Value::from(n),
            // 非数字 venue id：仍发字符串项，由交易所报错并带回原文
            (false, Err(_)) => serde_json::Value::String((*id).to_string()),
        })
        .collect();
    percent_encode(&serde_json::to_string(&items).expect("array of strings/numbers serializes"))
}

/// RFC 3986 unreserved 白名单百分号编码。
///
/// 手写而非引第三方编码库：只服务本模块产出的 JSON 数组串，字符集封闭，
/// 白名单外字节统一 `%XX` 大写十六进制。ponytail：生产全局 URL 编码请改用
/// `url`/`form_urlencoded`，勿复用本函数。
pub(crate) fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => {
                out.push('%');
                out.push_str(&format!("{byte:02X}"));
            }
        }
    }
    out
}

/// 双键皆无的 locate → 本地失败回执（不占请求位，两路批撤共用同一文案）。
fn idless_cancel_report(locate: &OrderRef) -> CancelReport {
    CancelReport {
        locate: locate.clone(),
        ok: false,
        error: Some("cancel locate carries neither client nor venue order id".into()),
        status: None,
    }
}

/// 批撤收尾：无回执位（venue 缩水/通讯截断）补占位失败回执，Option 流收敛
/// 为与入参等长的保序报告。
fn finish_cancel_reports(
    locates: &[OrderRef],
    reports: Vec<Option<CancelReport>>,
) -> Vec<CancelReport> {
    reports
        .into_iter()
        .enumerate()
        .map(|(idx, r)| {
            r.unwrap_or_else(|| CancelReport {
                locate: locates[idx].clone(),
                ok: false,
                error: Some("batch cancel response missing entry for order position".into()),
                status: None,
            })
        })
        .collect()
}

/// batchOrders 逐项响应 → CancelReport：
/// 错误项按「code < 0 且带 msg」识别（Binance batch 语义：单笔受理失败内联
/// 返回错误对象而非整请求级失败），error 保留交易所 code+msg 原文；成功项
/// 撤后状态复用 parse_binance_order + order_update_from 同一映射（解析失败
/// 不反噬 ok=true，终态以事件流为准）。期货批撤的响应数组项与现货单撤的
/// 成功响应体同构，两侧共用本函数。
pub(crate) fn cancel_report_from_batch_item(
    locate: &OrderRef,
    item: &serde_json::Value,
) -> CancelReport {
    let venue_error = match (item["code"].as_i64(), item["msg"].as_str()) {
        (Some(code), Some(msg)) if code < 0 => Some((code, msg)),
        _ => None,
    };
    if let Some((code, msg)) = venue_error {
        return crate::session::cancel_report_from(
            locate.clone(),
            &Err(ExchangeError::ApiError {
                code: code as i32,
                message: msg.to_string(),
            }),
        );
    }
    let status = parse_binance_order(item)
        .ok()
        .map(|row| order_update_from(&row).status);
    CancelReport {
        locate: locate.clone(),
        ok: true,
        error: None,
        status,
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

/// OrderType → Binance wire 订单类型串（下单参数构造用）
pub(crate) fn order_type_code(t: OrderType) -> &'static str {
    match t {
        OrderType::Market => "MARKET",
        OrderType::Limit => "LIMIT",
        // 存量语义保留：StopLoss 的 wire 映射不动（触发价走 price 通道，见调用方）
        OrderType::StopLoss => "STOP_LOSS",
        OrderType::StopLimit => "STOP_LIMIT",
        OrderType::StopMarket => "STOP_MARKET",
        OrderType::TrailingStopMarket => "TRAILING_STOP_MARKET",
    }
}

/// Side → Binance wire 串（下单与改单参数构造共用）
fn side_code(s: Side) -> &'static str {
    match s {
        Side::Buy => "BUY",
        Side::Sell => "SELL",
    }
}

/// WorkingType → Binance wire 串。
///
/// 注意：请求不带 workingType 时 Binance 默认按 CONTRACT_PRICE（最新成交价）触发，
/// 这是 Binance 的行为而非通用默认——我们不替调用方注入缺省值，缺省即不下发，
/// 语义由交易所默认承接（其他交易所默认可能不同）。
fn working_type_code(w: WorkingType) -> &'static str {
    match w {
        WorkingType::MarkPrice => "MARK_PRICE",
        WorkingType::ContractPrice => "CONTRACT_PRICE",
    }
}

/// 将 axon Order 转换为 Binance REST 请求参数
///
/// quantity 由调用方按 LOT_SIZE 步长量化后传入，本函数不做数值处理，
/// 保持纯函数且与交易所精度规则解耦。trigger 的触发字段按 Some 才下发。
pub(crate) fn order_to_binance_params(
    order: &Order,
    quantity: Decimal,
    trigger: &TriggerParams,
) -> String {
    let symbol = binance_rest_symbol(&order.symbol);
    let side = side_code(order.side);
    let order_type = order_type_code(order.order_type);
    let tif = match order.time_in_force {
        crate::types::TimeInForce::Gtc => "GTC",
        crate::types::TimeInForce::Ioc => "IOC",
        crate::types::TimeInForce::Fok => "FOK",
    };

    let mut params = format!("symbol={symbol}&side={side}&type={order_type}&quantity={quantity}");

    // 只有限价类订单要 timeInForce：Binance 对 MARKET 携带该参数会返回
    // -1106 `Parameter 'timeInForce' sent when not required.`
    if matches!(order.order_type, OrderType::Limit | OrderType::StopLimit) {
        params.push_str(&format!("&timeInForce={tif}"));
    }

    if let Some(price) = order.price {
        params.push_str(&format!("&price={price}"));
    }

    // 触发类参数：STOP_MARKET 用 stopPrice，TRAILING_STOP_MARKET 用 callbackRate，
    // workingType 两者均可选。按 Some 才下发，避免对非触发类订单多发参数被 -1106 拒。
    if let Some(stop_price) = trigger.stop_price {
        params.push_str(&format!("&stopPrice={stop_price}"));
    }
    if let Some(callback_rate) = trigger.callback_rate {
        params.push_str(&format!("&callbackRate={callback_rate}"));
    }
    if let Some(working_type) = trigger.working_type {
        params.push_str(&format!("&workingType={}", working_type_code(working_type)));
    }

    if let Some(client_id) = order.meta.get("client_order_id") {
        params.push_str(&format!("&newClientOrderId={client_id}"));
    } else {
        params.push_str(&format!("&newClientOrderId={}", order.client_order_id));
    }

    params
}

/// 改单（期货 `PUT /fapi/v1/order`，官方 Modify Order）请求参数表
///
/// 官方语义是**原位修改**：目前只支持 LIMIT 单改价/改量，订单保持同一
/// orderId / clientOrderId（改后重新进撮合队列），不存在「撤旧单 + 新 cid」。
/// 因此不携带 `cancelReplace` / `newClientOrderId`（那是现货
/// `POST /api/v3/order/cancelReplace` 的参数），也不带 `type`/`timeInForce`
/// （改单端点不接受这两项，订单类型与 TIF 沿用原单）。
///
/// `quantity` 与 `price` 必须同时提供（官方要求，缺一即 -1106）——price 缺省
/// 由调用方本地拒绝，这里直接取 `amend.price` 的期望值。
pub(crate) fn amend_to_binance_params(amend: &AmendOrder, quantity: Decimal) -> String {
    let symbol = binance_rest_symbol(&amend.locate.symbol);
    let side = side_code(amend.side);
    // price 的 Some 由调用方（amend_order）本地保证；这里用空串兜底只为
    // 纯函数不引入 unwrap 恐慌，真实请求不会走到缺省分支。
    let price = amend.price.map(|p| p.to_string()).unwrap_or_default();

    let mut params = format!("symbol={symbol}&side={side}&quantity={quantity}&price={price}");

    // 定位键：client id → origClientOrderId；纯 venue id → orderId。
    // 双键派发与 cancel_order 同口径，至少其一（契约保证，缺省由调用方本地拒绝）。
    if let Some(cid) = amend.locate.client_order_id {
        params.push_str(&format!("&origClientOrderId={cid}"));
    } else if let Some(vid) = &amend.locate.venue_order_id {
        params.push_str(&format!("&orderId={vid}"));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ability::types::OrderRef;
    use crate::types::TimeInForce;
    use crate::types::{ExchangeConfig, OrderStatus, RateLimitConfig, ReconnectConfig};
    use std::str::FromStr;
    use std::time::Duration;
    use uuid::Uuid;

    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn base_order(order_type: OrderType) -> Order {
        Order {
            client_order_id: OrderId(Uuid::new_v4()),
            symbol: Symbol::new("BTC/USDT"),
            side: Side::Buy,
            order_type,
            // 触发类订单合法地不带 price；限价用例自填
            price: None,
            quantity: Decimal::from_str("0.01").unwrap(),
            time_in_force: TimeInForce::Gtc,
            meta: HashMap::new(),
        }
    }

    /// 回归守卫（0.28.0 审查 #1）：send_order 写入 order_symbols 的必须是
    /// 归一 symbol（BTCUSDT 连写口径）。若存 `BTC/USDT` 原始形态，
    /// cancel_order 以 `symbol=BTC/USDT` 直拼 query 必被交易所 -1121 拒。
    /// DELETE mock 按 `symbol=BTCUSDT` 匹配：旧实现映射未归一时撤单 404，
    /// 测试失败暴露登记口径 regression。
    #[tokio::test]
    async fn cancel_uses_normalized_symbol_written_by_send_order() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v3/exchangeInfo"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "symbols": [{
                    "symbol": "BTCUSDT",
                    "status": "TRADING",
                    "filters": [{"filterType": "LOT_SIZE", "stepSize": "0.001"}]
                }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v3/order"))
            .and(query_param("symbol", "BTCUSDT"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"orderId": 42})),
            )
            .mount(&server)
            .await;
        let cid = Uuid::new_v4();
        Mock::given(method("DELETE"))
            .and(path("/api/v3/order"))
            .and(query_param("symbol", "BTCUSDT"))
            .and(query_param("origClientOrderId", cid.to_string()))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "orderId": 42,
                "clientOrderId": cid.to_string(),
                "status": "CANCELED"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let session = connected_spot_session(&server.uri()).await;
        let order = Order {
            // client_order_id 必须显式覆盖：结构体更新语法会继承 base_order
            // 内部新生成的随机 uuid，导致 send 写入的映射键与 cancel 查询键不同
            client_order_id: OrderId(cid),
            price: Some(Decimal::from_str("50000").unwrap()),
            ..base_order(OrderType::Limit)
        };
        session
            .send_order(
                order,
                TriggerParams {
                    stop_price: None,
                    callback_rate: None,
                    working_type: None,
                },
            )
            .await
            .unwrap();
        // 撤单成功（expect(1) 校验 DELETE 确实以 BTCUSDT 发出）
        session.cancel_order(OrderId(cid)).await.unwrap();
    }

    #[test]
    fn stop_market_params_carry_stop_price_and_working_type() {
        let order = base_order(OrderType::StopMarket);
        let trigger = TriggerParams {
            stop_price: Some(Decimal::from_str("49500").unwrap()),
            callback_rate: None,
            working_type: Some(WorkingType::MarkPrice),
        };
        let params = order_to_binance_params(&order, Decimal::from_str("0.01").unwrap(), &trigger);
        assert!(params.contains("type=STOP_MARKET"), "{params}");
        assert!(params.contains("stopPrice=49500"), "{params}");
        assert!(params.contains("workingType=MARK_PRICE"), "{params}");
        // 触发市价非限价类：不带 timeInForce（-1106 防线）
        assert!(!params.contains("timeInForce"), "{params}");
        // working_type 缺省不注入参数：Binance 未传时默认 CONTRACT_PRICE，
        // 这是 Binance 行为而非通用默认，我们不替调用方补缺省
        let no_wt = order_to_binance_params(
            &order,
            Decimal::from_str("0.01").unwrap(),
            &TriggerParams {
                stop_price: trigger.stop_price,
                callback_rate: None,
                working_type: None,
            },
        );
        assert!(!no_wt.contains("workingType"), "{no_wt}");
    }

    #[test]
    fn trailing_stop_market_params_carry_callback_rate() {
        let order = base_order(OrderType::TrailingStopMarket);
        let trigger = TriggerParams {
            stop_price: None,
            callback_rate: Some(Decimal::from_str("0.5").unwrap()),
            working_type: Some(WorkingType::ContractPrice),
        };
        let params = order_to_binance_params(&order, Decimal::from_str("0.01").unwrap(), &trigger);
        assert!(params.contains("type=TRAILING_STOP_MARKET"), "{params}");
        assert!(params.contains("callbackRate=0.5"), "{params}");
        assert!(params.contains("workingType=CONTRACT_PRICE"), "{params}");
        // 未给 stopPrice 则不下发该参数
        assert!(!params.contains("stopPrice"), "{params}");
    }

    #[test]
    fn amend_maps_in_place_params_without_cancel_replace() {
        let orig_cid = OrderId::new();
        let amend = AmendOrder {
            locate: OrderRef::by_client(Symbol::new("BTC/USDT"), orig_cid),
            side: Side::Sell,
            order_type: OrderType::Limit,
            quantity: Decimal::from_str("0.02").unwrap(),
            price: Some(Decimal::from_str("51000").unwrap()),
            time_in_force: Some(TimeInForce::Gtc),
        };
        let params = amend_to_binance_params(&amend, amend.quantity);
        // 原位改单：用原 cid 定位，绝不发 cancelReplace / newClientOrderId
        assert!(
            params.contains(&format!("origClientOrderId={orig_cid}")),
            "{params}"
        );
        assert!(!params.contains("cancelReplace"), "{params}");
        assert!(!params.contains("newClientOrderId"), "{params}");
        // 官方 Modify Order 参数面：symbol/side/quantity/price（quantity 与
        // price 必须同时下发）；不接受 type/timeInForce（沿用原单）
        assert!(params.contains("symbol=BTCUSDT"), "{params}");
        assert!(params.contains("side=SELL"), "{params}");
        assert!(params.contains("quantity=0.02"), "{params}");
        assert!(params.contains("price=51000"), "{params}");
        assert!(!params.contains("type="), "{params}");
        assert!(!params.contains("timeInForce"), "{params}");
    }

    #[test]
    fn amend_by_venue_locates_via_order_id_key() {
        let amend = AmendOrder {
            locate: OrderRef::by_venue(Symbol::new("BTCUSDT"), "123456".into()),
            side: Side::Buy,
            order_type: OrderType::Limit,
            quantity: Decimal::from_str("0.02").unwrap(),
            price: Some(Decimal::from_str("51000").unwrap()),
            time_in_force: None,
        };
        let params = amend_to_binance_params(&amend, Decimal::from_str("0.02").unwrap());
        // 纯 venue id 定位走 orderId 键（origClientOrderId 不出现）
        assert!(params.contains("orderId=123456"), "{params}");
        assert!(!params.contains("origClientOrderId"), "{params}");
    }

    // ============== M2 Task 2.2：批量撤 / 全撤 / 精确查单 ==============

    /// 指向 wiremock 的期货会话配置：ws_url 带 binancefuture 触发 futures_rest
    /// 推断（config.rs URL 嗅探口径），fapi 基址即 mock server。
    fn futures_mock_config(server_uri: &str) -> ExchangeConfig {
        ExchangeConfig {
            exchange_id: crate::types::ExchangeId::Binance,
            api_key: "k".into(),
            api_secret: "s".into(),
            passphrase: None,
            testnet: true,
            rest_base_url: server_uri.to_string(),
            ws_url: "wss://stream.binancefuture.com/ws".into(),
            rate_limit: RateLimitConfig {
                requests_per_second: 1000,
                orders_per_minute: 6000,
                ws_messages_per_second: 50,
            },
            reconnect: ReconnectConfig {
                max_retries: 1,
                initial_backoff: Duration::from_millis(10),
                max_backoff: Duration::from_millis(100),
                backoff_multiplier: 2.0,
                circuit_breaker_threshold: 100,
                circuit_breaker_reset: Duration::from_secs(60),
            },
            proxy: None,
        }
    }

    async fn connected_futures_session(uri: &str) -> BinanceSession {
        let session = BinanceSession::new(futures_mock_config(uri)).await.unwrap();
        // BinanceSession::new 不做网络连接（懒连接），测试直联标志位即过
        // connected 门（三方法与单撤同门的守卫一致）
        *session.connected.lock().await = true;
        session
    }

    /// 指向 wiremock 的现货会话配置：ws_url 不带 binancefuture（spot 口径，
    /// config.rs URL 嗅探），rest_base_url 即现货 REST 基址 = mock server。
    fn spot_mock_config(server_uri: &str) -> ExchangeConfig {
        ExchangeConfig {
            ws_url: "wss://stream.binance.com/ws".into(),
            ..futures_mock_config(server_uri)
        }
    }

    async fn connected_spot_session(uri: &str) -> BinanceSession {
        let session = BinanceSession::new(spot_mock_config(uri)).await.unwrap();
        *session.connected.lock().await = true;
        session
    }

    /// 列表参数编码 snapshot：origClientOrderIdList 项 STRING 带引号、
    /// orderIdList 项 LONG 无引号（可解析整数的 venue id 输出数字形式），
    /// 非数字 venue id 退化字符串项交由交易所拒绝；白名单外字节（含 `/`）
    /// 一律 %XX 大写十六进制。
    #[test]
    fn batch_cancel_list_param_encodes_string_and_number_arrays() {
        let client = batch_cancel_list_param(&["abc123", "x/y"], true);
        assert_eq!(client, "%5B%22abc123%22%2C%22x%2Fy%22%5D");
        let venue = batch_cancel_list_param(&["77", "1234567"], false);
        assert_eq!(venue, "%5B77%2C1234567%5D");
        let fallback = batch_cancel_list_param(&["oid-x"], false);
        assert_eq!(fallback, "%5B%22oid-x%22%5D");
    }

    /// 期货形状（官方 Cancel Multiple Orders）：DELETE /fapi/v1/batchOrders，
    /// client 键单与 venue 键单重排进同一 symbol 的两行（各一发独立签名
    /// 请求）；成功项带回撤后状态；双键皆无的单本地失败回执不占请求位
    #[tokio::test]
    async fn batch_cancel_dispatches_client_and_venue_lists_per_symbol() {
        let server = MockServer::start().await;
        let cid = Uuid::new_v4();
        Mock::given(method("DELETE"))
            .and(path("/fapi/v1/batchOrders"))
            .and(query_param("symbol", "BTCUSDT"))
            .and(query_param(
                "origClientOrderIdList",
                format!(r#"["{cid}"]"#),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "symbol": "BTCUSDT",
                    "orderId": 1,
                    "clientOrderId": cid.to_string(),
                    "side": "BUY",
                    "type": "LIMIT",
                    "status": "CANCELED"
                }
            ])))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/fapi/v1/batchOrders"))
            .and(query_param("symbol", "BTCUSDT"))
            .and(query_param("orderIdList", "[77]"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "symbol": "BTCUSDT",
                    "orderId": 77,
                    "side": "SELL",
                    "type": "LIMIT",
                    "status": "CANCELED"
                }
            ])))
            .expect(1)
            .mount(&server)
            .await;

        let session = connected_futures_session(&server.uri()).await;
        let locates = vec![
            OrderRef::by_client(Symbol::new("BTC/USDT"), OrderId(cid)),
            OrderRef::by_venue(Symbol::new("BTC/USDT"), "77".into()),
            OrderRef {
                symbol: Symbol::new("BTC/USDT"),
                venue_order_id: None,
                client_order_id: None,
            },
        ];
        let reports = session.cancel_batch_orders(&locates).await.unwrap();

        assert!(reports[0].ok);
        assert!(matches!(
            reports[0].status,
            Some(OrderStatus::Cancelled { .. })
        ));
        assert!(reports[1].ok);
        // 无双键单：本地失败回执占原位置，合法单合并两发（expect 各 1 校验）
        assert!(!reports[2].ok);
        assert_eq!(
            reports[2].error.as_deref(),
            Some("cancel locate carries neither client nor venue order id")
        );
    }

    /// 分片：11 单（同 symbol 同 venue 键）→ 2 发（BATCH_CANCEL_MAX=10 上限，
    /// expect(2) 精确校验请求数）；响应与发送列表逐位 zip：第一发 10 项全部
    /// CANCELED 且 locate 保序，第二发错误项保留 -2011 code+msg 原文
    #[tokio::test]
    async fn batch_cancel_chunks_beyond_ten_order_cap() {
        let server = MockServer::start().await;
        let first_list = format!(
            "[{}]",
            (0..10).map(|i| i.to_string()).collect::<Vec<_>>().join(",")
        );
        Mock::given(method("DELETE"))
            .and(path("/fapi/v1/batchOrders"))
            .and(query_param("orderIdList", first_list))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!(
                (0..10)
                    .map(|i| serde_json::json!({
                        "symbol": "BTCUSDT",
                        "orderId": i,
                        "side": "BUY",
                        "type": "LIMIT",
                        "status": "CANCELED"
                    }))
                    .collect::<Vec<_>>()
            )))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/fapi/v1/batchOrders"))
            .and(query_param("orderIdList", "[10]"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                { "code": -2011, "msg": "Unknown order sent." }
            ])))
            .expect(1)
            .mount(&server)
            .await;

        let session = connected_futures_session(&server.uri()).await;
        let locates: Vec<OrderRef> = (0..11)
            .map(|i| OrderRef::by_venue(Symbol::new("BTC/USDT"), i.to_string()))
            .collect();
        let reports = session.cancel_batch_orders(&locates).await.unwrap();

        assert_eq!(reports.len(), 11);
        // 逐位 zip：第一发 10 项全成功且 locate 保序
        for (i, report) in reports.iter().take(10).enumerate() {
            assert!(report.ok, "report {i} should be ok: {:?}", report.error);
            assert_eq!(
                report.locate.venue_order_id.as_deref(),
                Some(i.to_string().as_str())
            );
        }
        // 第二发错误项保留交易所原文
        assert!(!reports[10].ok);
        let err = reports[10].error.as_deref().unwrap();
        assert!(err.contains("-2011"), "{err}");
        assert!(err.contains("Unknown order sent."), "{err}");
    }

    /// 现货降级：v3 无 ID 列表批撤端点 → 串行逐单 DELETE /api/v3/order，
    /// 首单被拒（-2011）不终止后续单，末单成功并带回撤后状态
    #[tokio::test]
    async fn spot_batch_cancel_falls_back_to_serial_single_cancels() {
        let server = MockServer::start().await;
        let cid = Uuid::new_v4();
        Mock::given(method("DELETE"))
            .and(path("/api/v3/order"))
            .and(query_param("symbol", "BTCUSDT"))
            .and(query_param("origClientOrderId", cid.to_string()))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "code": -2011,
                "msg": "Unknown order sent."
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/api/v3/order"))
            .and(query_param("symbol", "ETHUSDT"))
            .and(query_param("orderId", "77"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "symbol": "ETHUSDT",
                "orderId": 77,
                "side": "SELL",
                "type": "LIMIT",
                "status": "CANCELED"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let session = connected_spot_session(&server.uri()).await;
        let locates = vec![
            OrderRef::by_client(Symbol::new("BTC/USDT"), OrderId(cid)),
            OrderRef::by_venue(Symbol::new("ETH-USDT"), "77".into()),
        ];
        let reports = session.cancel_batch_orders(&locates).await.unwrap();

        // 首单失败保留交易所原文（code+msg 不被本地错误吞掉）
        assert!(!reports[0].ok);
        let err = reports[0].error.as_deref().unwrap();
        assert!(err.contains("-2011"), "{err}");
        assert!(err.contains("Unknown order sent."), "{err}");
        // 失败不终止后续：末单串行成功
        assert!(reports[1].ok);
        assert!(matches!(
            reports[1].status,
            Some(OrderStatus::Cancelled { .. })
        ));
    }

    /// 全撤：撤前挂单数（openOrders 行数）→ DELETE allOpenOrders → 返回计数
    #[tokio::test]
    async fn cancel_all_counts_open_orders_then_deletes_all() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/fapi/v1/openOrders"))
            .and(query_param("symbol", "BTCUSDT"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                { "symbol": "BTCUSDT", "orderId": 1, "side": "BUY", "status": "NEW" },
                { "symbol": "BTCUSDT", "orderId": 2, "side": "SELL", "status": "NEW" }
            ])))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/fapi/v1/allOpenOrders"))
            .and(query_param("symbol", "BTCUSDT"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 200,
                "msg": "The operation of cancel all open order is done."
            })))
            .expect(1)
            .mount(&server)
            .await;

        let session = connected_futures_session(&server.uri()).await;
        // symbol 归一：BASE/QUOTE 口径传入，query 线应是 BTCUSDT 连写
        let count = session.cancel_all_open_orders("btc/usdt").await.unwrap();
        assert_eq!(count, 2);
    }

    /// 精确查单：client id 优先派发 origClientOrderId，状态行复用既有映射
    /// （PARTIALLY_FILLED → PartiallyFilled，avg_price 留给事件流）；venue id
    /// 派发 orderId，订单不存在 -2013 原文上抛
    #[tokio::test]
    async fn fetch_order_maps_status_and_passes_venue_2013_through() {
        let server = MockServer::start().await;
        let cid = Uuid::new_v4();
        Mock::given(method("GET"))
            .and(path("/fapi/v1/order"))
            .and(query_param("symbol", "BTCUSDT"))
            .and(query_param("origClientOrderId", cid.to_string()))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "symbol": "BTCUSDT",
                "orderId": 42,
                "clientOrderId": cid.to_string(),
                "side": "BUY",
                "type": "LIMIT",
                "status": "PARTIALLY_FILLED",
                "executedQty": "0.5"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/fapi/v1/order"))
            .and(query_param("orderId", "99"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "code": -2013,
                "msg": "Order does not exist."
            })))
            .expect(1)
            .mount(&server)
            .await;

        let session = connected_futures_session(&server.uri()).await;

        let update = session
            .fetch_order_detail(&OrderRef::by_client(Symbol::new("BTC/USDT"), OrderId(cid)))
            .await
            .unwrap();
        assert_eq!(update.client_order_id, OrderId(cid));
        if let OrderStatus::PartiallyFilled {
            filled_qty,
            avg_price,
        } = update.status
        {
            assert_eq!(filled_qty, rust_decimal::Decimal::from_str("0.5").unwrap());
            // REST 行不带均价（订单流事件为准）
            assert!(
                avg_price.is_zero(),
                "REST 行不带均价，应落 0（终局均价以订单流事件为准）: {avg_price}"
            );
        } else {
            panic!("expected PartiallyFilled, got {:?}", update.status);
        }

        let missing = session
            .fetch_order_detail(&OrderRef::by_venue(Symbol::new("BTCUSDT"), "99".into()))
            .await;
        match missing {
            Err(ExchangeError::ApiError { code, message }) => {
                assert_eq!(code, -2013);
                assert_eq!(message, "Order does not exist.");
            }
            other => panic!("expected ApiError(-2013), got {other:?}"),
        }
    }
}
