//! Python 端 `OkxSession` —— 委托 `session::okx::OkxSession`（ability 四域 face）。
//!
//! ## 与 binance.rs 的关系（Task 0.7 迁移）
//!
//! 旧 `PyOkxAdapter` → 冻结层 `OkxAdapter` 的直连已替换为统一会话
//! `OkxSession`：pymethod 名字/参数/返回的 py 面 **除下方"M0 能力收窄"
//! 显式列出者（get_depth）外全部保留**，方法体改为
//! 委托四个能力域 trait（`ExchangeSession` → market_data / execution /
//! account / derivatives）。模块顶部原注释中的适配仍是事实：
//!
//! - **同步包装**：Rust 端方法都是 `async`，Python 端用
//!   `tokio::runtime::Runtime::block_on` 同步包装；IO 段 `py.detach` 释放 GIL。
//! - **Order 字典协议**：dict → `OrderSpec` 同名搬运；`exchange` 由会话身份
//!   决定（丢弃）；`meta` 保留旧面类型校验后丢弃；`reduce_only`/`post_only`
//!   旧面本就不读，保持忽略。
//! - **类型输出字典化**：Decimal 字段全部 `str`（精度无损）。
//! - **OKX 特有差异**：必须 `passphrase`；symbol 格式 `"BTC-USDT"`；
//!   dict 协议只接受 `"market"` / `"limit"`（stop 单 M2 后暴露）。
//!
//! ## M0 能力收窄（诚实缺口，不伪造数据）
//!
//! - `get_depth`：四域 M0 未披露 `order_book` 能力（stage1 全 false），改为
//!   报 `ApiError(code=-1)`；原 books5 缓存读后会话面重开时恢复。
//! - `fetch_ohlcv` 等委托 `market_data()`，symbol/interval 原样透传
//!   （OKX 中划线格式由冻结层处理）。

use std::str::FromStr;
use std::sync::Arc;

use pyo3::exceptions::{PyKeyError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyAny, PyDict, PyList};
use rust_decimal::Decimal;
use tokio::runtime::Runtime;
use tokio::sync::mpsc::Receiver;

use axon_core::{dict_field, parse_py_enum};

use crate::ability::ExchangeSession;
use crate::ability::types::{ExchangeEvent, OrderRef, OrderSpec};
use crate::error::ExchangeError as RustExchangeError;
use crate::session::okx::OkxSession;
use crate::types::{
    AccountBalance, AccountInfo, Kline, MarginType as RustMarginType, OrderId as RustOrderId,
    OrderType as RustOrderType, Side as RustSide, Symbol as RustSymbol, Ticker,
    TimeInForce as RustTif,
};

use super::config::PyExchangeConfig;
use super::error::to_py_err;

// ═══════════════════════════════════════════════════════════════════════════
// 主类: PyOkxSession
// ═══════════════════════════════════════════════════════════════════════════

/// Python 端 `OkxSession` —— OKX 现货 / 合约 REST + WebSocket（统一会话形态）。
///
/// 内部持有 `OkxSession`、统一事件流 receiver（装配期单次配发）与一个
/// current-thread tokio Runtime，所有 async 方法走 `rt.block_on` 同步包装。
///
/// **passphrase**：构造时需在 `ExchangeConfig.passphrase` 传入 OKX
/// passphrase（可通过 `okx_testnet_config()` 工厂从 `OKX_PASSPHRASE`
/// 环境变量读）。
///
/// `skip_from_py_object`：Python 端不传 `OkxSession` 实例给其他 Python
/// 函数（只通过构造 + 调方法使用）；`__init__` 收 `ExchangeConfig` 已经
/// 通过 `from_py_object` 实现。
#[pyclass(name = "OkxSession", skip_from_py_object)]
pub struct PyOkxSession {
    /// 统一会话（ability 四域 face 的 OKX 装配，冻结层持 config + client + ws）
    session: OkxSession,
    /// 统一事件流（`take_event_rx_json` 首次调用从 session 单次配发取得）
    event_rx: Option<Receiver<ExchangeEvent>>,
    /// Tokio current-thread 运行时（`block_on` 包装 async API）
    rt: Arc<Runtime>,
}

