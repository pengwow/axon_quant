//! Python 端 `BinanceSession` —— 委托 session 装配层四域能力（`session::BinanceSession`）。

//! ## 与旧 `PyBinanceAdapter` 的关系
//!
//! - **py 面 100% 保留**：方法名 / 参数 / 返回形态与旧 `PyBinanceAdapter`
//!   完全一致（QuantCell 调用方零改动）；旧名 `BinanceAdapter` 在
//!   `python/mod.rs` 注册为本类的兼容 alias。
//! - **方法体全部改走 session 四域 trait**（plan Task 0.7）：行情走
//!   `market_data()`、下单/撤单走 `execution()`、账户走 `account()`、
//!   派生数据走 `derivatives()`；不再直连冻结层品牌 API。
//! - **同步包装**：tokio current-thread Runtime + `py.detach`（同旧实现）。
//! - **能力缺口会话内联**：`get_income`（资金流水）/ `get_depth`（盘口缓存读）
//!   在四域契约中尚无对应能力，直接调 `BinanceSession` 的会话方法
//!   `get_income` / `sync_read_depth`（行为与旧 py 面 1:1）；
//!   M2/M3 能力置位后归位四域。
//! - **输出面收窄**：`get_open_orders` / `fetch_order_history` 走四域
//!   `OrderUpdate`（无 symbol/side/order_type/price 等订单行字段），py dict
//!   只输出可得字段；依赖全行字段的调用方本期留在旧链路。
//!
//! 下单 dict 协议：`{symbol, side, type, quantity, tif, price?, client_order_id?, meta?}`
//! → `OrderSpec` 同名字段搬运（`meta` 不入 spec 由会话自管；旧 py 面的
//! `exchange` 参数已随中立化删除——会话身份即交易所；`reduce_only`/`post_only`
//! 旧面本就不读，保持忽略）。

use std::str::FromStr;
use std::sync::Arc;

use pyo3::PyRefMut;
use pyo3::exceptions::{PyKeyError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyAny, PyDict, PyList};
use rust_decimal::Decimal;
use tokio::runtime::Runtime;
use tokio::sync::mpsc::Receiver;
use uuid::Uuid;

use axon_core::{dict_field, parse_py_enum};

use super::config::PyExchangeConfig;
use super::error::to_py_err;
use super::ms_to_rfc3339;
use crate::ability::ExchangeSession;
use crate::ability::types::WorkingType as RustWorkingType;
use crate::ability::types::{ExchangeEvent, OrderRef, OrderSpec};
use crate::session::binance::BinanceSession;
use crate::types::{
    AccountBalance, AccountInfo, Kline, MarginType as RustMarginType, OrderId as RustOrderId,
    OrderStatus as RustOrderStatus, OrderType as RustOrderType, OrderUpdate, Position,
    Side as RpcSide, Symbol as RustSymbol, Ticker, TimeInForce as RpcTif, UserTrade,
};

parse_py_enum!(parse_side, RpcSide, [Buy => "buy", Sell => "sell"]);
parse_py_enum!(parse_tif, RpcTif, [Gtc => "GTC", Ioc => "IOC", Fok => "FOK"]);
parse_py_enum!(
    parse_margin_type,
    RustMarginType,
    [Isolated => "isolated", Cross => "cross"]
);

// ═══════════════════════════════════════════════════════════════════════════
// 主类: PyBinanceSession
// ═══════════════════════════════════════════════════════════════════════════

/// Python 端 `BinanceSession` —— Binance 会话门面（四域能力委托）。
///
/// 内部持有 `BinanceSession`（session 装配层，持冻结层 adapter + 事件通道）
/// 与一个 current-thread tokio Runtime，所有 async 方法走 `rt.block_on`
/// 同步包装。
///
/// **生命周期**：`BinanceSession(config)` 构造（无网络副作用）；`connect()`
/// 启动 REST ping + WebSocket 监督任务；`disconnect()` 优雅关闭。
#[pyclass(name = "BinanceSession", skip_from_py_object)]
pub struct PyBinanceSession {
    /// Rust 端 `BinanceSession`（四域拼装面）
    session: BinanceSession,
    /// 统一事件流接收端：`take_event_rx_json` 首次调用从 session 单次配发取得
    event_rx: Option<Receiver<ExchangeEvent>>,
    /// Tokio current-thread 运行时（`block_on` 包装 async API）
    rt: Arc<Runtime>,
}

