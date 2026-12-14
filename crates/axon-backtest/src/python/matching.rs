//! Python 端 MatchingEngine 桥接
//!
//! 让任意 Python 类(包括 ImpactedMatchingEngine / L2MatchingEngine)通过
//! PyO3 实现 MatchingEngine Rust trait,被 BacktestEngine.with_matching_engine 真注入。
//!
//! # dict 协议
//!
//! 跟 `python::types::dict_to_order` / `submit_result_to_dict` 对称:
//! - `Order → dict` 字段:`id / symbol / side / type / quantity / tif / price(限价单)`
//! - Python `submit(dict) → dict` 返回字段:`fills / is_filled / is_partially_filled / remaining_quantity`

use std::sync::{Arc, Mutex};

use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList, PyTuple};

use axon_core::dict_field;
use axon_core::market::Side;
use axon_core::order::{Order, OrderId, OrderType, TimeInForce};
use axon_core::types::{Instrument, Price, Quantity, SwapSettle};

use crate::matching::engine::MatchingEngine;
use crate::matching::types::{MatchFill, OrderBookLevel, SubmitResult};

/// Python 端撮合引擎的 Rust 桥接
///
/// 通过 `Arc<Mutex<Py<PyAny>>>` 持有 Python 对象引用,
/// `submit` 时 acquire GIL + 调 `py_engine.submit(order_to_dict(&order))`,
/// 把返回的 dict 转换成 Rust `SubmitResult`。
#[derive(Clone)]
pub struct PyMatchingEngine {
    inner: Arc<Mutex<Py<PyAny>>>,
}

impl PyMatchingEngine {
    /// 构造桥接 — 校验 Python 对象有 `submit` 方法
    pub fn new(py_engine: &Bound<'_, PyAny>) -> PyResult<Self> {
        if py_engine.getattr("submit").is_err() {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "matching engine must implement submit(Order dict) -> dict",
            ));
        }
        Ok(Self {
            inner: Arc::new(Mutex::new(py_engine.clone().unbind())),
        })
    }
}

// ─── Order → Python dict ───────────────────────────────────

/// Rust `Order` 转 Python dict(供 Python `submit` 接收)
///
/// `instrument` 字段使用 flat 形式(与 `parse_instrument` 对称):
/// - spot: `{"kind": "spot", "base": "BTC", "quote": "USDT"}`
/// - swap: `{"kind": "swap", "base": "BTC", "quote": "USDT",
///           "settle": "usd_margin" | "coin_margin", "contract_size": 1.0}`
pub fn order_to_dict<'py>(py: Python<'py>, order: &Order) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("id", order.id)?;
    d.set_item("instrument_id", &order.instrument_id)?;
    d.set_item("instrument", instrument_to_dict(py, &order.instrument)?)?;
    d.set_item("side", side_str(order.side))?;
    d.set_item("quantity", order.quantity.as_f64())?;
    d.set_item("tif", tif_str(order.time_in_force))?;
    match order.order_type {
        OrderType::Limit { price } => {
            d.set_item("type", "limit")?;
            d.set_item("price", price.as_f64())?;
        }
        OrderType::Market => {
            d.set_item("type", "market")?;
        }
        // ponytail: Stop/StopLimit/Iceberg 在回测场景用不到,转 limit/market 兜底
        OrderType::Stop { .. } | OrderType::StopLimit { .. } => {
            d.set_item("type", "market")?;
        }
        OrderType::Iceberg { .. } => {
            d.set_item("type", "limit")?;
        }
    }
    Ok(d)
}

/// `Instrument` → Python dict(flat 形式,对称于 `parse_instrument`)
pub fn instrument_to_dict<'py>(py: Python<'py>, inst: &Instrument) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    match inst {
        Instrument::Spot(s) => {
            d.set_item("kind", "spot")?;
            d.set_item("base", s.base.as_str())?;
            d.set_item("quote", s.quote.as_str())?;
        }
        Instrument::Swap(s) => {
            d.set_item("kind", "swap")?;
            d.set_item("base", s.base.as_str())?;
            d.set_item("quote", s.quote.as_str())?;
            d.set_item("settle", settle_to_str(s.settle))?;
            d.set_item("contract_size", s.contract_size)?;
        }
        Instrument::Equity(e) => {
            d.set_item("kind", "equity")?;
            d.set_item("symbol", e.symbol.as_str())?;
            d.set_item("currency", e.currency.as_str())?;
            d.set_item("lot_size", e.lot_size)?;
            d.set_item("t_plus_one", e.t_plus_one)?;
        }
        Instrument::Future(future) => {
            d.set_item("kind", "futures")?;
            d.set_item("symbol", future.symbol.as_str())?;
            d.set_item("currency", future.currency.as_str())?;
            d.set_item("multiplier", future.multiplier)?;
            d.set_item("lot_size", future.lot_size)?;
            d.set_item("price_tick", future.price_tick)?;
            d.set_item("last_trade_date", future.last_trade_date.as_str())?;
        }
    }
    Ok(d)
}