#[pymethods]
impl PyOkxSession {
    /// 构造一个未连接的 `OkxSession`。
    ///
    /// 构造后**必须**调用 `connect()` 才会启动 WebSocket 监督任务。
    /// 多次 `connect()` / `disconnect()` 切换安全。
    #[new]
    pub(crate) fn new(config: PyExchangeConfig) -> PyResult<Self> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(format!("tokio: {e}")))?;
        // （无网络副作用；WS 监督在 connect() 才起）
        let session = rt
            .block_on(OkxSession::new(config.inner))
            .map_err(to_py_err)?;
        Ok(Self {
            session,
            event_rx: None,
            rt: Arc::new(rt),
        })
    }

    /// 返回交易所 ID（`"okx"`，同旧 face 小写形态）。
    #[getter]
    fn exchange_id(&self) -> String {
        "okx".to_string()
    }

    /// 连接:ping REST `/api/v5/public/time` + 启动 WebSocket 监督任务。
    ///
    /// **错误**:返回 `ExchangeError`(`ConnectionFailed` / `ApiError` / `Network`)。
    fn connect(mut slf: PyRefMut<'_, Self>, py: Python<'_>) -> PyResult<()> {
        // 并发语义：block_on 同步等待交易所 REST/WS IO，段内不触碰 Python 对象，
        // detach 释放 GIL 多线程可真并行；PyRefMut 的借用标记由 slf 保持
        let Self { session, rt, .. } = &mut *slf;
        let session = &mut *session;
        py.detach(|| rt.block_on(session.connect()).map_err(to_py_err))
    }

    /// 断开连接:关闭 WebSocket 监督任务。
    fn disconnect(mut slf: PyRefMut<'_, Self>, py: Python<'_>) -> PyResult<()> {
        // 同 connect：block_on 同步交易所 IO，detach 释放 GIL
        let Self { session, rt, .. } = &mut *slf;
        let session = &mut *session;
        py.detach(|| rt.block_on(session.disconnect()).map_err(to_py_err))
    }

    /// 订阅行情:WebSocket 订阅 Tickers / books5 / trades 多路流。
    ///
    /// Args:
    /// - `symbols`: 交易对列表(OKX 格式,如 `["BTC-USDT", "ETH-USDT"]`)
    ///
    /// **注意**:订阅需要在 `connect()` 之后调用;若 WebSocket 尚未就绪,
    /// 订阅信息会缓存在内部,重连后自动重发(去重)。
    fn subscribe(
        mut slf: PyRefMut<'_, Self>,
        py: Python<'_>,
        symbols: Vec<String>,
    ) -> PyResult<()> {
        // 同 connect：block_on 同步交易所 IO，detach 释放 GIL
        // 四域 subscribe(symbol, interval) 单 symbol；interval 为占位参数被
        // 冻结层忽略（实际频道由 OKX 装配层决定），逐 symbol 逐个订阅
        let rust_symbols: Vec<RustSymbol> = symbols.into_iter().map(RustSymbol::new).collect();
        let Self { session, rt, .. } = &mut *slf;
        let md = session.market_data();
        py.detach(|| {
            rt.block_on(async {
                for sym in &rust_symbols {
                    md.subscribe(sym.clone(), "1m").await?;
                }
                Ok(())
            })
            .map_err(to_py_err)
        })
    }

    /// 下单:接受 dict,返回 `client_order_id` (UUID 字符串,对应 OKX `clOrdId`)。
    ///
    /// dict 必填字段:
    /// - `symbol` (str): 交易对(OKX 格式,如 `"BTC-USDT"`)
    /// - `side` (str): `"buy"` / `"sell"`
    /// - `type` (str): `"market"` / `"limit"`（OKX M0 限制）
    /// - `quantity` (str/Decimal): 下单数量
    /// - `tif` (str): `"GTC"` / `"IOC"` / `"FOK"`
    ///
    /// dict 可选字段:
    /// - `price` (str/Decimal,Optional): 限价单必填
    /// - `client_order_id` (str,Optional): 客户端订单 ID(UUID 字符串),
    ///   缺省时自动生成
    /// - `meta` (dict,Optional): 旧面透传元数据——保留类型校验，内容丢弃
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
        // 同旧面：默认返回我方 client_order_id（UUID 串）
        Ok(ack.client_order_id.to_string())
    }

    /// 取消订单。
    ///
    /// Args:
    /// - `order_id` (str): 订单 ID(UUID 字符串,对应 OKX `clOrdId`)
    ///
    /// **注意**:四域撤单统一 `OrderRef` 入口;OKX 冻结层按 `client_order_id`
    /// 自行定位 `instId`(内部 clOrdId→instId 映射);找不到映射时返回
    /// `OrderNotFound`。
    fn cancel_order(&self, py: Python<'_>, order_id: &str) -> PyResult<()> {
        let oid = parse_order_id(order_id)?;
        // 四域 OrderRef 需要 symbol 定位;py 旧面不带 symbol → 传空串由冻结层
        // 依赖 client_order_id 本地映射找回 instId
        let locate = OrderRef::by_client(RustSymbol::new(String::new()), oid);
        let exec = self.session.execution();
        py.detach(|| {
            self.rt
                .block_on(exec.cancel_order(locate))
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

    /// 查询持仓:返回 `list[dict]`(OKX 标准持仓格式)。
    fn get_positions<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        // 同 get_balance：block_on REST 查询，detach 释放 GIL；list 构造持 GIL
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

    /// 深度快照（books5 缓存读）。
    ///
    /// M0 收窄：四域未披露 `order_book` 能力，统一报 `ApiError(code=-1)`；
    /// 统一事件流/深度通道在会话面重开时恢复。
    fn get_depth<'py>(
        &self,
        _py: Python<'py>,
        symbol: &str,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        let _ = symbol;
        Err(closing_gap_error("get_depth", "order_book"))
    }

    /// 同步读 Ticker 缓存(WebSocket 收到 tickers 时更新)。
    /// 注：实现为本地缓存读（无 block_on），亚微秒级，不释放 GIL。
    fn get_ticker<'py>(
        &self,
        py: Python<'py>,
        symbol: &str,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        let rust_symbol = RustSymbol::new(symbol);
        let ticker = self.session.market_data().ticker_snapshot(&rust_symbol);
        match ticker {
            Some(t) => Ok(Some(ticker_to_dict(py, &t)?)),
            None => Ok(None),
        }
    }

    // === 合约 / 杠杆(Stage 4' D) ===

    /// 设置杠杆倍数(OKX 范围 1-125)。
    fn set_leverage(&self, py: Python<'_>, symbol: &str, leverage: u8) -> PyResult<()> {
        // 同 get_balance：block_on REST 写操作，detach 释放 GIL
        py.detach(|| {
            self.rt
                .block_on(self.session.account().set_leverage(symbol, leverage))
                .map_err(to_py_err)
        })
    }

    /// 设置保证金模式(`"isolated"` / `"cross"`)。
    fn set_margin_type(&self, py: Python<'_>, symbol: &str, margin_type: &str) -> PyResult<()> {
        // 同 get_balance：block_on REST 写操作，detach 释放 GIL
        let mt = parse_margin_type(margin_type)?;
        py.detach(|| {
            self.rt
                .block_on(self.session.account().set_margin_type(symbol, mt))
                .map_err(to_py_err)
        })
    }

    /// 获取杠杆分层。
    fn get_leverage_brackets<'py>(
        &self,
        py: Python<'py>,
        symbol: &str,
    ) -> PyResult<Bound<'py, PyList>> {
        // 同 get_balance：block_on REST 查询，detach 释放 GIL；list 构造持 GIL
        let brackets = py.detach(|| {
            self.rt
                .block_on(self.session.account().leverage_brackets(Some(symbol)))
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

    /// 设置持仓模式(`true`=对冲 hedge `long_short_mode`,`false`=单向 net `net_mode`)。
    fn set_position_mode(&self, py: Python<'_>, hedge_mode: bool) -> PyResult<()> {
        // 同 get_balance：block_on REST 写操作，detach 释放 GIL
        py.detach(|| {
            self.rt
                .block_on(self.session.account().set_position_mode(hedge_mode))
                .map_err(to_py_err)
        })
    }

    /// 获取资金费率(SWAP 合约)。
    fn get_funding_rate<'py>(&self, py: Python<'py>, symbol: &str) -> PyResult<Bound<'py, PyDict>> {
        // 同 get_balance：block_on REST 查询，detach 释放 GIL；dict 构造持 GIL
        let rate = py.detach(|| {
            self.rt
                .block_on(self.session.derivatives().funding_rate(symbol))
                .map_err(to_py_err)
        })?;
        let d = PyDict::new(py);
        d.set_item("symbol", rate.symbol)?;
        d.set_item("rate", rate.rate.to_string())?;
        d.set_item("next_funding_ms", rate.next_funding_ms)?;
        d.set_item("mark_price", rate.mark_price.to_string())?;
        d.set_item("index_price", rate.index_price.to_string())?;
        Ok(d)
    }

    /// 获取完整账户信息(余额 + 盈亏 + 保证金 + 持仓模式)。
    fn get_account_info<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        // 同 get_balance：block_on REST 查询，detach 释放 GIL；dict 构造持 GIL
        let view = py.detach(|| {
            self.rt
                .block_on(self.session.account().account_view())
                .map_err(to_py_err)
        })?;
        account_info_to_dict(py, &view.info)
    }

    /// 获取未平仓合约数。
    fn get_open_interest<'py>(
        &self,
        py: Python<'py>,
        symbol: &str,
    ) -> PyResult<Bound<'py, PyDict>> {
        // 同 get_balance：block_on REST 查询，detach 释放 GIL；dict 构造持 GIL
        let oi = py.detach(|| {
            self.rt
                .block_on(self.session.derivatives().open_interest(symbol))
                .map_err(to_py_err)
        })?;
        let d = PyDict::new(py);
        d.set_item("symbol", oi.symbol)?;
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
        // 同 get_balance：block_on REST 查询，detach 释放 GIL；dict 构造持 GIL
        let r = py.detach(|| {
            self.rt
                .block_on(self.session.derivatives().long_short_ratio(symbol))
                .map_err(to_py_err)
        })?;
        let d = PyDict::new(py);
        d.set_item("symbol", r.symbol)?;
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
        // 同 get_balance：block_on REST 查询，detach 释放 GIL；list 构造持 GIL。
        // dict 构造需要 GIL，都在 detach 外做，闭包只负责收集原生数据并传播错误
        let list: Vec<_> = py.detach(|| {
            self.rt
                .block_on(self.session.market_data().fetch_ohlcv(
                    symbol,
                    interval,
                    limit as u32,
                    None,
                    None,
                ))
                .map_err(to_py_err)
        })?;
        let out = PyList::empty(py);
        for k in &list {
            out.append(kline_to_dict(py, k)?)?;
        }
        Ok(out)
    }

    /// 统一事件流直读（JSON lines 协议，与 binance 同构）。
    ///
    /// 返回:
    /// - `None`: 统一事件流已被其他装配方取走（单次配发语义）
    /// - `list[str]`: 当前就绪的事件，每项为 serde JSON（带 type tag）
    ///
    /// 首次调用从 session 单次配发取得 receiver 并缓存；后续调用只抽干
    /// 当前就绪的事件（非阻塞轮询语义）。
    fn take_event_rx_json<'py>(
        mut slf: PyRefMut<'py, Self>,
        py: Python<'py>,
    ) -> PyResult<Option<Bound<'py, PyList>>> {
        let Self {
            session, event_rx, ..
        } = &mut *slf;
        if event_rx.is_none() {
            // 装配期单次配发：session 层保证只发一次；被其他装配方抢先则返回 None
            *event_rx = session.take_event_rx();
        }
        let Some(event_rx) = event_rx.as_mut() else {
            return Ok(None);
        };
        let out = PyList::empty(py);
        // ponytail: 就绪即取的非阻塞轮询,不做 push 模式;上限受 ws 吞吐自然约束,
        // 需要背压时升级为批量 chan 分发
        while let Ok(ev) = event_rx.try_recv() {
            let json =
                serde_json::to_string(&ev).map_err(|e| PyValueError::new_err(e.to_string()))?;
            out.append(json)?;
        }
        Ok(Some(out))
    }

    fn __repr__(&self) -> String {
        "OkxSession(...)".to_string()
    }
}

