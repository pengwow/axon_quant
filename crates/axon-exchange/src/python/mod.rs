//! axon-exchange Python 绑定模块(Stage 5)
//!
//! 子模块:
//! - [`error`][]: `ExchangeError` → `PyExchangeError(PyException)`(避免 cargo 循环)
//! - [`config`][]: `ExchangeConfig` / `ExchangeId` / `RateLimitConfig` / `ReconnectConfig`
//! - [`binance`][]: `BinanceSession` 暴露(委托 ability 四域, sync `block_on` 包装)
//! - [`okx`][]: `OkxSession` 暴露(委托 ability 四域, sync `block_on` 包装)
//! - [`lifecycle`][]: `OrderLifecycleManager`
//! - [`rate_limiter`][]: `TokenBucketRateLimiter` 状态读取
//!
//! 本模块另挂: `CapabilitySet`(能力披露只读展示)、`create_session(name, config)`
//! provider 工厂、旧名兼容 alias(`BinanceAdapter` / `OkxAdapter` → Session 类,
//! 供 QuantCell 平滑过渡, M0 收口后下个版本删)。
//!
//! 设计约束:
//! - `ExchangeError` 继承 builtin `PyException` 而非 `AxonError`,避免
//!   `axon-exchange` 反向依赖 `axon-python` 造成 cargo 循环
//!   (同 backtest / risk / oms,详见 design spec §3.1.6)。
//! - 异步 API 在 Rust 端用 `tokio::runtime::Runtime::block_on` 同步包装,
//!   Python 端不需要 asyncio(简化调用模型)。
//! - `api_secret` **不**暴露到 `__repr__`,避免日志泄漏。

#![cfg(feature = "python")]

pub mod binance;
pub mod config;
pub mod error;
pub mod lifecycle;
pub mod okx;
pub mod rate_limiter;

use crate::ability::provider_for;
use crate::python::config::PyExchangeConfig;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;

/// i64 毫秒 → rfc3339 字符串（py 旧 schema 保形：Ticker/Depth 的 timestamp 键
/// 历史输出就是 rfc3339 字符串；非法毫秒回退 epoch）。
pub(crate) fn ms_to_rfc3339(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339()
}

/// 能力披露集：session 面按位上报当前承诺的能力（py 只读展示）。
///
/// M0 阶段位语义与 `ability::session::CapabilitySet` 一一对应，后续批次
/// 补能力位时只改 session 层，本类保持字段冻结（新增位 = 加字段）。
#[pyclass(frozen, name = "CapabilitySet", module = "axon_quant._native.exchange")]
pub struct PyCapabilitySet {
    #[pyo3(get)]
    pub user_events: bool,
    #[pyo3(get)]
    pub amend: bool,
    #[pyo3(get)]
    pub cancel_batch: bool,
    #[pyo3(get)]
    pub cancel_all: bool,
    #[pyo3(get)]
    pub fetch_order: bool,
    #[pyo3(get)]
    pub order_book: bool,
    #[pyo3(get)]
    pub mark_price_stream: bool,
    #[pyo3(get)]
    pub derivatives_data: bool,
    #[pyo3(get)]
    pub account_view: bool,
}

/// 满足 clippy::new_without_default：无参 new 即全 false 基线，Default 委托同值
impl Default for PyCapabilitySet {
    fn default() -> Self {
        Self::new()
    }
}

#[pymethods]
impl PyCapabilitySet {
    /// 无参构造：全 false（未披露任何能力的基线形态）。
    #[new]
    pub const fn new() -> Self {
        Self {
            user_events: false,
            amend: false,
            cancel_batch: false,
            cancel_all: false,
            fetch_order: false,
            order_book: false,
            mark_price_stream: false,
            derivatives_data: false,
            account_view: false,
        }
    }
    fn __repr__(&self) -> String {
        let mut on: Vec<&str> = Vec::new();
        if self.user_events {
            on.push("user_events");
        }
        if self.amend {
            on.push("amend");
        }
        if self.cancel_batch {
            on.push("cancel_batch");
        }
        if self.cancel_all {
            on.push("cancel_all");
        }
        if self.fetch_order {
            on.push("fetch_order");
        }
        if self.order_book {
            on.push("order_book");
        }
        if self.mark_price_stream {
            on.push("mark_price_stream");
        }
        if self.derivatives_data {
            on.push("derivatives_data");
        }
        if self.account_view {
            on.push("account_view");
        }
        if on.is_empty() {
            "CapabilitySet(<none disclosed>)".to_string()
        } else {
            format!("CapabilitySet({})", on.join(", "))
        }
    }
}

/// provider 工厂：按注册名构造品牌 Session（`"binance"` / `"okx"`，大小写不敏感）。
///
/// 注册名校验走 `ability::provider_for` 同一注册表（未来新交易所只需在该表
/// 补一行 match arm，这里同步加一个分支）。
#[pyfunction]
pub fn create_session(
    py: Python<'_>,
    name: &str,
    config: PyExchangeConfig,
) -> PyResult<pyo3::Py<PyAny>> {
    let key = name.trim().to_ascii_lowercase();
    if let Err(e) = provider_for(&key) {
        return Err(PyValueError::new_err(e.to_string()));
    }
    match key.as_str() {
        "binance" => Ok(Py::new(py, binance::PyBinanceSession::new(config)?)?.into_any()),
        "okx" => Ok(Py::new(py, okx::PyOkxSession::new(config)?)?.into_any()),
        // provider_for 已挡掉未知名，此处只是穷尽性兜底
        _ => Err(PyValueError::new_err(format!(
            "no provider registered for '{key}'"
        ))),
    }
}

/// 把 `exchange` 子模块注册到父模块(`_native`)下。
///
/// 与 Stage 1-4 保持一致:不嵌套 `add_submodule`,所有 pyclass 扁平
/// 注册到 `parent`(`_native.exchange`),cdylib 模式下 Python 端
/// 仅可通过属性访问(`from axon_quant._native.exchange import BinanceSession`)。
pub fn register_module(parent: &Bound<'_, PyModule>) -> PyResult<()> {
    error::register(parent)?;
    config::register(parent)?;
    binance::register(parent)?;
    okx::register(parent)?;
    lifecycle::register(parent)?;
    rate_limiter::register(parent)?;
    parent.add_class::<PyCapabilitySet>()?;
    parent.add_function(wrap_pyfunction!(create_session, parent)?)?;
    // 旧名 alias：spec §4.6 允许破坏,但 QuantCell 同包先给一个 alias 窗口
    //（QuantCell 平滑期兼容导出,迁移收口后下个版本删）
    parent.add("BinanceAdapter", parent.getattr("BinanceSession")?)?;
    parent.add("OkxAdapter", parent.getattr("OkxSession")?)?;
    Ok(())
}