fn settle_to_str(s: SwapSettle) -> &'static str {
    match s {
        SwapSettle::UsdMargin => "usd_margin",
        SwapSettle::CoinMargin => "coin_margin",
    }
}

fn side_str(side: Side) -> &'static str {
    match side {
        Side::Buy => "buy",
        Side::Sell => "sell",
    }
}

fn tif_str(tif: TimeInForce) -> &'static str {
    match tif {
        TimeInForce::GTC => "GTC",
        TimeInForce::IOC => "IOC",
        TimeInForce::FOK => "FOK",
        TimeInForce::GFD => "GFD",
        TimeInForce::FAK => "FAK",
    }
}

// ─── Python dict → SubmitResult ──────────────────────────────

/// Python `submit` 返回的 dict 转 Rust `SubmitResult`
fn submit_result_from_dict(dict: &Bound<'_, PyDict>) -> PyResult<SubmitResult> {
    let fills_py = dict
        .get_item("fills")?
        .ok_or_else(|| pyo3::exceptions::PyKeyError::new_err("missing 'fills'"))?;
    let fills_list = fills_py.cast::<PyList>()?;

    let mut fills = Vec::with_capacity(fills_list.len());
    for fill_any in fills_list.iter() {
        let fill_dict = fill_any.cast::<PyDict>()?;
        fills.push(match_fill_from_dict(fill_dict)?);
    }

    let is_filled: bool = dict
        .get_item("is_filled")?
        .and_then(|v| v.extract::<bool>().ok())
        .unwrap_or(false);
    let is_partially_filled: bool = dict
        .get_item("is_partially_filled")?
        .and_then(|v| v.extract::<bool>().ok())
        .unwrap_or(false);
    let remaining_quantity: f64 = dict
        .get_item("remaining_quantity")?
        .and_then(|v| v.extract::<f64>().ok())
        .unwrap_or(0.0);

    Ok(SubmitResult {
        fills,
        is_filled,
        is_partially_filled,
        remaining_quantity: Quantity::from_f64(remaining_quantity),
    })
}

/// Python `MatchFill` dict 转 Rust `MatchFill`
fn match_fill_from_dict(dict: &Bound<'_, PyDict>) -> PyResult<MatchFill> {
    let fill_id: u64 = dict_field!(dict, "fill_id", u64);
    let taker_order_id: u64 = dict_field!(dict, "taker_order_id", u64);
    let maker_order_id: u64 = dict_field!(dict, "maker_order_id", u64);
    let price: f64 = dict_field!(dict, "price", f64);
    let quantity: f64 = dict_field!(dict, "quantity", f64);
    let taker_side_str: String = dict_field!(dict, "taker_side", String);
    let taker_side = parse_side(&taker_side_str)?;
    let timestamp: i64 = dict
        .get_item("timestamp")
        .ok()
        .flatten()
        .and_then(|v| v.extract::<i64>().ok())
        .unwrap_or(0);

    Ok(MatchFill {
        fill_id,
        taker_order_id,
        maker_order_id,
        price: Price::from_f64(price),
        quantity: Quantity::from_f64(quantity),
        taker_side,
        timestamp: axon_core::time::Timestamp::from_nanos(timestamp),
    })
}

/// 剩余量必须是非负有限数；NaN/负数不能参与预留计算。
fn normalize_remaining(remaining: f64) -> Option<f64> {
    (remaining.is_finite() && remaining >= 0.0).then_some(remaining)
}