#[pymethods]
impl PyBinanceSession {
    /// 构造一个未连接的 `BinanceSession`。
    ///
    /// 构造后**必须**调用 `connect()` 才会启动 WebSocket 监督任务。
    #[new]
    pub(crate) fn new(config: PyExchangeConfig) -> PyResult<Self> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(format!("tokio: {e}")))?;
        let session = rt
            .block_on(BinanceSession::new(config.inner))
            .map_err(to_py_err)?;
        Ok(Self {
            session,
            event_rx: None,
            rt: Arc::new(rt),
        })
    }

    /// 返回交易所 ID(`"Binance"`)。
    #[getter]
    fn exchange_id(&self) -> String {
        "Binance".to_string()
    }

    /// 连接:ping REST + 启动 WebSocket 监督任务。
    ///
    /// **错误**:返回 `ExchangeError`(`ConnectionFailed` / `ApiError` / `Network`)。
    fn connect(mut slf: PyRefMut<'_, Self>, py: Python<'_>) -> PyResult<()> {
        // 并发语义：block_on 同步等待交易所 REST/WS IO，段内不触碰 Python 对象，
        // detach 释放 GIL 让 IO 真并行；PyRefMut 的借用标记由 slf 保持
        let Self { session, rt, .. } = &mut *slf;
        py.detach(|| rt.block_on(session.connect()).map_err(to_py_err))
    }

    /// 断开连接:关闭 WebSocket 监督任务。
    fn disconnect(mut slf: PyRefMut<'_, Self>, py: Python<'_>) -> PyResult<()> {
        // 同 connect：block_on 同步交易所 IO，detach 释放 GIL
        let Self { session, rt, .. } = &mut *slf;
        py.detach(|| rt.block_on(session.disconnect()).map_err(to_py_err))
    }

    /// 订阅行情:WebSocket 订阅多品种 kline/ticker 流。
    ///
    /// Args:
    /// - `symbols`: 交易对列表(如 `["BTCUSDT", "ETHUSDT"]`)
    ///
    /// **注意**:订阅需要在 `connect()` 之后调用;kline interval 为
    /// 会话构建期固定值(默认 1m),域接口的 interval 形参只作契约占位。
    fn subscribe(
        mut slf: PyRefMut<'_, Self>,
        py: Python<'_>,
        symbols: Vec<String>,
    ) -> PyResult<()> {
        let rust_symbols: Vec<RustSymbol> = symbols.into_iter().map(RustSymbol::new).collect();
        let Self { session, rt, .. } = &mut *slf;
        py.detach(|| {
            rt.block_on(async {
                // 域接口逐品种订阅（冻结层幂等去重）；"1m" 为占位，实际 interval 构建期固定
                for sym in &rust_symbols {
                    session.market_data().subscribe(sym.clone(), "1m").await?;
                }
                Ok(())
            })
            .map_err(to_py_err)
        })
    }

    /// 下单:接受 dict,返回 `order_id` (UUID 字符串)。
    ///
    /// dict 必填字段:
    /// - `symbol` (str): 交易对(如 `"BTCUSDT"`)
    /// - `side` (str): `"buy"` / `"sell"`
    /// - `type` (str): `"market"` / `"limit"` / `"stop_loss"` / `"stop_limit"`
    /// - `quantity` (str/Decimal): 下单数量
    /// - `tif` (str): `"GTC"` / `"IOC"` / `"FOK"`
    ///
    /// dict 可选字段:
    /// - `price` (str/Decimal,Optional): 限价单必填
    /// - `client_order_id` (str,Optional): 客户端订单 ID(UUID 字符串);
    ///   缺省时自动生成
    /// - `meta` (dict,Optional): 保留旧面类型校验；内容不入 spec（冻结层自管）
    ///
    /// **错误**:`ConnectionFailed` (未连接) / `OrderRejected` /
    /// `InsufficientBalance` / `ApiError` / `ParseError`。
    fn place_order<'py>(
        mut slf: PyRefMut<'py, Self>,
        py: Python<'py>,
        order_dict: &Bound<'py, PyDict>,
    ) -> PyResult<String> {
        // 解析段：dict → OrderSpec 触碰 Python dict，持 GIL 留在闭包外
        let spec = dict_to_order_spec(order_dict)?;
        // 纯 Rust 段：block_on REST 下单，detach 释放 GIL；返回构造持 GIL
        let Self { session, rt, .. } = &mut *slf;
        let exec = session.execution();
        let ack = py.detach(|| rt.block_on(exec.submit_order(spec)).map_err(to_py_err))?;
        Ok(ack.client_order_id.to_string())
    }

    /// 取消订单。
    ///
    /// Args:
    /// - `order_id` (str): 订单 ID(UUID 字符串,即我方 client_order_id)
    fn cancel_order(mut slf: PyRefMut<'_, Self>, py: Python<'_>, order_id: &str) -> PyResult<()> {
        // 域路径按 client id 撤单（冻结层内部映射 venueId），symbol 形参不参与派发
        let oid = parse_order_id(order_id)?;
        let Self { session, rt, .. } = &mut *slf;
        let exec = session.execution();
        py.detach(|| {
            rt.block_on(exec.cancel_order(OrderRef::by_client(RustSymbol::new(""), oid)))
                .map_err(to_py_err)
        })?;
        Ok(())
    }

    /// 查询余额:返回 `dict[currency, dict]`。
    ///
    /// dict 值字段:
    /// - `currency` (str): 币种
    /// - `available` (str,Decimal): 可用余额
    /// - `locked` (str,Decimal): 冻结余额
    fn get_balance<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        // 纯 Rust 段：block_on REST 查询，detach 释放 GIL；dict 构造持 GIL
        let balances = py.detach(|| {
            self.rt
                .block_on(self.session.account().balances())
                .map_err(to_py_err)
        })?;
        let d = PyDict::new(py);
        for (currency, bal) in &balances {
            d.set_item(currency, balance_to_dict(py, bal)?)?;
        }
        Ok(d)
    }

    /// 查询持仓:返回 `list[dict]`(含 leverage/mark_price 等富化字段)。
    fn get_positions<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        let positions = py.detach(|| {
            self.rt
                .block_on(self.session.account().positions())
                .map_err(to_py_err)
        })?;
        let list = PyList::empty(py);
        for p in &positions {
            list.append(position_to_dict(py, p)?)?;
        }
        Ok(list)
    }

    /// 同步读深度缓存(WebSocket 收到 Depth 时更新)。
    ///
    /// `None` 表示该 symbol 还没有深度数据。
    fn get_depth<'py>(
        &self,
        py: Python<'py>,
        symbol: &str,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        // 与 0.7 前旧 py 面等价：session 的 depth 缓存是 std Mutex，同步读
        // 不能进 tokio runtime，py.detach 段直接读。
        let rust_symbol = RustSymbol::new(symbol);
        let snap = py.detach(|| self.session.sync_read_depth(&rust_symbol));
        match snap {
            Some(s) => Ok(Some(depth_snapshot_to_dict(py, &s)?)),
            None => Ok(None),
        }
    }

    /// 同步读 Ticker 快照(会话内最后一次成交/盘口快照)。
    /// `None` 表示该 symbol 还没有 ticker 数据。
    fn get_ticker<'py>(
        &self,
        py: Python<'py>,
        symbol: &str,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        let rust_symbol = RustSymbol::new(symbol);
        // ticker_snapshot 是同步缓存读（内部 try_lock），无需 block_on
        match self.session.market_data().ticker_snapshot(&rust_symbol) {
            Some(t) => Ok(Some(ticker_to_dict(py, &t)?)),
            None => Ok(None),
        }
    }

    // === 合约 / 杠杆 ===

    /// 设置杠杆倍数。
    fn set_leverage(&self, py: Python<'_>, symbol: &str, leverage: u8) -> PyResult<()> {
        let sym = symbol.to_string();
        py.detach(|| {
            self.rt
                .block_on(self.session.account().set_leverage(&sym, leverage))
                .map_err(to_py_err)
        })
    }

    /// 设置保证金模式(`"isolated"` / `"cross"`)。
    fn set_margin_type(&self, py: Python<'_>, symbol: &str, margin_type: &str) -> PyResult<()> {
        let mt = parse_margin_type(margin_type)?;
        let sym = symbol.to_string();
        py.detach(|| {
            self.rt
                .block_on(self.session.account().set_margin_type(&sym, mt))
                .map_err(to_py_err)
        })
    }

    /// 获取杠杆分层。
    fn get_leverage_brackets<'py>(
        &self,
        py: Python<'py>,
        symbol: &str,
    ) -> PyResult<Bound<'py, PyList>> {
        let sym = symbol.to_string();
        let brackets = py.detach(|| {
            self.rt
                .block_on(self.session.account().leverage_brackets(Some(&sym)))
                .map_err(to_py_err)
        })?;
        let list = PyList::empty(py);
        for b in &brackets {
            let d = PyDict::new(py);
            d.set_item("bracket", b.bracket)?;
            d.set_item("min_leverage", b.min_leverage)?;
            d.set_item("max_leverage", b.max_leverage)?;
            d.set_item("max_notional", b.max_notional.to_string())?;
            d.set_item("maint_margin_ratio", b.maint_margin_ratio.to_string())?;
            list.append(d)?;
        }
        Ok(list)
    }

    /// 设置持仓模式(`true`=对冲 hedge mode,`false`=单向 net mode)。
    fn set_position_mode(&self, py: Python<'_>, hedge_mode: bool) -> PyResult<()> {
        py.detach(|| {
            self.rt
                .block_on(self.session.account().set_position_mode(hedge_mode))
                .map_err(to_py_err)
        })
    }

    /// 获取资金费率(SWAP 合约)。
    fn get_funding_rate<'py>(&self, py: Python<'py>, symbol: &str) -> PyResult<Bound<'py, PyDict>> {
        let sym = symbol.to_string();
        let rate = py.detach(|| {
            self.rt
                .block_on(self.session.derivatives().funding_rate(&sym))
                .map_err(to_py_err)
        })?;
        let d = PyDict::new(py);
        d.set_item("symbol", &rate.symbol)?;
        d.set_item("rate", rate.rate.to_string())?;
        d.set_item("next_funding_ms", rate.next_funding_ms)?;
        d.set_item("mark_price", rate.mark_price.to_string())?;
        d.set_item("index_price", rate.index_price.to_string())?;
        Ok(d)
    }

    /// 获取完整账户信息(余额 + 盈亏 + 保证金 + 持仓模式)。
    fn get_account_info<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let view = py.detach(|| {
            self.rt
                .block_on(self.session.account().account_view())
                .map_err(to_py_err)
        })?;
        account_info_to_dict(py, &view.info)
    }

    /// 账户富集视图(M4 三源合一)：全账户面 + 逐品种保证金占用明细。
    fn get_account_view<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let view = py.detach(|| {
            self.rt
                .block_on(self.session.account().account_view())
                .map_err(to_py_err)
        })?;
        let d = account_info_to_dict(py, &view.info)?;
        let rows = PyList::empty(py);
        for m in &view.symbol_margins {
            let row = PyDict::new(py);
            row.set_item("symbol", m.symbol.0.as_str())?;
            row.set_item("notional", m.notional.to_string())?;
            row.set_item("initial_margin", m.initial_margin.map(|v| v.to_string()))?;
            row.set_item("margin_ratio", m.margin_ratio.map(|v| v.to_string()))?;
            rows.append(row)?;
        }
        d.set_item("symbol_margins", rows)?;
        Ok(d)
    }

    /// 获取未平仓合约数。
    fn get_open_interest<'py>(
        &self,
        py: Python<'py>,
        symbol: &str,
    ) -> PyResult<Bound<'py, PyDict>> {
        let sym = symbol.to_string();
        let oi = py.detach(|| {
            self.rt
                .block_on(self.session.derivatives().open_interest(&sym))
                .map_err(to_py_err)
        })?;
        let d = PyDict::new(py);
        d.set_item("symbol", &oi.symbol)?;
        d.set_item("contracts", oi.contracts)?;
        d.set_item("notional", oi.notional.to_string())?;
        d.set_item("timestamp_ms", oi.timestamp_ms)?;
        Ok(d)
    }

    /// 获取多空账户比。
    fn get_long_short_ratio<'py>(
        &self,
        py: Python<'py>,
        symbol: &str,
    ) -> PyResult<Bound<'py, PyDict>> {
        let sym = symbol.to_string();
        let r = py.detach(|| {
            self.rt
                .block_on(self.session.derivatives().long_short_ratio(&sym))
                .map_err(to_py_err)
        })?;
        let d = PyDict::new(py);
        d.set_item("symbol", &r.symbol)?;
        d.set_item("long_ratio", r.long_ratio)?;
        d.set_item("short_ratio", r.short_ratio)?;
        d.set_item("long_short_ratio", r.long_short_ratio)?;
        d.set_item("timestamp_ms", r.timestamp_ms)?;
        Ok(d)
    }

    /// 获取历史 K 线，返回 list[dict]，每个 dict 含 timestamp/open/high/low/close/volume。
    fn fetch_ohlcv<'py>(
        &self,
        py: Python<'py>,
        symbol: &str,
        interval: &str,
        limit: usize,
    ) -> PyResult<Bound<'py, PyList>> {
        let sym = symbol.to_string();
        let klines = py.detach(|| {
            self.rt
                .block_on(self.session.market_data().fetch_ohlcv(
                    &sym,
                    interval,
                    limit as u32,
                    None,
                    None,
                ))
                .map_err(to_py_err)
        })?;
        let list = PyList::empty(py);
        for k in &klines {
            list.append(kline_to_dict(py, k)?)?;
        }
        Ok(list)
    }

    /// 账户成交列表（REST 独立数据源，trade_id 与 WS 回报同格式）。
    fn fetch_my_trades<'py>(
        &self,
        py: Python<'py>,
        symbol: &str,
        since_ms: Option<i64>,
        limit: Option<u32>,
    ) -> PyResult<Bound<'py, PyList>> {
        let sym = symbol.to_string();
        let trades = py.detach(|| {
            self.rt
                .block_on(self.session.execution().my_trades(
                    &sym,
                    since_ms,
                    None,
                    limit.unwrap_or(1000),
                ))
                .map_err(to_py_err)
        })?;
        let list = PyList::empty(py);
        for t in &trades {
            list.append(user_trade_to_dict(py, t)?)?;
        }
        Ok(list)
    }

    /// 未结订单列表。
    ///
    /// **输出面收窄**：四域 `OrderUpdate` 不含 symbol/side/order_type/price
    /// 等订单行字段，dict 只输出 order_id / client_order_id / status /
    /// filled_qty / avg_price / fee / trade_id / time_ms。
    fn get_open_orders<'py>(
        &self,
        py: Python<'py>,
        symbol: Option<String>,
    ) -> PyResult<Bound<'py, PyList>> {
        let sym = symbol.as_deref();
        let orders = py.detach(|| {
            self.rt
                .block_on(self.session.execution().open_orders(sym))
                .map_err(to_py_err)
        })?;
        let list = PyList::empty(py);
        for o in &orders {
            list.append(order_update_to_dict(py, o)?)?;
        }
        Ok(list)
    }

    /// 历史订单查询（含已撤/已成交全生命周期）。
    ///
    /// **输出面收窄**：同 `get_open_orders`，dict 只含 OrderUpdate 可得字段。
    fn fetch_order_history<'py>(
        &self,
        py: Python<'py>,
        symbol: &str,
        limit: Option<u32>,
    ) -> PyResult<Bound<'py, PyList>> {
        let sym = symbol.to_string();
        let orders = py.detach(|| {
            self.rt
                .block_on(self.session.execution().order_history(
                    &sym,
                    None,
                    None,
                    limit.unwrap_or(500),
                ))
                .map_err(to_py_err)
        })?;
        let list = PyList::empty(py);
        for o in &orders {
            list.append(order_update_to_dict(py, o)?)?;
        }
        Ok(list)
    }

    /// 按交易所原生 orderId 或 clientOrderId 撤单（二选一）。
    ///
    /// venue 路径透传原生串；client 路径必须是本系统派发的 UUID。
    fn cancel_exchange_order(
        &self,
        py: Python<'_>,
        symbol: &str,
        order_id: Option<String>,
        orig_client_order_id: Option<String>,
    ) -> PyResult<()> {
        let sym = RustSymbol::new(symbol);
        let locate = match (orig_client_order_id.as_deref(), order_id.as_deref()) {
            (Some(c), _) => OrderRef::by_client(sym, parse_order_id(c)?),
            (None, Some(v)) => OrderRef::by_venue(sym, v.to_string()),
            (None, None) => {
                return Err(PyValueError::new_err(
                    "cancel_exchange_order requires 'order_id' or 'orig_client_order_id'",
                ));
            }
        };
        // 同旧面：单入口撤单。四域只有 cancel_order(OrderRef) 一个撤单口，
        // client/venue 双键统一走它（冻结层内部按 locate路由）。
        let exec = self.session.execution();
        py.detach(|| {
            self.rt
                .block_on(exec.cancel_order(locate))
                .map_err(to_py_err)
        })?;
        Ok(())
    }

    /// 查询资金流水(/fapi/v1/income,合约专用),参数均可选。
    fn get_income<'py>(
        &self,
        py: Python<'py>,
        symbol: Option<String>,
        income_type: Option<String>,
        start_ms: Option<i64>,
        end_ms: Option<i64>,
        limit: Option<u32>,
    ) -> PyResult<Bound<'py, PyList>> {
        // 拆桥归位：/fapi/v1/income 归位为 account 域能力，行为与 0.7 前旧 py 面 1:1
        let sym = symbol.as_deref();
        let itype = income_type.as_deref();
        let records = py.detach(|| {
            self.rt
                .block_on(self.session.get_income(
                    sym,
                    itype,
                    start_ms,
                    end_ms,
                    limit.unwrap_or(1000),
                ))
                .map_err(to_py_err)
        })?;
        let list = PyList::empty(py);
        for r in &records {
            let d = PyDict::new(py);
            d.set_item("symbol", &r.symbol)?;
            d.set_item("income_type", &r.income_type)?;
            d.set_item("income", r.income.to_string())?;
            d.set_item("asset", &r.asset)?;
            d.set_item("time_ms", r.time_ms)?;
            d.set_item("tran_id", &r.tran_id)?;
            list.append(d)?;
        }
        Ok(list)
    }

    /// 现货伞型余额。
    fn get_spot_balance<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let balances = py.detach(|| {
            self.rt
                .block_on(self.session.account().spot_balances())
                .map_err(to_py_err)
        })?;
        let d = PyDict::new(py);
        for (currency, bal) in &balances {
            d.set_item(currency, balance_to_dict(py, bal)?)?;
        }
        Ok(d)
    }

    /// 合约保证金余额。
    fn get_futures_balance<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let balances = py.detach(|| {
            self.rt
                .block_on(self.session.account().futures_balances())
                .map_err(to_py_err)
        })?;
        let d = PyDict::new(py);
        for (currency, bal) in &balances {
            d.set_item(currency, balance_to_dict(py, bal)?)?;
        }
        Ok(d)
    }

    /// 装配期取统一事件流（js bridge 侧转 JSON lines 消费）。
    ///
    /// session 层契约：`take_event_rx` 装配期单次配发。本方法首次调用从
    /// session 取走 receiver 并缓存在门面里，之后每次调用以 `try_recv` 抽干
    /// 当前就绪事件，序列化为 `list[str]`（每项一条 JSON，`{"type": ..., ...}`）。
    /// 事件流已被其他装配方取走时返回 `None`。
    ///
    /// ponytail: M0 事件源只有账户/订单域回填，采用"调用即抽干"轮询语义
    ///（不缓存历史、不阻塞）；需要阻塞流时 M1+ 改为 py 侧 iterator。
    fn take_event_rx_json<'py>(
        mut slf: PyRefMut<'py, Self>,
        py: Python<'py>,
    ) -> PyResult<Option<Bound<'py, PyList>>> {
        let Self {
            session, event_rx, ..
        } = &mut *slf;
        if event_rx.is_none() {
            *event_rx = session.take_event_rx();
            if event_rx.is_none() {
                return Ok(None);
            }
        }
        let list = PyList::empty(py);
        if let Some(rx) = event_rx.as_mut() {
            while let Ok(ev) = rx.try_recv() {
                let line = serde_json::to_string(&ev)
                    .map_err(|e| PyValueError::new_err(format!("event serialize: {e}")))?;
                list.append(line)?;
            }
        }
        Ok(Some(list))
    }

    fn __repr__(&self) -> String {
        "BinanceSession(...)".to_string()
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 解析/输出 helper
// ═══════════════════════════════════════════════════════════════════════════

/// Python 数值(str/int/float/Decimal) → Decimal：统一走 `__str__` 再 parse
///（Python 3 的 float `__str__` 即最短最短十进制串，避免二进制误差直接进 Decimal）。
fn py_to_decimal(v: &Bound<'_, PyAny>) -> PyResult<Decimal> {
    let s: String = v.call_method0("__str__")?.extract()?;
    Decimal::from_str(&s).map_err(|e| PyValueError::new_err(format!("invalid decimal: {e}")))
}

/// 我方订单 ID（UUID 字符串）→ `OrderId`。
fn parse_order_id(s: &str) -> PyResult<RustOrderId> {
    Uuid::from_str(s)
        .map(RustOrderId)
        .map_err(|e| PyValueError::new_err(format!("invalid order id: {e}")))
}

/// 下单 dict → `OrderSpec`（字段同名搬运；`meta` 仅校验后丢弃、
/// `exchange` 由会话身份决定、`reduce_only`/`post_only` 旧面本就不读）。
/// 触发字段（stop_price / callback_rate / working_type）为可选 dict 键，
/// 缺省 None——既有构造签名不受影响（向后兼容）。
fn dict_to_order_spec(dict: &Bound<'_, PyDict>) -> PyResult<OrderSpec> {
    // 必填字段走 dict_field!（报错文案与旧面 dict 协议一致）
    let symbol: String = dict_field!(dict, "symbol", String);
    let side: String = dict_field!(dict, "side", String);
    let side = parse_side(&side)?;
    let type_str: String = dict_field!(dict, "type", String);
    // quantity 不走 dict_field!：数值需过 py_to_decimal 容错 Decimal/str/float，
    // 但缺缺失文案与旧面对齐（"missing 'quantity'"）
    let quantity = match dict.get_item("quantity")? {
        Some(v) => py_to_decimal(&v)?,
        None => return Err(PyKeyError::new_err("missing 'quantity'")),
    };
    let tif: String = dict_field!(dict, "tif", String);
    let tif = parse_tif(&tif)?;

    // price：可选；market/触发市价类必须不带，limit/stop_loss/stop_limit 必带（同旧面契约）
    let price = if let Some(v) = dict.get_item("price")? {
        Some(py_to_decimal(&v)?)
    } else {
        None
    };

    // 触发字段：可选 dict 键。stop_price 是 STOP_MARKET 的触发价；
    // callback_rate 是 TRAILING_STOP_MARKET 的回调率（万分比 0.1~10.0，交易所侧校验）；
    // working_type 选触发价基准（mark_price / contract_price）。
    let stop_price = match dict.get_item("stop_price")? {
        Some(v) => Some(py_to_decimal(&v)?),
        None => None,
    };
    let callback_rate = match dict.get_item("callback_rate")? {
        Some(v) => Some(py_to_decimal(&v)?),
        None => None,
    };
    let working_type = match dict.get_item("working_type")? {
        Some(v) => {
            let s: String = v.extract()?;
            match s.as_str() {
                "mark_price" => Some(RustWorkingType::MarkPrice),
                "contract_price" => Some(RustWorkingType::ContractPrice),
                other => {
                    return Err(PyValueError::new_err(format!(
                        "unsupported working_type: {other} (supported: mark_price / contract_price)"
                    )));
                }
            }
        }
        None => None,
    };

    let order_type = match type_str.to_lowercase().as_str() {
        "market" => {
            if price.is_some() {
                return Err(PyValueError::new_err("market order must not have 'price'"));
            }
            RustOrderType::Market
        }
        "limit" => {
            if price.is_none() {
                return Err(PyKeyError::new_err("limit order requires 'price'"));
            }
            RustOrderType::Limit
        }
        "stop_loss" => {
            if price.is_none() {
                return Err(PyKeyError::new_err("stop_loss order requires 'price'"));
            }
            RustOrderType::StopLoss
        }
        "stop_limit" => {
            if price.is_none() {
                return Err(PyKeyError::new_err("stop_limit order requires 'price'"));
            }
            RustOrderType::StopLimit
        }
        // 触发市价类：STOP_MARKET 必带 stop_price；TRAILING 必带 callback_rate。
        // 携带 price 一律拒绝（触发成交价由市场决定，-1106 防线前置）。
        "stop_market" => {
            if price.is_some() {
                return Err(PyValueError::new_err(
                    "stop_market order must not have 'price'",
                ));
            }
            if stop_price.is_none() {
                return Err(PyKeyError::new_err(
                    "stop_market order requires 'stop_price'",
                ));
            }
            RustOrderType::StopMarket
        }
        "trailing_stop_market" => {
            if price.is_some() {
                return Err(PyValueError::new_err(
                    "trailing_stop_market order must not have 'price'",
                ));
            }
            if callback_rate.is_none() {
                return Err(PyKeyError::new_err(
                    "trailing_stop_market order requires 'callback_rate'",
                ));
            }
            RustOrderType::TrailingStopMarket
        }
        other => {
            return Err(PyValueError::new_err(format!(
                "unsupported order type: {other} (supported: market / limit / stop_loss / stop_limit / stop_market / trailing_stop_market)"
            )));
        }
    };

    // client_order_id：缺省自动生成（UUID v7，语义同旧面 RustOrderId::new()）
    let client_order_id = if let Some(v) = dict.get_item("client_order_id")? {
        let s: String = v.extract()?;
        parse_order_id(&s)?
    } else {
        RustOrderId::new()
    };

    // meta：旧协议可选 dict[str, str]。OrderSpec 无 meta 字段（冻结层自管），
    // 这里仅保留旧面的类型校验行为，内容丢弃。
    if let Some(m) = dict.get_item("meta")? {
        let m_dict: &Bound<'_, PyDict> = m.cast()?;
        for (k, v) in m_dict.iter() {
            let _: String = k.extract()?;
            let _: String = v.extract()?;
        }
    }

    Ok(OrderSpec {
        client_order_id,
        symbol: RustSymbol::new(symbol),
        side,
        order_type,
        quantity,
        price,
        time_in_force: Some(tif),
        reduce_only: false,
        post_only: false,
        stop_price,
        callback_rate,
        working_type,
    })
}

/// `OrderStatus` → py 友好小写蛇形（`get_open_orders` / `fetch_order_history` 输出面）。
fn order_status_str(s: &RustOrderStatus) -> String {
    match s {
        RustOrderStatus::Pending => "pending".to_string(),
        RustOrderStatus::Sent => "sent".to_string(),
        RustOrderStatus::Acknowledged => "acknowledged".to_string(),
        RustOrderStatus::PartiallyFilled { .. } => "partially_filled".to_string(),
        RustOrderStatus::Filled { .. } => "filled".to_string(),
        RustOrderStatus::Cancelled { .. } => "cancelled".to_string(),
        RustOrderStatus::Rejected { .. } => "rejected".to_string(),
    }
}

/// `Kline` → dict（timestamp 毫秒 + OHLCV f64；与旧 bar dict 同 schema）。
fn kline_to_dict<'py>(py: Python<'py>, k: &Kline) -> PyResult<Bound<'py, PyDict>> {
    use rust_decimal::prelude::ToPrimitive;
    let d = PyDict::new(py);
    d.set_item("timestamp", k.timestamp_ms)?;
    d.set_item("open", k.open.to_f64().unwrap_or(0.0))?;
    d.set_item("high", k.high.to_f64().unwrap_or(0.0))?;
    d.set_item("low", k.low.to_f64().unwrap_or(0.0))?;
    d.set_item("close", k.close.to_f64().unwrap_or(0.0))?;
    d.set_item("volume", k.volume.to_f64().unwrap_or(0.0))?;
    Ok(d)
}