/// 四域 M0 未覆盖的旧方法统一报错（ApiError code=-1，交易所无关）。
fn closing_gap_error(method: &str, capability: &str) -> PyErr {
    to_py_err(RustExchangeError::ApiError {
        code: -1,
        message: format!(
            "{method} not available on the unified session face (M0): capability '{capability}' not disclosed"
        ),
    })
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

// ═══════════════════════════════════════════════════════════════════════════
// dict ↔ OrderSpec / 输出字典化 helper(与 binance.rs 风格一致,exchange 由会话决定)
// ═══════════════════════════════════════════════════════════════════════════

/// Python dict → [`OrderSpec`](OKX 模式)。
///
/// 必填:`symbol` / `side` / `type` / `quantity` / `tif`
/// 可选:`price`(限价单必填)/ `client_order_id`(UUID str,缺省自动生成)/
///      `meta`(dict,保留旧面类型校验,内容丢弃)
fn dict_to_order_spec(dict: &Bound<'_, PyDict>) -> PyResult<OrderSpec> {
    // 必填字段走 dict_field!（缺缺失文案与旧面 dict 协议一致）
    let symbol: String = dict_field!(dict, "symbol", String);
    let side_str: String = dict_field!(dict, "side", String);
    let side = parse_side(&side_str)?;
    let type_str: String = dict_field!(dict, "type", String);
    let qty_any: Bound<'_, PyAny> = dict
        .get_item("quantity")?
        .ok_or_else(|| PyKeyError::new_err("missing 'quantity'"))?;
    let quantity = py_to_decimal(&qty_any)?;
    let tif_str: String = dict_field!(dict, "tif", String);
    let time_in_force = parse_tif(&tif_str)?;

    // price: 可选;限价单必填
    let price = if let Some(v) = dict.get_item("price")? {
        Some(py_to_decimal(&v)?)
    } else {
        None
    };

    // client_order_id: 缺省自动生成
    let client_order_id = if let Some(v) = dict.get_item("client_order_id")? {
        let s: String = v.extract()?;
        parse_order_id(&s)?
    } else {
        RustOrderId::new()
    };

    // order_type + 校验 price 一致性
    // 注:OKX 官方支持 market / limit;stop_loss / stop_limit 在 OKX 用
    // conditional 模式,M2 再暴露,限制到 market/limit（同旧面）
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
        other => {
            return Err(PyValueError::new_err(format!(
                "OKX unsupported order type: {other} (supported: market / limit)"
            )));
        }
    };

    // meta: 旧协议可选 dict[str, str]。OrderSpec 无 meta 字段（冻结层自管），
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
        time_in_force: Some(time_in_force),
        reduce_only: false,
        post_only: false,
        // 触发字段：OKX py 面契约仍限 market/limit（conditional 单 M2 后再暴露），
        // 字段补 None 保持 OrderSpec 字面量完整
        stop_price: None,
        callback_rate: None,
        working_type: None,
    })
}