/// 解析 Python 撮合器盘口，兼容既有两种返回：
/// - `{"bids": [{"price", "quantity", "order_count"}], "asks": [...]}`（L1/L2 绑定）
/// - `([(price, quantity, order_count)], [(...)])`（自定义撮合器）
fn parse_py_depth(
    depth: &Bound<'_, PyAny>,
) -> PyResult<(Vec<OrderBookLevel>, Vec<OrderBookLevel>)> {
    if let Ok(dict) = depth.cast::<PyDict>() {
        let empty = PyList::empty(depth.py()).into_any();
        let bids = dict.get_item("bids")?.unwrap_or_else(|| empty.clone());
        let asks = dict.get_item("asks")?.unwrap_or(empty);
        return Ok((parse_depth_rows(&bids)?, parse_depth_rows(&asks)?));
    }
    if let Ok(tuple) = depth.cast::<PyTuple>() {
        return Ok((
            parse_depth_rows(&tuple.get_item(0)?)?,
            parse_depth_rows(&tuple.get_item(1)?)?,
        ));
    }
    Err(pyo3::exceptions::PyTypeError::new_err(
        "depth must return dict with bids/asks or a (bids, asks) tuple",
    ))
}

fn parse_depth_rows(rows: &Bound<'_, PyAny>) -> PyResult<Vec<OrderBookLevel>> {
    if rows.is_none() {
        return Ok(Vec::new());
    }
    let iterable = rows.try_iter()?;
    let mut levels = Vec::new();
    for row in iterable {
        let row = row?;
        let (price, quantity, order_count) = if let Ok(dict) = row.cast::<PyDict>() {
            let price: f64 = dict_field!(dict, "price", f64);
            let quantity: f64 = dict_field!(dict, "quantity", f64);
            let count = dict
                .get_item("order_count")?
                .and_then(|value| value.extract::<usize>().ok())
                .unwrap_or(1);
            (price, quantity, count)
        } else {
            let tuple = row.cast::<PyTuple>()?;
            let price: f64 = tuple.get_item(0)?.extract()?;
            let quantity: f64 = tuple.get_item(1)?.extract()?;
            let count = tuple
                .get_item(2)
                .ok()
                .and_then(|value| value.extract::<usize>().ok())
                .unwrap_or(1);
            (price, quantity, count)
        };
        if !price.is_finite() || price <= 0.0 || !quantity.is_finite() || quantity < 0.0 {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "depth row has invalid price/quantity",
            ));
        }
        levels.push(OrderBookLevel::new(
            Price::from_f64(price),
            Quantity::from_f64(quantity),
            order_count,
        ));
    }
    Ok(levels)
}

fn parse_side(s: &str) -> PyResult<Side> {
    match s.to_lowercase().as_str() {
        "buy" => Ok(Side::Buy),
        "sell" => Ok(Side::Sell),
        other => Err(pyo3::exceptions::PyValueError::new_err(format!(
            "invalid side: {other}"
        ))),
    }
}

// ─── MatchingEngine trait 实现 ──────────────────────────────

impl MatchingEngine for PyMatchingEngine {
    fn submit(&mut self, order: Order) -> SubmitResult {
        // ponytail: Python 端异常降级为空结果(不阻塞整个 backtest)
        match self.try_submit(&order) {
            Ok(r) => r,
            Err(e) => {
                Python::attach(|py| e.print(py));
                SubmitResult::empty(Quantity::from_f64(0.0))
            }
        }
    }

    fn cancel(&mut self, order_id: OrderId) -> bool {
        Python::attach(|py| {
            let engine = match self.inner.lock() {
                Ok(guard) => guard,
                Err(_) => return false,
            };
            engine
                .bind(py)
                .call_method1("cancel", (order_id,))
                .and_then(|result| result.extract::<bool>())
                .unwrap_or(false)
        })
    }

    fn best_bid(&self) -> Option<Price> {
        None
    }

    fn best_ask(&self) -> Option<Price> {
        None
    }

    fn spread(&self) -> Option<Price> {
        None
    }

    fn depth(
        &self,
        _levels: usize,
    ) -> (
        Vec<crate::matching::types::OrderBookLevel>,
        Vec<crate::matching::types::OrderBookLevel>,
    ) {
        (Vec::new(), Vec::new())
    }