/// `Ticker` → dict（Decimal→str，保持数值精度；timestamp rfc3339 同旧面）。
fn ticker_to_dict<'py>(py: Python<'py>, t: &Ticker) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("symbol", t.symbol.to_string())?;
    d.set_item("bid", t.bid.to_string())?;
    d.set_item("ask", t.ask.to_string())?;
    d.set_item("last", t.last.to_string())?;
    d.set_item("volume_24h", t.volume_24h.to_string())?;
    d.set_item("timestamp", ms_to_rfc3339(t.timestamp_ms))?;
    Ok(d)
}

/// Rust `DepthSnapshot` → Python dict
fn depth_snapshot_to_dict<'py>(
    py: Python<'py>,
    s: &crate::types::DepthSnapshot,
) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("symbol", s.symbol.to_string())?;
    d.set_item("bids", depth_levels_to_list(py, &s.bids)?)?;
    d.set_item("asks", depth_levels_to_list(py, &s.asks)?)?;
    d.set_item("timestamp", ms_to_rfc3339(s.timestamp_ms))?;
    Ok(d)
}

/// 深度层 `Vec<(Decimal, Decimal)>` → Python `list[[price, qty]]`
fn depth_levels_to_list<'py>(
    py: Python<'py>,
    levels: &[(Decimal, Decimal)],
) -> PyResult<Bound<'py, PyList>> {
    let list = PyList::empty(py);
    for (price, qty) in levels {
        let pair = PyList::empty(py);
        pair.append(price.to_string())?;
        pair.append(qty.to_string())?;
        list.append(pair)?;
    }
    Ok(list)
}