/// Rust `AccountBalance` → Python dict
fn balance_to_dict<'py>(py: Python<'py>, b: &AccountBalance) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("currency", &b.currency)?;
    d.set_item("available", b.available.to_string())?;
    d.set_item("locked", b.locked.to_string())?;
    Ok(d)
}

/// Rust `Position` → Python dict（同旧 face：基础五键，Decimal→str）
fn position_to_dict<'py>(
    py: Python<'py>,
    p: &crate::types::Position,
) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("symbol", p.symbol.to_string())?;
    d.set_item("side", format!("{:?}", p.side))?;
    d.set_item("quantity", p.quantity.to_string())?;
    d.set_item("avg_entry_price", p.avg_entry_price.to_string())?;
    d.set_item("unrealized_pnl", p.unrealized_pnl.to_string())?;
    Ok(d)
}

/// Rust `Ticker` → Python dict
fn ticker_to_dict<'py>(py: Python<'py>, t: &Ticker) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("symbol", t.symbol.to_string())?;
    d.set_item("bid", t.bid.to_string())?;
    d.set_item("ask", t.ask.to_string())?;
    d.set_item("last", t.last.to_string())?;
    d.set_item("volume_24h", t.volume_24h.to_string())?;
    d.set_item("timestamp", super::ms_to_rfc3339(t.timestamp_ms))?;
    Ok(d)
}