    fn active_order_remaining(&self, order_id: u64) -> Option<f64> {
        Python::attach(|py| {
            let engine = match self.inner.lock() {
                Ok(guard) => guard,
                Err(_) => return None,
            };
            let py_engine = engine.bind(py);
            // 优先用 order_remaining(order_id)；没有该方法时回退到
            // order_status(order_id) 的 remaining_quantity 字段。
            if let Ok(method) = py_engine.getattr("order_remaining")
                && let Ok(value) = method.call1((order_id,))
                && let Ok(remaining) = value.extract::<f64>()
            {
                return normalize_remaining(remaining);
            }
            let status = py_engine.call_method1("order_status", (order_id,)).ok()?;
            let remaining = status.get_item("remaining_quantity").ok()?;
            normalize_remaining(remaining.extract::<f64>().ok()?)
        })
    }

    fn depth_for_id(
        &self,
        instrument_id: &str,
        levels: usize,
    ) -> (
        Vec<crate::matching::types::OrderBookLevel>,
        Vec<crate::matching::types::OrderBookLevel>,
    ) {
        let result = Python::attach(|py| {
            let engine = self.inner.lock().ok()?;
            let py_engine = engine.bind(py);
            // 自定义实现可能只有全局 depth；depth_for_id 不存在/抛错时回退。
            let depth = py_engine
                .call_method1("depth_for_id", (instrument_id, levels))
                .or_else(|_| py_engine.call_method1("depth", (levels,)))
                .ok()?;
            parse_py_depth(&depth).ok()
        });
        result.unwrap_or_default()
    }

    fn active_order_count(&self) -> usize {
        Python::attach(|py| {
            let engine = match self.inner.lock() {
                Ok(g) => g,
                Err(_) => return 0,
            };
            let py_engine = engine.bind(py);
            py_engine
                .getattr("active_order_count")
                .and_then(|m| m.call0())
                .and_then(|r| r.extract::<usize>())
                .unwrap_or(0)
        })
    }

    fn clear_book(&mut self) {
        let _ = Python::attach(|py| {
            let engine = match self.inner.lock() {
                Ok(g) => g,
                Err(_) => return Ok(()),
            };
            let py_engine = engine.bind(py);
            py_engine.call_method0("clear_book").map(|_| ())
        });
    }

    /// 虚拟流动性种子(透传到 Python 端 `seed_liquidity` 方法)
    ///
    /// 行为约定:
    /// - Python 对象有 `seed_liquidity` 方法:调之,返回 Python 端的 `next_id` 计数器
    /// - Python 对象无该方法:no-op,直接返回 `next_id`(不消费 ID)
    ///
    /// 典型实现:Python `ImpactedMatchingEngine` 继承 `L1MatchingEngine`,自动
    /// 拥有 `seed_liquidity` 方法(通过 `L1MatchingEngine` Python 绑定暴露)。
    /// 用户自定义撮合类如未实现该方法,BacktestEngine 跳过 seed,等价于
    /// `L1MatchingEngine` 路径(无对手盘)。
    fn seed_liquidity(
        &mut self,
        mid_price: f64,
        half_spread: f64,
        depth_levels: usize,
        size_per_level: f64,
        instrument: Instrument,
        next_id: u64,
    ) -> u64 {
        // 将 Instrument 序列化成 "kind|base|quote|settle|contract_size" 短字符串
        // 透传给 Python 端(Rust 持有 `Instrument` 所有权,跨 FFI 边界只能
        // 走 `&str` / `String` 路径)。
        let inst_str = instrument_to_query_string(&instrument);
        Python::attach(|py| {
            let engine = match self.inner.lock() {
                Ok(g) => g,
                Err(_) => return next_id,
            };
            let py_engine = engine.bind(py);
            // ponytail:Python 端缺 seed_liquidity 方法时降级为 no-op,
            // 不抛错(用户可能用 L2/L3 等无种子语义的撮合引擎)。
            let method = match py_engine.getattr("seed_liquidity") {
                Ok(m) => m,
                Err(_) => return next_id,
            };
            match method.call1((
                mid_price,
                half_spread,
                depth_levels,
                size_per_level,
                inst_str,
                next_id,
            )) {
                Ok(v) => v.extract::<u64>().unwrap_or(next_id),
                Err(e) => {
                    e.print(py);
                    next_id
                }
            }
        })
    }
}