/// `AccountBalance` → dict（Decimal→str）。
fn balance_to_dict<'py>(py: Python<'py>, bal: &AccountBalance) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("currency", &bal.currency)?;
    d.set_item("available", bal.available.to_string())?;
    d.set_item("locked", bal.locked.to_string())?;
    Ok(d)
}

/// `Position` → dict（富化字段齐全；Option 字段缺省为 null；schema 同旧面）。
fn position_to_dict<'py>(py: Python<'py>, p: &Position) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("symbol", p.symbol.to_string())?;
    // 同旧面：side 走 Debug 形态（"Buy"/"Sell"），调用方做大小写不敏感判断
    d.set_item("side", format!("{:?}", p.side))?;
    d.set_item("quantity", p.quantity.to_string())?;
    d.set_item("avg_entry_price", p.avg_entry_price.to_string())?;
    d.set_item("unrealized_pnl", p.unrealized_pnl.to_string())?;
    // 四域 Position 无杠杆/清算库存短缺字段时保持 null（与旧面 None 缺省一致）
    d.set_item("leverage", p.leverage.map(|v| v.to_string()))?;
    d.set_item("mark_price", p.mark_price.map(|v| v.to_string()))?;
    d.set_item(
        "liquidation_price",
        p.liquidation_price.map(|v| v.to_string()),
    )?;
    d.set_item(
        "break_even_price",
        p.break_even_price.map(|v| v.to_string()),
    )?;
    d.set_item("initial_margin", p.initial_margin.map(|v| v.to_string()))?;
    Ok(d)
}