/// Rust `AccountInfo` → Python dict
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

// ═══════════════════════════════════════════════════════════════════════════
// 解析 helper(与 binance.rs 风格一致)
// ═══════════════════════════════════════════════════════════════════════════

/// Python `Decimal` / `int` / `float` / `str` → Rust `Decimal`(精度无损)
fn py_to_decimal(obj: &Bound<'_, PyAny>) -> PyResult<Decimal> {
    let s: String = obj.call_method0("__str__")?.extract()?;
    Decimal::from_str(&s).map_err(|e| PyValueError::new_err(format!("invalid decimal: {e}")))
}

parse_py_enum!(parse_side, RustSide, [
    Buy => "buy",
    Sell => "sell",
]);

parse_py_enum!(parse_tif, RustTif, [
    Gtc => "gtc",
    Ioc => "ioc",
    Fok => "fok",
]);

/// `margin_type` 字符串解析
fn parse_margin_type(s: &str) -> PyResult<RustMarginType> {
    match s.to_lowercase().as_str() {
        "isolated" => Ok(RustMarginType::Isolated),
        "cross" => Ok(RustMarginType::Cross),
        other => Err(PyValueError::new_err(format!(
            "invalid margin type: {other} (expected 'isolated' or 'cross')"
        ))),
    }
}