/// 把 `Instrument` 序列化成 "kind|base|quote|settle|contract_size" 短字符串
/// (用 `|` 分隔避免与 base/quote 中可能存在的 `-` 冲突),供 Python 端解析。
fn instrument_to_query_string(inst: &Instrument) -> String {
    match inst {
        Instrument::Spot(s) => format!("spot|{}|{}", s.base.as_str(), s.quote.as_str()),
        Instrument::Swap(s) => format!(
            "swap|{}|{}|{}|{}",
            s.base.as_str(),
            s.quote.as_str(),
            settle_to_str(s.settle),
            s.contract_size
        ),
        Instrument::Equity(e) => format!(
            "equity|{}|{}|{}|{}",
            e.symbol.as_str(),
            e.currency.as_str(),
            e.lot_size,
            e.t_plus_one
        ),
        Instrument::Future(future) => format!(
            "futures|{}|{}|{}|{}|{}|{}",
            future.symbol.as_str(),
            future.currency.as_str(),
            future.multiplier,
            future.lot_size,
            future.price_tick,
            future.last_trade_date
        ),
    }
}

impl PyMatchingEngine {
    /// 实际 submit 逻辑(返回 Result 供调用方处理 Python 异常)
    fn try_submit(&self, order: &Order) -> PyResult<SubmitResult> {
        Python::attach(|py| {
            let engine = self
                .inner
                .lock()
                .map_err(|_| pyo3::exceptions::PyRuntimeError::new_err("mutex poisoned"))?;
            let py_engine = engine.bind(py);
            let order_dict = order_to_dict(py, order)?;
            let result_any = py_engine.call_method1("submit", (order_dict,))?;
            let result_dict = result_any.cast::<PyDict>()?;
            submit_result_from_dict(result_dict)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_depth_accepts_dict_and_tuple_contracts() {
        Python::attach(|py| {
            let dict = PyDict::new(py);
            let asks = PyList::new(py, [PyDict::new(py)]).unwrap();
            asks.get_item(0).unwrap().set_item("price", 10.5).unwrap();
            asks.get_item(0)
                .unwrap()
                .set_item("quantity", 200.0)
                .unwrap();
            asks.get_item(0)
                .unwrap()
                .set_item("order_count", 2usize)
                .unwrap();
            dict.set_item("bids", PyList::empty(py)).unwrap();
            dict.set_item("asks", asks).unwrap();
            let (bids, parsed_asks) = parse_py_depth(dict.as_any()).unwrap();
            assert!(bids.is_empty());
            assert_eq!(parsed_asks.len(), 1);
            assert_eq!(parsed_asks[0].price.as_f64(), 10.5);
            assert_eq!(parsed_asks[0].order_count, 2);

            let tuple = PyTuple::new(
                py,
                [
                    PyList::empty(py).into_any(),
                    PyList::new(py, [(11.0, 300.0, 3usize)]).unwrap().into_any(),
                ],
            )
            .unwrap();
            let (_, parsed_asks) = parse_py_depth(tuple.as_any()).unwrap();
            assert_eq!(parsed_asks[0].quantity.as_f64(), 300.0);
            assert_eq!(parsed_asks[0].order_count, 3);
        });
    }

    #[test]
    fn order_to_dict_contains_required_fields() {
        Python::attach(|py| {
            let order = Order::spot(
                42,
                "BTC",
                "USDT",
                Side::Buy,
                OrderType::Limit {
                    price: Price::from_f64(100.0),
                },
                Quantity::from_f64(0.001),
                TimeInForce::GTC,
            );
            let d = order_to_dict(py, &order).unwrap();
            assert_eq!(
                d.get_item("id").unwrap().unwrap().extract::<u64>().unwrap(),
                42
            );
            // instrument 是 dict 形式:{kind, base, quote}
            let inst = d.get_item("instrument").unwrap().unwrap();
            // pyo3 0.28: PyAnyMethods::get_item 直接返回 PyResult<Bound<PyAny>>（缺 key 抛 KeyError），无 Option 层
            assert_eq!(
                inst.get_item("kind").unwrap().extract::<String>().unwrap(),
                "spot"
            );
            assert_eq!(
                inst.get_item("base").unwrap().extract::<String>().unwrap(),
                "BTC"
            );
            assert_eq!(
                inst.get_item("quote").unwrap().extract::<String>().unwrap(),
                "USDT"
            );
            assert_eq!(
                d.get_item("side")
                    .unwrap()
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                "buy"
            );
            assert_eq!(
                d.get_item("type")
                    .unwrap()
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                "limit"
            );
            assert_eq!(
                d.get_item("price")
                    .unwrap()
                    .unwrap()
                    .extract::<f64>()
                    .unwrap(),
                100.0
            );
        });
    }
}