/// `AccountInfo` → dict（Decimal→str；旧 face 同 schema）。
fn account_info_to_dict<'py>(py: Python<'py>, info: &AccountInfo) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("total_balance", info.total_balance.to_string())?;
    d.set_item("available_balance", info.available_balance.to_string())?;
    d.set_item("unrealized_pnl", info.unrealized_pnl.to_string())?;
    d.set_item("margin_used", info.margin_used.to_string())?;
    d.set_item("initial_margin", info.initial_margin.to_string())?;
    d.set_item("maintenance_margin", info.maintenance_margin.to_string())?;
    // 同旧面：Debug 形态（"Net"/"Hedge"）
    d.set_item("position_mode", format!("{:?}", info.position_mode))?;
    d.set_item("as_of_ms", info.as_of_ms)?;
    Ok(d)
}

/// `OrderUpdate` → dict（**输出面收窄**：仅 OrderUpdate 可得字段）。
fn order_update_to_dict<'py>(py: Python<'py>, u: &OrderUpdate) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("order_id", u.order_id.to_string())?;
    d.set_item("client_order_id", u.client_order_id.to_string())?;
    d.set_item("status", order_status_str(&u.status))?;
    d.set_item("filled_qty", u.filled_qty.to_string())?;
    d.set_item("avg_price", u.avg_price.map(|v| v.to_string()))?;
    d.set_item("fee", u.fee.to_string())?;
    d.set_item("trade_id", &u.trade_id)?;
    d.set_item("time_ms", u.timestamp_ms)?;
    Ok(d)
}