/// Python 端 `order_id` (str) → Rust `OrderId`
fn parse_order_id(s: &str) -> PyResult<RustOrderId> {
    uuid::Uuid::from_str(s)
        .map(RustOrderId)
        .map_err(|e| PyValueError::new_err(format!("invalid order id: {e}")))
}

// ═══════════════════════════════════════════════════════════════════════════
// 注册
// ═══════════════════════════════════════════════════════════════════════════

/// 在 `_native.exchange` 下注册 `OkxSession`
pub fn register(parent: &Bound<'_, PyModule>) -> PyResult<()> {
    parent.add_class::<PyOkxSession>()
}

// ═══════════════════════════════════════════════════════════════════════════
// 测试
// ═══════════════════════════════════════════════════════════════════════════

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ability::session::CapabilitySet;
    use crate::types::{ExchangeId, RateLimitConfig as RustRate, ReconnectConfig as RustReconnect};
    use rust_decimal_macros::dec;
    use std::time::Duration;

    /// 测试用 OKX testnet 配置(带 passphrase)
    ///
    /// 直接构造 `PyExchangeConfig { inner: ... }`,inner 字段是 `pub`。
    fn test_config() -> PyExchangeConfig {
        PyExchangeConfig {
            inner: crate::types::ExchangeConfig {
                exchange_id: ExchangeId::Okx,
                api_key: "test_key".into(),
                api_secret: "test_secret".into(),
                passphrase: Some("test_pass".into()),
                testnet: true,
                rest_base_url: "https://www.okx.com".into(),
                ws_url: "wss://wspap.okx.com:8443/ws/v5/public?brokerId=9999".into(),
                rate_limit: RustRate {
                    requests_per_second: 20,
                    orders_per_minute: 60,
                    ws_messages_per_second: 50,
                },
                reconnect: RustReconnect {
                    max_retries: 1,
                    initial_backoff: Duration::from_millis(10),
                    max_backoff: Duration::from_millis(100),
                    backoff_multiplier: 2.0,
                    circuit_breaker_threshold: 1,
                    circuit_breaker_reset: Duration::from_secs(60),
                },
                proxy: None,
            },
        }
    }

    /// 构造 + `__repr__` 不泄漏 + 交易所 ID 正确 + 事件流单次配发
    #[test]
    fn okx_session_construct_and_repr() {
        let sess = PyOkxSession::new(test_config()).unwrap();
        let r = sess.__repr__();
        assert!(r.contains("OkxSession"), "got: {r}");
        // 关键:__repr__ 不含 api_secret / api_key
        assert!(!r.contains("test_secret"), "repr leaked secret: {r}");
        assert!(!r.contains("test_key"), "repr leaked key: {r}");
        assert_eq!(sess.exchange_id(), "okx");
        // 事件流未取前为空;session 层单次配发语义成立
        assert!(sess.event_rx.is_none());
        assert!(sess.session.take_event_rx().is_some());
        assert!(sess.session.take_event_rx().is_none());
    }

    /// 四域面可达：会话身份 + OKX 第二批前不披露任何能力位
    #[test]
    fn okx_session_capabilities_not_disclosed_before_second_batch() {
        let sess = PyOkxSession::new(test_config()).unwrap();
        assert!(matches!(sess.session.exchange(), ExchangeId::Okx));
        let caps: CapabilitySet = sess.session.capabilities();
        assert!(!caps.user_events, "第二批前 OKX 不披露回报流");
        assert!(!caps.account_view, "第二批前 OKX 不披露 account_view");
    }

    /// 限价单 dict 解析正确(OKX symbol 格式 `BTC-USDT`)
    #[test]
    fn dict_to_order_limit_full() {
        Python::attach(|py| {
            let d = PyDict::new(py);
            d.set_item("symbol", "BTC-USDT").unwrap();
            d.set_item("side", "buy").unwrap();
            d.set_item("type", "limit").unwrap();
            d.set_item("quantity", "0.1").unwrap();
            d.set_item("price", "50000").unwrap();
            d.set_item("tif", "GTC").unwrap();
            d.set_item("client_order_id", "00000000-0000-0000-0000-000000000001")
                .unwrap();
            let spec = dict_to_order_spec(&d).unwrap();
            assert_eq!(spec.symbol, RustSymbol::new("BTC-USDT"));
            assert_eq!(spec.side, RustSide::Buy);
            assert!(matches!(spec.order_type, RustOrderType::Limit));
            assert_eq!(spec.quantity, dec!(0.1));
            assert_eq!(spec.price, Some(dec!(50000)));
            assert_eq!(spec.time_in_force, Some(RustTif::Gtc));
            assert_eq!(
                spec.client_order_id.0.to_string(),
                "00000000-0000-0000-0000-000000000001"
            );
        });
    }

    /// 市价单 dict 不需要 price,带 price 会报错
    #[test]
    fn dict_to_order_market_no_price() {
        Python::attach(|py| {
            let d = PyDict::new(py);
            d.set_item("symbol", "ETH-USDT").unwrap();
            d.set_item("side", "sell").unwrap();
            d.set_item("type", "market").unwrap();
            d.set_item("quantity", "1.5").unwrap();
            d.set_item("tif", "IOC").unwrap();
            let spec = dict_to_order_spec(&d).unwrap();
            assert!(matches!(spec.order_type, RustOrderType::Market));
            assert!(spec.price.is_none());
            // client_order_id 自动生成（UUID v7，语义同旧面）
            assert_ne!(spec.client_order_id.0, uuid::Uuid::nil());
        });
    }

    /// OKX 不支持 stop_loss / stop_limit → PyValueError
    #[test]
    fn dict_to_order_unsupported_type_raises() {
        Python::attach(|py| {
            let d = PyDict::new(py);
            d.set_item("symbol", "BTC-USDT").unwrap();
            d.set_item("side", "buy").unwrap();
            d.set_item("type", "stop_loss").unwrap();
            d.set_item("quantity", "0.1").unwrap();
            d.set_item("price", "50000").unwrap();
            d.set_item("tif", "GTC").unwrap();
            let err = dict_to_order_spec(&d).unwrap_err();
            assert!(err.is_instance_of::<PyValueError>(py));
            assert!(err.to_string().contains("OKX unsupported order type"));
        });
    }

    /// 限价单缺 price → PyKeyError
    #[test]
    fn dict_to_order_limit_missing_price_raises() {
        Python::attach(|py| {
            let d = PyDict::new(py);
            d.set_item("symbol", "BTC-USDT").unwrap();
            d.set_item("side", "buy").unwrap();
            d.set_item("type", "limit").unwrap();
            d.set_item("quantity", "0.1").unwrap();
            d.set_item("tif", "GTC").unwrap();
            let err = dict_to_order_spec(&d).unwrap_err();
            assert!(err.is_instance_of::<PyKeyError>(py));
        });
    }

    /// 非法 side 字符串 → PyValueError
    #[test]
    fn dict_to_order_invalid_side_raises() {
        Python::attach(|py| {
            let d = PyDict::new(py);
            d.set_item("symbol", "BTC-USDT").unwrap();
            d.set_item("side", "XXX").unwrap();
            d.set_item("type", "market").unwrap();
            d.set_item("quantity", "0.1").unwrap();
            d.set_item("tif", "GTC").unwrap();
            let err = dict_to_order_spec(&d).unwrap_err();
            assert!(err.is_instance_of::<PyValueError>(py));
        });
    }

    /// 缺必填字段 → PyKeyError
    #[test]
    fn dict_to_order_missing_required_field_raises() {
        Python::attach(|py| {
            let d = PyDict::new(py);
            d.set_item("symbol", "BTC-USDT").unwrap();
            d.set_item("side", "buy").unwrap();
            // 缺 type / quantity / tif
            let err = dict_to_order_spec(&d).unwrap_err();
            assert!(err.is_instance_of::<PyKeyError>(py));
            assert!(err.to_string().contains("missing 'type'"));
        });
    }

    /// meta 保留旧面类型校验，内容丢弃（OrderSpec 无 meta 字段）
    #[test]
    fn dict_to_order_meta_validated_but_dropped() {
        Python::attach(|py| {
            let d = PyDict::new(py);
            for (k, v) in [
                ("symbol", "BTC-USDT"),
                ("side", "buy"),
                ("type", "limit"),
                ("quantity", "0.1"),
                ("price", "50000"),
                ("tif", "GTC"),
            ] {
                d.set_item(k, v).unwrap();
            }
            // 合法 meta：通过校验，内容不进入 spec
            let meta = PyDict::new(py);
            meta.set_item("tag", "v1").unwrap();
            d.set_item("meta", meta).unwrap();
            let spec = dict_to_order_spec(&d).unwrap();
            assert!(matches!(spec.order_type, RustOrderType::Limit));

            // 非法 meta（值非 str）：保持旧面报错行为
            let d2 = PyDict::new(py);
            for (k, v) in [
                ("symbol", "BTC-USDT"),
                ("side", "buy"),
                ("type", "limit"),
                ("quantity", "0.1"),
                ("price", "50000"),
                ("tif", "GTC"),
            ] {
                d2.set_item(k, v).unwrap();
            }
            let meta2 = PyDict::new(py);
            meta2.set_item("bad", 123).unwrap();
            d2.set_item("meta", meta2).unwrap();
            assert!(dict_to_order_spec(&d2).is_err());
        });
    }

    /// `parse_order_id` 合法 UUID → 成功
    #[test]
    fn parse_order_id_valid_uuid() {
        let oid = parse_order_id("00000000-0000-0000-0000-000000000009").unwrap();
        assert_eq!(oid.0.to_string(), "00000000-0000-0000-0000-000000000009");
    }

    /// `parse_order_id` 非法字符串 → PyValueError
    #[test]
    fn parse_order_id_invalid_str_raises() {
        Python::attach(|py| {
            let err = parse_order_id("not-a-uuid").unwrap_err();
            assert!(err.is_instance_of::<PyValueError>(py));
        });
    }

    /// `parse_side` 大小写不敏感
    #[test]
    fn parse_side_case_insensitive() {
        assert_eq!(parse_side("buy").unwrap(), RustSide::Buy);
        assert_eq!(parse_side("BUY").unwrap(), RustSide::Buy);
        assert_eq!(parse_side("Sell").unwrap(), RustSide::Sell);
        assert!(parse_side("xxx").is_err());
    }

    /// `parse_tif` 大小写不敏感
    #[test]
    fn parse_tif_case_insensitive() {
        assert_eq!(parse_tif("GTC").unwrap(), RustTif::Gtc);
        assert_eq!(parse_tif("ioc").unwrap(), RustTif::Ioc);
        assert!(parse_tif("GTD").is_err());
    }

    /// `parse_margin_type` 大小写不敏感
    #[test]
    fn parse_margin_type_case_insensitive() {
        assert_eq!(
            parse_margin_type("isolated").unwrap(),
            RustMarginType::Isolated
        );
        assert_eq!(parse_margin_type("Cross").unwrap(), RustMarginType::Cross);
        assert!(parse_margin_type("xxx").is_err());
    }

    /// `py_to_decimal` 通过 Python 路径精度无损
    #[test]
    fn py_to_decimal_via_python() {
        Python::attach(|py| {
            let d = py
                .import("decimal")
                .unwrap()
                .call_method1("Decimal", ("0.1",))
                .unwrap();
            let v = py_to_decimal(&d).unwrap();
            assert_eq!(v, dec!(0.1));
        });
    }

    /// `py_to_decimal` 无效字符串 → PyValueError
    #[test]
    fn py_to_decimal_invalid_raises() {
        Python::attach(|py| {
            let none = py.None().into_bound(py);
            let err = py_to_decimal(&none).unwrap_err();
            assert!(err.is_instance_of::<PyValueError>(py));
        });
    }

    /// `register` 函数签名稳定；类名注册为 OkxSession
    #[test]
    fn register_signature() {
        let _f: fn(&Bound<'_, PyModule>) -> PyResult<()> = register;
        Python::attach(|py| {
            let m = pyo3::types::PyModule::new(py, "axon_quant.exchange").unwrap();
            register(&m).unwrap();
            let cls = m.getattr("OkxSession").unwrap();
            assert_eq!(
                cls.getattr("__name__")
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                "OkxSession"
            );
        });
    }

    /// take_event_rx_json 首次从 session 单次配发，之后缓存服务
    #[test]
    fn take_event_rx_json_single_dispatch() {
        Python::attach(|py| {
            let py_sess = Py::new(py, PyOkxSession::new(test_config()).unwrap()).unwrap();
            let b = py_sess.bind(py);
            let first = PyOkxSession::take_event_rx_json(b.borrow_mut(), py)
                .unwrap()
                .expect("first dispatch must return list");
            assert!(first.extract::<Vec<String>>().unwrap().is_empty());
            let second = PyOkxSession::take_event_rx_json(b.borrow_mut(), py)
                .unwrap()
                .expect("cached receiver keeps serving");
            assert!(second.extract::<Vec<String>>().unwrap().is_empty());
        });
    }
}