/// `UserTrade` → dict（与旧 fetch_my_trades 行 dict 同 schema）。
fn user_trade_to_dict<'py>(py: Python<'py>, t: &UserTrade) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("trade_id", &t.trade_id)?;
    d.set_item("symbol", &t.symbol)?;
    d.set_item("order_id", &t.order_id)?;
    d.set_item("client_order_id", &t.client_order_id)?;
    d.set_item("side", format!("{:?}", t.side).to_lowercase())?;
    d.set_item("price", t.price.to_string())?;
    d.set_item("qty", t.qty.to_string())?;
    d.set_item("quote_qty", t.quote_qty.to_string())?;
    d.set_item("commission", t.commission.to_string())?;
    d.set_item("commission_asset", &t.commission_asset)?;
    d.set_item("realized_pnl", t.realized_pnl.to_string())?;
    d.set_item("position_side", &t.position_side)?;
    d.set_item("order_type", &t.order_type)?;
    d.set_item("time_ms", t.time_ms)?;
    Ok(d)
}

/// 模块注册：`BinanceSession`（旧名 `BinanceAdapter` 的兼容 alias 在 mod.rs 统一挂）。
pub fn register(parent: &Bound<'_, PyModule>) -> PyResult<()> {
    parent.add_class::<PyBinanceSession>()
}

// ═══════════════════════════════════════════════════════════════════════════
// 测试
// ═══════════════════════════════════════════════════════════════════════════

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ability::session::CapabilitySet;
    use crate::types::{ExchangeConfig, ExchangeId, RateLimitConfig, ReconnectConfig};
    use pyo3::types::{PyFloat, PyString};
    use rust_decimal::Decimal;
    use std::str::FromStr;
    use std::time::Duration;

    fn test_config() -> PyExchangeConfig {
        // ExchangeConfig 无 Default（凭证/URL 必填语义），测试显式全字段构造
        PyExchangeConfig {
            inner: ExchangeConfig {
                exchange_id: ExchangeId::Binance,
                api_key: "test".to_string(),
                api_secret: "test".to_string(),
                passphrase: None,
                testnet: true,
                rest_base_url: "https://testnet.binancefuture.com".to_string(),
                ws_url: "wss://stream.binancefuture.com/ws".to_string(),
                rate_limit: RateLimitConfig {
                    requests_per_second: 10,
                    orders_per_minute: 60,
                    ws_messages_per_second: 50,
                },
                reconnect: ReconnectConfig {
                    max_retries: 10,
                    initial_backoff: Duration::from_millis(500),
                    max_backoff: Duration::from_secs(30),
                    backoff_multiplier: 2.0,
                    circuit_breaker_threshold: 5,
                    circuit_breaker_reset: Duration::from_secs(60),
                },
                proxy: None,
            },
        }
    }

    #[test]
    fn binance_session_construct_and_repr() {
        let sess = PyBinanceSession::new(test_config()).unwrap();
        // py 面兼容：exchange_id 输出与旧 face 一致
        assert_eq!(sess.exchange_id(), "Binance");
        assert_eq!(sess.__repr__(), "BinanceSession(...)");
        // 事件流未取前为空;取到后单次配发语义成立
        assert!(sess.event_rx.is_none());
        assert!(sess.session.take_event_rx().is_some());
        // 二次配发为 None（session 层契约）
        assert!(sess.session.take_event_rx().is_none());
    }

    #[test]
    fn binance_session_capabilities_exposed() {
        // 四域面可达：会话身份 + stage1 能力位（pymethod 面依赖 disclosure）
        let sess = PyBinanceSession::new(test_config()).unwrap();
        assert!(matches!(sess.session.exchange(), ExchangeId::Binance));
        let caps: CapabilitySet = sess.session.capabilities();
        assert!(
            caps.user_events,
            "stage1 必须披露 user_events（订单/账户回报流）"
        );
        assert!(
            caps.derivatives_data,
            "stage1 必须披露 derivatives_data（funding/OI/多空比）"
        );
        assert!(caps.amend, "M2 起 amend 披露（期货原位改单）");
    }

    #[test]
    fn dict_to_order_spec_limit_full() {
        Python::attach(|py| {
            let dict = PyDict::new(py);
            dict.set_item("symbol", "BTCUSDT").unwrap();
            dict.set_item("side", "buy").unwrap();
            dict.set_item("type", "limit").unwrap();
            dict.set_item("quantity", "0.5").unwrap();
            dict.set_item("price", "50000.5").unwrap();
            dict.set_item("tif", "GTC").unwrap();
            dict.set_item("client_order_id", "00000000-0000-0000-0000-000000000001")
                .unwrap();

            let spec = dict_to_order_spec(&dict).unwrap();
            assert_eq!(spec.symbol.0, "BTCUSDT");
            assert_eq!(spec.side, RpcSide::Buy);
            assert_eq!(spec.order_type, RustOrderType::Limit);
            assert_eq!(spec.quantity, Decimal::from_str("0.5").unwrap());
            assert_eq!(spec.price, Some(Decimal::from_str("50000.5").unwrap()));
            assert_eq!(spec.time_in_force, Some(RpcTif::Gtc));
            assert_eq!(
                spec.client_order_id,
                RustOrderId(Uuid::from_str("00000000-0000-0000-0000-000000000001").unwrap())
            );
        });
    }

    #[test]
    fn dict_to_order_spec_market_no_price() {
        Python::attach(|py| {
            let dict = PyDict::new(py);
            dict.set_item("symbol", "BTCUSDT").unwrap();
            dict.set_item("side", "sell").unwrap();
            dict.set_item("type", "market").unwrap();
            dict.set_item("quantity", "1").unwrap();
            dict.set_item("tif", "IOC").unwrap();
            let spec = dict_to_order_spec(&dict).unwrap();
            assert_eq!(spec.order_type, RustOrderType::Market);
            assert_eq!(spec.price, None);
            assert_eq!(spec.time_in_force, Some(RpcTif::Ioc));
            // client_order_id 自动生成（UUID v7）
            assert_ne!(spec.client_order_id.0, Uuid::nil());
        });
    }

    #[test]
    fn dict_to_order_spec_stop_loss() {
        Python::attach(|py| {
            let dict = PyDict::new(py);
            dict.set_item("symbol", "ETHUSDT").unwrap();
            dict.set_item("side", "sell").unwrap();
            dict.set_item("type", "stop_loss").unwrap();
            dict.set_item("quantity", "2").unwrap();
            dict.set_item("tif", "GTC").unwrap();
            dict.set_item("price", "3000").unwrap();
            // 同旧面契约：stop_loss 必带 price
            let spec = dict_to_order_spec(&dict).unwrap();
            assert_eq!(spec.order_type, RustOrderType::StopLoss);
            assert_eq!(spec.price, Some(Decimal::from_str("3000").unwrap()));
        });
    }

    #[test]
    fn dict_to_order_spec_limit_missing_price_raises() {
        Python::attach(|py| {
            let dict = PyDict::new(py);
            dict.set_item("symbol", "BTCUSDT").unwrap();
            dict.set_item("side", "buy").unwrap();
            dict.set_item("type", "limit").unwrap();
            dict.set_item("quantity", "0.5").unwrap();
            dict.set_item("tif", "GTC").unwrap();
            let e = dict_to_order_spec(&dict).unwrap_err();
            assert!(e.to_string().contains("price"));
        });
    }

    #[test]
    fn dict_to_order_spec_market_with_price_raises() {
        Python::attach(|py| {
            let dict = PyDict::new(py);
            dict.set_item("symbol", "BTCUSDT").unwrap();
            dict.set_item("side", "buy").unwrap();
            dict.set_item("type", "market").unwrap();
            dict.set_item("quantity", "0.5").unwrap();
            dict.set_item("tif", "GTC").unwrap();
            dict.set_item("price", "1").unwrap();
            let e = dict_to_order_spec(&dict).unwrap_err();
            assert!(e.to_string().contains("'price'"));
        });
    }

    #[test]
    fn dict_to_order_spec_invalid_side_raises() {
        Python::attach(|py| {
            let dict = PyDict::new(py);
            dict.set_item("symbol", "BTCUSDT").unwrap();
            dict.set_item("side", "long").unwrap();
            dict.set_item("type", "market").unwrap();
            dict.set_item("quantity", "1").unwrap();
            dict.set_item("tif", "GTC").unwrap();
            let e = dict_to_order_spec(&dict).unwrap_err();
            assert!(e.to_string().contains("invalid parse_side"));
        });
    }

    #[test]
    fn dict_to_order_spec_missing_symbol_raises() {
        Python::attach(|py| {
            let dict = PyDict::new(py);
            dict.set_item("side", "buy").unwrap();
            dict.set_item("type", "market").unwrap();
            dict.set_item("quantity", "1").unwrap();
            dict.set_item("tif", "GTC").unwrap();
            let e = dict_to_order_spec(&dict).unwrap_err();
            // dict_field! 缺失文案：missing 'symbol'
            assert!(e.to_string().contains("missing 'symbol'"));
        });
    }

    #[test]
    fn dict_to_order_spec_meta_still_validated_but_dropped() {
        Python::attach(|py| {
            let dict = PyDict::new(py);
            dict.set_item("symbol", "BTCUSDT").unwrap();
            dict.set_item("side", "buy").unwrap();
            dict.set_item("type", "limit").unwrap();
            dict.set_item("quantity", "0.5").unwrap();
            dict.set_item("price", "1").unwrap();
            dict.set_item("tif", "GTC").unwrap();
            // 合法 meta：通过校验，spec 中不存在该字段（内容丢弃）
            let meta = PyDict::new(py);
            meta.set_item("note", "test").unwrap();
            dict.set_item("meta", meta).unwrap();
            let spec = dict_to_order_spec(&dict).unwrap();
            assert_eq!(spec.order_type, RustOrderType::Limit);

            // 非法 meta（值非 str）：保持旧面报错行为
            let dict2 = PyDict::new(py);
            for (k, v) in [
                ("symbol", "BTCUSDT"),
                ("side", "buy"),
                ("type", "limit"),
                ("quantity", "0.5"),
                ("price", "1"),
                ("tif", "GTC"),
            ] {
                dict2.set_item(k, v).unwrap();
            }
            let meta2 = PyDict::new(py);
            meta2.set_item("bad", 123).unwrap();
            dict2.set_item("meta", meta2).unwrap();
            assert!(dict_to_order_spec(&dict2).is_err());
        });
    }

    #[test]
    fn parse_order_id_rejects_non_uuid() {
        let e = parse_order_id("not-a-uuid").unwrap_err();
        assert!(e.to_string().contains("invalid order id"));
        let ok = parse_order_id("00000000-0000-0000-0000-000000000009").unwrap();
        assert_eq!(ok.0.to_string(), "00000000-0000-0000-0000-000000000009");
    }

    #[test]
    fn parse_helpers_case_insensitive() {
        assert_eq!(parse_side("BUY").unwrap(), RpcSide::Buy);
        assert_eq!(parse_side("sell").unwrap(), RpcSide::Sell);
        assert_eq!(parse_tif("gtc").unwrap(), RpcTif::Gtc);
        assert_eq!(
            parse_margin_type("ISOLATED").unwrap(),
            RustMarginType::Isolated
        );
        assert_eq!(parse_margin_type("cross").unwrap(), RustMarginType::Cross);
    }

    #[test]
    fn py_to_decimal_preserves_precision() {
        Python::attach(|py| {
            // str 直通
            let d = py_to_decimal(PyString::new(py, "0.123456789012345678").as_any()).unwrap();
            assert_eq!(d.to_string(), "0.123456789012345678");
            // float 走 __str__（最短往返）
            let d2 = py_to_decimal(PyFloat::new(py, 2.34).as_any()).unwrap();
            assert_eq!(d2.to_string(), "2.34");
        });
    }

    #[test]
    fn order_status_str_snake_case() {
        assert_eq!(order_status_str(&RustOrderStatus::Pending), "pending");
        assert_eq!(
            order_status_str(&RustOrderStatus::Acknowledged),
            "acknowledged"
        );
        let partially = RustOrderStatus::PartiallyFilled {
            filled_qty: Decimal::ONE,
            avg_price: Decimal::TWO,
        };
        assert_eq!(order_status_str(&partially), "partially_filled");
    }

    #[test]
    fn register_signature() {
        Python::attach(|py| {
            let m = pyo3::types::PyModule::new(py, "axon_quant.exchange").unwrap();
            register(&m).unwrap();
            // 类名注册为 BinanceSession，可直接 getattr
            let cls = m.getattr("BinanceSession").unwrap();
            assert_eq!(
                cls.getattr("__name__")
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                "BinanceSession"
            );
        });
    }

    #[test]
    fn take_event_rx_json_single_dispatch() {
        Python::attach(|py| {
            let py_sess = Py::new(py, PyBinanceSession::new(test_config()).unwrap()).unwrap();
            let b = py_sess.bind(py);
            // 首次调用:从 session 单次配发取得流,空通道返回空 list
            let first = PyBinanceSession::take_event_rx_json(b.borrow_mut(), py)
                .unwrap()
                .expect("first dispatch must return list");
            let lines: Vec<String> = first.extract().unwrap();
            assert!(lines.is_empty());
            // 品牌门面已缓存 receiver;后续调用继续正常抽干(不再重复要流)
            let second = PyBinanceSession::take_event_rx_json(b.borrow_mut(), py)
                .unwrap()
                .expect("cached receiver keeps serving");
            assert!(second.extract::<Vec<String>>().unwrap().is_empty());
        });
    }
}
