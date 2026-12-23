//! axon-worker Python 绑定
//!
//! 暴露：
//! - `BacktestRunner`：Rust 原生回测编排器（构造 + 注册策略 + run）
//! - `Kernel`：统一交易内核的薄包装（M2），结果与 `BacktestRunner` 等价
//! - `BacktestResult`：回测结果 DTO
//! - `LiveRecovery` + `read_manifest` / `reconcile` / `resume_guard`：崩溃恢复
//!   三原语（journal 重演恢复 OMS / 三路对账 / 恢复门禁）
//!
//! `run()` 内部用 tokio runtime `block_on` 执行 async 回测循环，
//! bars 从 Python `list[dict]` 构造（每根 bar 含 timestamp/open/high/low/close/volume）。

#![cfg(feature = "python")]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList, PyTuple};
use rust_decimal::Decimal;
use rust_decimal::prelude::FromPrimitive;

use crate::risk_check::EventRiskLimits;
use axon_backtest::engine::EffectiveMarginSpec;
use axon_backtest::margin::{Bracket, LiquidateReason, LiquidationEvent, MarginMode, MarginSpec};
use axon_core::OrderAction;
use axon_core::market::bar::Bar;
use axon_core::portfolio::{FillRecord, TradeRecord};
use axon_core::time::Timestamp;
use axon_core::types::{FutureInstrument, Instrument, Price, Quantity, SwapSettle, Symbol};
use axon_exchange::ability::session::ExchangeSession;
use axon_exchange::python::config::PyExchangeConfig;
use axon_exchange::session::binance::BinanceSession;
use axon_exchange::session::okx::OkxSession;
use axon_exchange::types::ExchangeId;
use axon_kernel::{
    BacktestSink, BookSnapshot, FillEventView, HostCtx, InferenceBackend, InstrumentMode, Journal,
    Kernel, KernelConfig, KernelResult, OrderEventView, ProgressCb, QuoteEvent, RLStrategyHost,
    RunManifest, StrategyHost, TradeEvent, build_frames_with_registry,
};
use axon_oms::AccountingMode;
use axon_risk::config::RiskConfig;
use axon_rl::{
    Action, ActionSpace, ContinuousActionSpace, FeatureConfig, ObservationSpec, RunningStats,
};
use axon_strategy::impl_::PythonStrategyImpl;
use axon_strategy::python::PyRuleStrategyImpl;
use axon_strategy::trait_::Strategy;

use crate::LiveSink;
use crate::backtest::{BacktestResult, BacktestRunner};
use crate::kernel_host::BarContextSim;
use crate::live_driver::{ExistingPositions, LiveDriver};
use crate::paper_driver::PaperDriver;
use crate::python_logging::{_emit_test_info_event, install_rust_logging, set_rust_log_level};
use crate::reconcile::{
    LocalSnapshot, ReconcileConfig, ReconcileReport, VenueSnapshot, reconcile as reconcile_impl,
    resume_guard as resume_guard_impl,
};

/// Python 端 BacktestResult（DTO，纯数据）
///
/// 字段与 `axon_backtest::RunResult`（Python 暴露的 `RunResult`）对齐，
/// 宿主应用可复用 `_convert_backtest_result` 的读取契约。
#[pyclass(name = "BacktestResult", module = "axon_worker", skip_from_py_object)]
#[derive(Clone, Debug)]
pub struct PyBacktestResult {
    #[pyo3(get)]
    pub events_processed: u64,
    #[pyo3(get)]
    pub orders_accepted: u64,
    #[pyo3(get)]
    pub orders_rejected: u64,
    #[pyo3(get)]
    pub orders_rejected_by_reason: BTreeMap<String, u64>,
    #[pyo3(get)]
    pub orders_cancelled: u64,
    #[pyo3(get)]
    pub orders_modified: u64,
    #[pyo3(get)]
    pub fills: u64,
    #[pyo3(get)]
    pub total_pnl: f64,
    #[pyo3(get)]
    pub max_drawdown: f64,
    #[pyo3(get)]
    pub max_drawdown_pct: f64,
    #[pyo3(get)]
    pub nav_peak: f64,
    #[pyo3(get)]
    pub final_nav: f64,
    #[pyo3(get)]
    pub total_fees: f64,
    #[pyo3(get)]
    pub total_funding_pnl: f64,
    #[pyo3(get)]
    pub win_rate: f64,
    #[pyo3(get)]
    pub sharpe_ratio: f64,
    #[pyo3(get)]
    pub duration_secs: f64,
    #[pyo3(get)]
    pub final_time_ns: i64,
    #[pyo3(get)]
    pub rebalances_triggered: u64,
    #[pyo3(get)]
    pub n_bars: u64,
    #[pyo3(get)]
    pub n_strategies: u32,
    /// 每 bar 末 NAV 曲线（`[(timestamp_ns, nav), ...]`）
    #[pyo3(get)]
    pub bar_nav_curve: Vec<(i64, f64)>,
    /// 每 bar 末 balance 存款曲线（`[(timestamp_ns, balance), ...]`）
    #[pyo3(get)]
    pub bar_balance_curve: Vec<(i64, f64)>,
    /// 稀疏 NAV 曲线（`[(timestamp_ns, nav), ...]`）
    #[pyo3(get)]
    pub equity_curve: Vec<(i64, f64)>,
    /// round-trip 交易记录（自定义 getter → list[dict]）
    pub trades: Vec<TradeRecord>,
    /// 每笔 fill 明细（自定义 getter → list[dict]）
    pub fills_detail: Vec<FillRecord>,
    /// 终态持仓（自定义 getter → dict[tuple, float]）
    pub final_positions: Vec<(Instrument, f64)>,
    /// 强平事件时间线（自定义 getter → list[dict]）
    pub liquidation_events: Vec<LiquidationEvent>,
    /// 穿仓兜底累计额（保险基金语义）
    #[pyo3(get)]
    pub insurance_fund_loss: f64,
    /// 判定价口径（v1 固定 `"close"`）
    #[pyo3(get)]
    pub price_basis: String,
    /// 是否启用保证金账务
    #[pyo3(get)]
    pub margin_applied: bool,
    /// 实际生效的每品种规格（自定义 getter → list[dict]）
    pub margin_specs_effective: Vec<EffectiveMarginSpec>,
    /// 强平事件条数
    #[pyo3(get)]
    pub liquidation_count: u32,
    /// 因可用保证金不足而被缩量的开仓次数
    #[pyo3(get)]
    pub shortfall_count: u32,
    /// 数据质量：OHLC 非法被拒收的 bar 数（0 = 输入干净）
    #[pyo3(get)]
    pub quality_ohlc_rejected: u64,
    /// 数据质量：负成交量 tick 被夹紧丢弃的数量
    #[pyo3(get)]
    pub quality_invalid_qty_dropped: u64,
    /// 数据质量：越过去重水位线、无法判重而放行的迟到 bar 数
    #[pyo3(get)]
    pub quality_duplicates_missed: u64,
    /// 引擎直接产出的统一 ID 持仓快照；旧结果为空时使用结构化持仓。
    positions_by_instrument_id: HashMap<String, f64>,
    /// 到期期货扩展账务；旧市场为 None。
    futures_report: Option<axon_backtest::future::FutureReport>,
}

impl From<&BacktestResult> for PyBacktestResult {
    fn from(r: &BacktestResult) -> Self {
        Self {
            events_processed: r.events_processed,
            orders_accepted: r.orders_accepted,
            orders_rejected: r.orders_rejected,
            orders_rejected_by_reason: r.orders_rejected_by_reason.clone(),
            orders_cancelled: r.orders_cancelled,
            orders_modified: r.orders_modified,
            fills: r.fills,
            total_pnl: r.total_pnl,
            max_drawdown: r.max_drawdown,
            max_drawdown_pct: r.max_drawdown_pct,
            nav_peak: r.nav_peak,
            final_nav: r.final_nav,
            total_fees: r.total_fees,
            total_funding_pnl: r.total_funding_pnl,
            win_rate: r.win_rate,
            sharpe_ratio: r.sharpe_ratio,
            duration_secs: r.duration_secs,
            final_time_ns: r.final_time_ns,
            rebalances_triggered: r.rebalances_triggered,
            n_bars: r.n_bars,
            n_strategies: r.n_strategies,
            bar_nav_curve: r
                .bar_nav_curve
                .iter()
                .map(|(ts, nav)| (ts.nanos, *nav))
                .collect(),
            bar_balance_curve: r
                .bar_balance_curve
                .iter()
                .map(|(ts, bal)| (ts.nanos, *bal))
                .collect(),
            equity_curve: r
                .equity_curve
                .iter()
                .map(|(ts, nav)| (ts.nanos, *nav))
                .collect(),
            trades: r.trades.clone(),
            fills_detail: r.fills_detail.clone(),
            final_positions: r.final_positions.clone(),
            liquidation_events: r.liquidation_events.clone(),
            insurance_fund_loss: r.insurance_fund_loss,
            price_basis: r.price_basis.clone(),
            margin_applied: r.margin_applied,
            margin_specs_effective: r.margin_specs_effective.clone(),
            liquidation_count: r.liquidation_count,
            shortfall_count: r.shortfall_count,
            // `BacktestResult`（旧路径）不携带数据质量计数：与「输入干净」的
            // 默认报告一致，保持字段可读（全 0）。
            quality_ohlc_rejected: 0,
            quality_invalid_qty_dropped: 0,
            quality_duplicates_missed: 0,
            positions_by_instrument_id: r.positions_by_instrument_id.clone(),
            futures_report: None,
        }
    }
}

impl PyBacktestResult {
    fn from_runner(r: &BacktestResult) -> Self {
        r.into()
    }

    /// 从内核 `KernelResult` 构造（字段口径与 `BacktestResult` 一致）
    ///
    /// `n_bars` 取内核已处理帧数（= 网格长度），与 `BacktestRunner` 的 `grid_len` 同源；
    /// `duration_secs` 用内核自己的墙钟（引擎 `run()` 内部的 `duration` 只覆盖收尾瞬间）。
    fn from_kernel(
        r: &KernelResult,
        n_strategies: u32,
        _registry: &axon_kernel::InstrumentRegistry,
        futures_report: Option<axon_backtest::future::FutureReport>,
    ) -> Self {
        let run = &r.run;
        Self {
            events_processed: run.events_processed,
            orders_accepted: run.orders_accepted,
            orders_rejected: run.orders_rejected,
            orders_rejected_by_reason: run.orders_rejected_by_reason.clone(),
            orders_cancelled: run.orders_cancelled,
            orders_modified: run.orders_modified,
            fills: run.fills,
            total_pnl: run.total_pnl,
            max_drawdown: run.max_drawdown,
            max_drawdown_pct: run.max_drawdown_pct,
            nav_peak: run.nav_peak,
            final_nav: run.final_nav,
            total_fees: run.total_fees,
            total_funding_pnl: run.total_funding_pnl,
            win_rate: run.win_rate,
            sharpe_ratio: run.sharpe_ratio,
            duration_secs: r.duration.as_secs_f64(),
            final_time_ns: run.final_time.nanos,
            rebalances_triggered: run.rebalances_triggered,
            n_bars: r.bars_processed,
            n_strategies,
            bar_nav_curve: run
                .bar_nav_curve
                .iter()
                .map(|(ts, nav)| (ts.nanos, *nav))
                .collect(),
            bar_balance_curve: run
                .bar_balance_curve
                .iter()
                .map(|(ts, bal)| (ts.nanos, *bal))
                .collect(),
            equity_curve: run
                .equity_curve
                .iter()
                .map(|(ts, nav)| (ts.nanos, *nav))
                .collect(),
            trades: run.trades.clone(),
            fills_detail: run.fills_detail.clone(),
            final_positions: run
                .positions
                .iter()
                .map(|(inst, qty)| (inst.clone(), *qty))
                .collect(),
            liquidation_events: run.liquidation_events.clone(),
            insurance_fund_loss: run.insurance_fund_loss,
            price_basis: run.price_basis.clone(),
            margin_applied: run.margin_applied,
            margin_specs_effective: run.margin_specs_effective.clone(),
            liquidation_count: run.liquidation_count,
            shortfall_count: run.shortfall_count,
            quality_ohlc_rejected: r.quality.ohlc_rejected,
            quality_invalid_qty_dropped: r.quality.invalid_qty_dropped,
            quality_duplicates_missed: r.quality.duplicates_missed,
            positions_by_instrument_id: run.positions_by_instrument_id.clone(),
            futures_report,
        }
    }

    fn result_instrument_id(&self, instrument: &Instrument) -> String {
        instrument_symbol(instrument)
    }
}

#[pymethods]
impl PyBacktestResult {
    /// 完整交易记录（`list[dict]`，字段与 Python 端 `RunResult.trades` 一致）
    #[getter]
    fn trades<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        let list = PyList::empty(py);
        for tr in &self.trades {
            let d = PyDict::new(py);
            d.set_item("timestamp_ns", tr.trade.timestamp.nanos)?;
            d.set_item("price", tr.trade.price.as_f64())?;
            d.set_item("quantity", tr.trade.quantity.as_f64())?;
            d.set_item("buyer_order_id", tr.trade.buyer_order_id)?;
            d.set_item("seller_order_id", tr.trade.seller_order_id)?;
            d.set_item("realized_pnl", tr.realized_pnl as f64 / 1e6)?;
            d.set_item("commission", tr.commission as f64 / 1e6)?;
            d.set_item("net_quantity", tr.net_quantity as f64 / 1e6)?;
            d.set_item("entry_price", tr.entry_price as f64 / 1e6)?;
            d.set_item("entry_time_ns", tr.entry_time_ns)?;
            // 结构化 instrument 保留给需要 spot/swap 规格的消费者；统一身份另列。
            d.set_item("instrument", instrument_to_tuple(py, &tr.instrument)?)?;
            d.set_item("instrument_id", tr.effective_instrument_id())?;
            // fill 关联：开仓 fill id 列表（同向加仓多条）与触发平仓的 fill id
            d.set_item("entry_fill_ids", tr.entry_fill_ids.clone())?;
            d.set_item("exit_fill_ids", tr.exit_fill_ids.clone())?;
            list.append(d)?;
        }
        Ok(list)
    }

    /// 每笔 fill 明细（`list[dict]`）
    #[getter]
    fn fills_detail<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        let list = PyList::empty(py);
        for fr in &self.fills_detail {
            let item = fill_record_dict(py, fr)?;
            item.set_item("instrument_id", fr.effective_instrument_id())?;
            list.append(item)?;
        }
        Ok(list)
    }

    /// 到期期货扩展报告；旧市场返回 None。
    #[getter]
    fn futures(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        self.futures_report
            .as_ref()
            .map(|report| {
                let value = serde_json::to_value(report).map_err(|e| {
                    pyo3::exceptions::PyRuntimeError::new_err(format!("序列化期货报告失败: {e}"))
                })?;
                json_value_to_python(py, &value)
            })
            .transpose()
    }

    /// 终态持仓快照：`dict[instrument_id, float]`。
    #[getter]
    fn final_positions<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let d = PyDict::new(py);
        if !self.positions_by_instrument_id.is_empty() {
            for (instrument_id, qty) in &self.positions_by_instrument_id {
                d.set_item(instrument_id, *qty)?;
            }
            return Ok(d);
        }
        for (inst, qty) in &self.final_positions {
            d.set_item(self.result_instrument_id(inst), *qty)?;
        }
        Ok(d)
    }

    /// 强平事件时间线（`list[dict]`，未启用保证金时为空列表）
    #[getter]
    fn liquidation_events<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        let list = PyList::empty(py);
        for e in &self.liquidation_events {
            let d = PyDict::new(py);
            d.set_item("timestamp_ns", e.timestamp_ns)?;
            d.set_item(
                "instrument_id",
                e.instrument_id.as_deref().unwrap_or(&e.symbol),
            )?;
            d.set_item(
                "margin_mode",
                match e.margin_mode {
                    MarginMode::Isolated => "isolated",
                    MarginMode::Cross => "cross",
                },
            )?;
            d.set_item("tier_from", e.tier_from)?;
            d.set_item("tier_to", e.tier_to)?;
            d.set_item("reduced_qty", e.reduced_qty)?;
            d.set_item("price", e.price)?;
            d.set_item("fee", e.fee)?;
            d.set_item(
                "reason",
                match e.reason {
                    LiquidateReason::Partial => "partial",
                    LiquidateReason::Depleted => "depleted",
                },
            )?;
            d.set_item("price_basis", e.price_basis)?;
            list.append(d)?;
        }
        Ok(list)
    }

    /// 实际生效的保证金规格（`list[dict]`，未启用保证金时为空列表）
    ///
    /// 字段名与前端契约一致：symbol / leverage / margin_mode / bracket_source。
    #[getter]
    fn margin_specs_effective<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        let list = PyList::empty(py);
        for s in &self.margin_specs_effective {
            let d = PyDict::new(py);
            d.set_item(
                "instrument_id",
                s.instrument_id.as_deref().unwrap_or(&s.symbol),
            )?;
            d.set_item("leverage", s.leverage)?;
            d.set_item("margin_mode", &s.margin_mode)?;
            d.set_item("bracket_source", &s.bracket_source)?;
            list.append(d)?;
        }
        Ok(list)
    }

    pub fn __repr__(&self) -> String {
        format!(
            "BacktestResult(bars={}, strategies={}, fills={}, final_nav={:.2}, pnl={:.2})",
            self.n_bars, self.n_strategies, self.fills, self.final_nav, self.total_pnl
        )
    }
}

/// 为新 Python 入口构建严格的统一 ID 注册表。
///
/// 完整 `SYMBOL.VENUE` 必须能解析出当前市场的 Instrument 规格；未知股票/
/// 期货等直接报错。这里不接受 `Instrument::from_symbol` 的 default 兜底。
fn build_python_registry(
    instrument_ids: impl IntoIterator<Item = impl AsRef<str>>,
    mode: &InstrumentMode,
) -> PyResult<axon_kernel::InstrumentRegistry> {
    build_python_registry_with_futures(instrument_ids, mode, None)
}

/// 构造显式注册表；Future 必须按完整 ID 提供各自的官方合约规格。
fn build_python_registry_with_futures(
    instrument_ids: impl IntoIterator<Item = impl AsRef<str>>,
    mode: &InstrumentMode,
    future_specs: Option<&BTreeMap<String, FutureInstrument>>,
) -> PyResult<axon_kernel::InstrumentRegistry> {
    let mut registry = axon_kernel::InstrumentRegistry::new();
    for id in instrument_ids {
        let id = id.as_ref();
        if let Some(spec) = future_specs.and_then(|specs| specs.get(id)) {
            registry
                .register_instrument(id, Instrument::Future(spec.clone()), spec.symbol.as_str())
                .map_err(|e| {
                    pyo3::exceptions::PyValueError::new_err(format!(
                        "无法注册 instrument_id {id}: {e}"
                    ))
                })?;
            continue;
        }
        if future_specs.is_some() && id.ends_with(".CFFEX") {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "{id} 缺少 future_specs；禁止根据合约年月猜测乘数或最后交易日"
            )));
        }
        registry
            .resolve_and_register(id, mode.clone())
            .map_err(|e| {
                pyo3::exceptions::PyValueError::new_err(format!("无法注册 instrument_id {id}: {e}"))
            })?;
    }
    Ok(registry)
}

/// 把 serde JSON 递归转成 Python 基础对象，避免为报告引入 pythonize 依赖。
fn json_value_to_python(py: Python<'_>, value: &serde_json::Value) -> PyResult<Py<PyAny>> {
    match value {
        serde_json::Value::Null => Ok(py.None()),
        serde_json::Value::Bool(value) => {
            Ok(value.into_pyobject(py)?.to_owned().unbind().into_any())
        }
        serde_json::Value::Number(value) => {
            if let Some(value) = value.as_f64() {
                Ok(value.into_pyobject(py)?.unbind().into_any())
            } else {
                Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "期货报告数字无法转换: {value}"
                )))
            }
        }
        serde_json::Value::String(value) => Ok(value.into_pyobject(py)?.unbind().into_any()),
        serde_json::Value::Array(values) => {
            let list = PyList::empty(py);
            for item in values {
                list.append(json_value_to_python(py, item)?)?;
            }
            Ok(list.unbind().into_any())
        }
        serde_json::Value::Object(values) => {
            let dict = PyDict::new(py);
            for (key, item) in values {
                dict.set_item(key, json_value_to_python(py, item)?)?;
            }
            Ok(dict.unbind().into_any())
        }
    }
}

/// 解析 IF 固定保证金/费率；缺省字段只用于显式传入部分配置时的兼容默认值，
/// QuantCell API 会要求完整字段并展示这些是固定假设。
fn parse_future_account_config(
    value: Option<&Bound<'_, PyDict>>,
) -> PyResult<Option<axon_backtest::future::FutureAccountConfig>> {
    let Some(d) = value else {
        return Ok(None);
    };
    let default = axon_backtest::future::FutureAccountConfig::default();
    let get = |name: &str, fallback: f64| -> PyResult<f64> {
        d.get_item(name)?
            .map(|value| value.extract::<f64>())
            .transpose()
            .map(|value| value.unwrap_or(fallback))
    };
    Ok(Some(axon_backtest::future::FutureAccountConfig {
        margin_rate: get("margin_rate", default.margin_rate)?,
        maintenance_margin_rate: get("maintenance_margin_rate", default.maintenance_margin_rate)?,
        open_fee_rate: get("open_fee_rate", default.open_fee_rate)?,
        close_fee_rate: get("close_fee_rate", default.close_fee_rate)?,
        close_today_fee_rate: get("close_today_fee_rate", default.close_today_fee_rate)?,
        delivery_fee_rate: get("delivery_fee_rate", default.delivery_fee_rate)?,
    }))
}

/// 从原始 Python bar 提取官方 settle；不允许缺省或用 close 填充。
/// 返回 `完整 ID -> timestamp_ns -> settle`，由 Kernel 在对应帧末消费。
fn parse_future_bars(
    bars_by_instrument_id: &Bound<'_, PyDict>,
) -> PyResult<BTreeMap<String, BTreeMap<i64, f64>>> {
    let mut result = BTreeMap::new();
    for (key, value) in bars_by_instrument_id.iter() {
        let instrument_id: String = key.extract()?;
        let items: Vec<Bound<'_, PyAny>> = value.extract()?;
        let mut settlements = BTreeMap::new();
        for item in items.iter().filter(|item| !item.is_none()) {
            let bar = item.cast::<PyDict>()?;
            let timestamp_ns: i64 = bar
                .get_item("timestamp")?
                .ok_or_else(|| {
                    pyo3::exceptions::PyValueError::new_err(format!(
                        "{instrument_id} 的 IF bar 缺少 timestamp"
                    ))
                })?
                .extract()?;
            let settle: f64 = bar
                .get_item("settle")?
                .ok_or_else(|| {
                    pyo3::exceptions::PyValueError::new_err(format!(
                        "{instrument_id} {timestamp_ns} 缺少官方 settle，禁止用 close 替代"
                    ))
                })?
                .extract()?;
            if !settle.is_finite() || settle <= 0.0 {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "{instrument_id} {timestamp_ns} 的 settle 非法: {settle}"
                )));
            }
            settlements.insert(timestamp_ns, settle);
        }
        result.insert(instrument_id, settlements);
    }
    Ok(result)
}

/// Python `future_specs`：完整 ID → 官方合约规格。
fn parse_future_specs(
    specs: Option<&Bound<'_, PyDict>>,
) -> PyResult<BTreeMap<String, FutureInstrument>> {
    let Some(specs) = specs else {
        return Ok(BTreeMap::new());
    };
    let mut result = BTreeMap::new();
    for (key, value) in specs.iter() {
        let instrument_id: String = key.extract()?;
        let dict = value.cast::<PyDict>()?;
        let get = |name: &str| -> PyResult<Py<PyAny>> {
            dict.get_item(name)?
                .ok_or_else(|| {
                    pyo3::exceptions::PyValueError::new_err(format!(
                        "future_specs[{instrument_id}] 缺少 {name}"
                    ))
                })
                .map(|value| value.unbind())
        };
        let spec = FutureInstrument {
            symbol: Symbol::from(get("symbol")?.extract::<String>(dict.py())?),
            currency: Symbol::from(get("currency")?.extract::<String>(dict.py())?),
            multiplier: get("multiplier")?.extract::<f64>(dict.py())?,
            lot_size: get("lot_size")?.extract::<f64>(dict.py())?,
            price_tick: get("price_tick")?.extract::<f64>(dict.py())?,
            last_trade_date: get("last_trade_date")?.extract::<String>(dict.py())?,
        };
        result.insert(instrument_id, spec);
    }
    Ok(result)
}

/// Instrument → Python tuple（与 axon-backtest 的 `instrument_to_tuple` 对齐）
///
/// spot: `("spot", base, quote)`；swap: `("swap", base, quote, settle, contract_size)`
fn instrument_to_tuple<'py>(py: Python<'py>, inst: &Instrument) -> PyResult<Bound<'py, PyTuple>> {
    match inst {
        Instrument::Spot(s) => PyTuple::new(
            py,
            [
                "spot".into_pyobject(py)?.into_any(),
                s.base.as_str().into_pyobject(py)?.into_any(),
                s.quote.as_str().into_pyobject(py)?.into_any(),
            ],
        ),
        Instrument::Swap(s) => {
            let settle = match s.settle {
                axon_core::types::SwapSettle::UsdMargin => "usd_margin",
                axon_core::types::SwapSettle::CoinMargin => "coin_margin",
            };
            PyTuple::new(
                py,
                [
                    "swap".into_pyobject(py)?.into_any(),
                    s.base.as_str().into_pyobject(py)?.into_any(),
                    s.quote.as_str().into_pyobject(py)?.into_any(),
                    settle.into_pyobject(py)?.into_any(),
                    s.contract_size.into_pyobject(py)?.into_any(),
                ],
            )
        }
        // 到期期货：`("futures", symbol, currency, multiplier, lot_size, price_tick, last_trade_date)`
        Instrument::Future(future) => PyTuple::new(
            py,
            [
                "futures".into_pyobject(py)?.into_any(),
                future.symbol.as_str().into_pyobject(py)?.into_any(),
                future.currency.as_str().into_pyobject(py)?.into_any(),
                future.multiplier.into_pyobject(py)?.into_any(),
                future.lot_size.into_pyobject(py)?.into_any(),
                future.price_tick.into_pyobject(py)?.into_any(),
                future
                    .last_trade_date
                    .as_str()
                    .into_pyobject(py)?
                    .into_any(),
            ],
        ),
        // 股票：`("equity", symbol, currency, lot_size, t_plus_one)`
        Instrument::Equity(e) => PyTuple::new(
            py,
            [
                "equity".into_pyobject(py)?.into_any(),
                e.symbol.as_str().into_pyobject(py)?.into_any(),
                e.currency.as_str().into_pyobject(py)?.into_any(),
                e.lot_size.into_pyobject(py)?.into_any(),
                pyo3::types::PyBool::new(py, e.t_plus_one)
                    .to_owned()
                    .into_any(),
            ],
        ),
    }
}

/// FillRecord → Python dict（终态 fills_detail 与 paper 运行期 fills_since 共用的字段契约）
///
/// `quantity` 为正数绝对量，方向在 `taker_side`；`fill_id` = fills_detail 下标。
fn fill_record_dict<'py>(py: Python<'py>, fr: &FillRecord) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("timestamp_ns", fr.timestamp.nanos)?;
    d.set_item("instrument", instrument_to_tuple(py, &fr.instrument)?)?;
    d.set_item("instrument_id", fr.effective_instrument_id())?;
    d.set_item("taker_order_id", fr.taker_order_id)?;
    d.set_item("maker_order_id", fr.maker_order_id)?;
    d.set_item(
        "taker_side",
        match fr.taker_side {
            axon_core::market::Side::Buy => "Buy",
            axon_core::market::Side::Sell => "Sell",
        },
    )?;
    d.set_item("price", fr.price.as_f64())?;
    d.set_item("quantity", fr.quantity.as_f64())?;
    // fill 全局唯一 id（= fills_detail 下标），供 trades 的 entry_fill_ids/exit_fill_id 关联
    d.set_item("fill_id", fr.fill_id)?;
    Ok(d)
}

/// Python 端 BacktestRunner（Rust 原生回测编排器）
///
/// 用法：
/// ```python
/// from axon_quant import strategy, worker
/// runner = worker.BacktestRunner(initial_cash=100000.0)
/// runner.add_strategy(strategy.RuleStrategyImpl("ma", "BTCUSDT.BINANCE"))
/// result = runner.run(bars_by_instrument_id={"BTCUSDT.BINANCE": [...]})
/// ```
#[pyclass(name = "BacktestRunner", module = "axon_worker")]
pub struct PyBacktestRunner {
    inner: Mutex<BacktestRunner>,
    instrument_mode: InstrumentMode,
    runtime: tokio::runtime::Runtime,
}

#[pymethods]
impl PyBacktestRunner {
    #[new]
    #[pyo3(signature = (initial_cash=100000.0, futures=false, force_liquidate=false, settle=None, contract_size=1.0))]
    fn new(
        initial_cash: f64,
        futures: bool,
        force_liquidate: bool,
        settle: Option<String>,
        contract_size: f64,
    ) -> PyResult<Self> {
        let runtime = tokio::runtime::Runtime::new().map_err(|e| {
            pyo3::exceptions::PyRuntimeError::new_err(format!("创建 tokio runtime 失败: {e}"))
        })?;
        let mut runner = BacktestRunner::simple(initial_cash);
        let mut instrument_mode = InstrumentMode::Spot;
        if futures {
            // 保证金结算方式：`usd_margin`（U 本位，默认）/ `coin_margin`（币本位）；
            // 合约乘数默认 1.0。注意 `contract_size` 目前只是品种元数据 ——
            // axon-backtest 引擎尚未把乘数计入名义价值/盈亏（engine.rs 里挂着 0.8.0 待办），
            // 币本位只有结算方式被如实标注，账务仍是近似。
            let swap_settle = parse_settle(settle.as_deref())?;
            instrument_mode = InstrumentMode::Swap {
                settle: swap_settle,
                contract_size,
            };
            runner = runner.with_futures(swap_settle, contract_size);
        }
        // 回测结束 EOD 强制平仓
        runner = runner.with_force_liquidate(force_liquidate);
        Ok(Self {
            inner: Mutex::new(runner),
            instrument_mode,
            runtime,
        })
    }

    /// 注册一个策略
    ///
    /// 支持两种类型：
    /// - `strategy.RuleStrategyImpl` 实例（Rust 内置双均线策略）
    /// - 任意 Python 对象，需实现 `decide(bar_dict)` 或 `on_bar(bar_dict)` 方法，
    ///   返回含 `action_type`/`confidence`/`target_position` 的 dict 或对象
    #[pyo3(signature = (strategy, name=None, instrument_id=None))]
    fn add_strategy(
        &self,
        strategy: &Bound<'_, PyAny>,
        name: Option<String>,
        instrument_id: Option<String>,
    ) -> PyResult<()> {
        let (_, s) = wrap_strategy(strategy, name, instrument_id)?;

        self.inner
            .lock()
            .map_err(|e| {
                pyo3::exceptions::PyRuntimeError::new_err(format!("BacktestRunner lock 失败: {e}"))
            })?
            .add_strategy(s);
        Ok(())
    }

    /// 注入每品种保证金规格（空 dict = 不启用保证金模拟）
    ///
    /// 形如：
    /// ```python
    /// runner.with_margin({
    ///     "BTCUSDT-PERP.BINANCE": {
    ///         "leverage": 10.0,
    ///         "mode": "cross",              # "cross" / "isolated"
    ///         "brackets": [{"notional_floor": 0.0, "notional_cap": 50000.0,
    ///                       "mmr": 0.004, "max_leverage": 125.0}],
    ///     }
    /// })
    /// ```
    fn with_margin(&self, specs: &Bound<'_, PyDict>) -> PyResult<()> {
        let parsed = parse_margin_specs(specs)?;

        // 原地替换：保留已注册策略与 futures 品种配置
        self.inner
            .lock()
            .map_err(|e| {
                pyo3::exceptions::PyRuntimeError::new_err(format!("BacktestRunner lock 失败: {e}"))
            })?
            .set_margin_specs(parsed);
        Ok(())
    }

    /// 执行回测（同步阻塞，内部 block_on async 循环）
    ///
    /// 单品种与多品种共享账户统一走这一条路径：单品种只需传一个 symbol 的完整
    /// bar 列表（无 `None` 缺口）。
    ///
    /// - `bars_by_instrument_id`: 完整 ID → **等长**逐网格 bar 列表；
    ///   `None` 表示该网格点无真实 bar（价格前向填充，但不触发策略）
    /// - `states_by_instrument_id`: 完整 ID → 逐 bar state；单对象展开为每 bar 同值
    /// - `funding_by_instrument_id`: 完整 ID → 资金费时间戳表
    ///   （键为 bar 纳秒时间戳；命中即入队结算）。现货回测传 None 即可
    /// - `capital_budget`: `float | None`，资金约束预算（`initial_cash × leverage`）；
    ///   `None` 表示不启用约束。单品种回测传 None
    #[pyo3(signature = (bars_by_instrument_id, states_by_instrument_id=None, funding_by_instrument_id=None, capital_budget=None))]
    fn run(
        &self,
        py: Python<'_>,
        bars_by_instrument_id: &Bound<'_, PyDict>,
        states_by_instrument_id: Option<Bound<'_, PyDict>>,
        funding_by_instrument_id: Option<Bound<'_, PyDict>>,
        capital_budget: Option<f64>,
    ) -> PyResult<PyBacktestResult> {
        let bars_map = parse_bars(bars_by_instrument_id)?;
        if bars_map.is_empty() {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "bars_by_instrument_id 不能为空",
            ));
        }
        let grid_len = bars_map.values().map(|v| v.len()).max().unwrap_or(0);
        let states = parse_states(states_by_instrument_id.as_ref(), grid_len)?;
        let funding = parse_funding(funding_by_instrument_id.as_ref())?;
        let registry = build_python_registry(bars_map.keys(), &self.instrument_mode)?;

        // 4) block_on 执行 async 回测主循环 —— detach 释放 GIL：
        // 临界区只触碰已物化的 Rust 数据（bars_map/states/funding），多线程可真并行；
        // 解析段（1~3）触碰 Python dict 必须持 GIL，故留在闭包外。
        // 并发语义：同一实例的 Mutex 锁在临界区内创建，多线程复用同一 runner 实例
        // 仍会被串行化，真并行须每线程独立实例。
        let result = py.detach(|| -> PyResult<_> {
            let runner = self.inner.lock().map_err(|e| {
                pyo3::exceptions::PyRuntimeError::new_err(format!("BacktestRunner lock 失败: {e}"))
            })?;
            self.runtime
                .block_on(runner.run_with_registry(
                    &bars_map,
                    &states,
                    &funding,
                    capital_budget,
                    &registry,
                ))
                .map_err(pyo3::exceptions::PyValueError::new_err)
        })?;

        Ok(PyBacktestResult::from_runner(&result))
    }
}

/// 已注册的 RL 策略规格
///
/// 只保存「构造一次 Host 所需」的静态信息；`RLStrategyHost` 自带逐 bar 历史窗口，
/// 因此每次 `Kernel.run` 都按本规格重建 Host，窗口不跨回测复用。
struct RlStrategySpec {
    /// Python 预测回调：`obs -> target_ratio ∈ [-1, 1]`
    predict: Py<PyAny>,
    /// 模型标识（进入 journal / 日志）
    model_id: String,
    /// 观测组装规格（与训练侧同一份实现）
    spec: ObservationSpec,
    /// 本策略负责的完整统一身份。
    instrument_id: String,
    /// 撮合/行情规格。
    instrument: Instrument,
    /// 训练时的动作空间（必须覆盖 `[-1, 1]`，见 `ensure_ratio_passthrough`）
    action_space: ActionSpace,
}

/// `add_rl_strategy` 的统一注册链（Kernel / LiveDriver / PaperDriver 同口径）
///
/// 校验顺序与文案三处一致：predict 可调用 → 标识非空 → symbol 带分隔符
/// （无分隔符会退化成默认品种，导致 Host 过滤不到 bar）→ `ObservationSpec` →
/// stats 逐特征对齐 → 动作空间覆盖 `[-1, 1]`。
#[allow(clippy::too_many_arguments)]
fn build_rl_spec(
    predict: &Bound<'_, PyAny>,
    model_id: &str,
    spec_version: &str,
    window_size: usize,
    features: &Bound<'_, PyAny>,
    action_space: Option<&Bound<'_, PyDict>>,
    instrument_id: &str,
    mode: &InstrumentMode,
    stats: Option<&Bound<'_, PyAny>>,
) -> PyResult<RlStrategySpec> {
    if !predict.is_callable() {
        return Err(pyo3::exceptions::PyTypeError::new_err(
            "predict 必须是可调用对象 (list[float]) -> float",
        ));
    }
    if model_id.is_empty() || spec_version.is_empty() {
        return Err(pyo3::exceptions::PyValueError::new_err(
            "model_id / spec_version 不能为空",
        ));
    }
    let resolved =
        axon_kernel::resolve_instrument_id(instrument_id, mode.clone()).map_err(|e| {
            pyo3::exceptions::PyValueError::new_err(format!(
                "add_rl_strategy instrument_id 无效: {e}"
            ))
        })?;

    let mut spec = ObservationSpec::new(window_size, parse_features(features)?)
        .map_err(|e| {
            pyo3::exceptions::PyValueError::new_err(format!("ObservationSpec 构造失败: {e}"))
        })?
        .with_version(spec_version);

    // 训练期统计量：观测组装按特征下标取统计，条数不符会在推理时越界，
    // 因此注册阶段就拒绝。空 list 与 None 同义（保持全空）。
    let stats = match stats {
        Some(stats) => parse_normalizer_stats(stats)?,
        None => Vec::new(),
    };
    if !stats.is_empty() {
        if stats.len() != spec.features.len() {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "stats 条数必须等于特征数 {}（每特征一条），收到 {}",
                spec.features.len(),
                stats.len()
            )));
        }
        spec.normalizer.stats = stats;
    }

    let action_space = match action_space {
        Some(dict) => axon_rl::python::parse_action_space(dict)?,
        None => ActionSpace::Continuous(ContinuousActionSpace::new(-1.0, 1.0)),
    };
    ensure_ratio_passthrough(&action_space)?;

    Ok(RlStrategySpec {
        predict: predict.clone().unbind(),
        model_id: model_id.to_string(),
        spec,
        instrument_id: resolved.instrument_id,
        instrument: resolved.instrument,
        action_space,
    })
}

/// Python 预测回调 → 内核推理后端
///
/// 内核只认 `obs -> Action`；SB3 的 `predict` 在 Python 侧已经包成
/// `list[float] -> target_ratio`，这里把 ratio 放进连续动作的第一个分量。
/// 动作空间固定覆盖 `[-1, 1]`，所以
/// `ratio → Action::continuous([ratio]) → decode_target_ratio` 是恒等映射
/// （`decode_target_ratio` 只做 clip）。
struct PyRatioBackend {
    predict: Py<PyAny>,
    model_id: String,
    /// 最近一次成功推理的目标占比；`None` = 从未成功过
    ///
    /// 推理抛异常 / 返回非有限值时沿用上次结果：`SetTarget` 契约没有「Hold」，
    /// 退回 0.0 会强制平仓，把一次模型异常放大成清仓动作。从未成功时同样按
    /// 不可用处理（返回 `None` → Host 显式 Hold），冷启动首败不至于清仓。
    last_ratio: Option<f64>,
}

impl PyRatioBackend {
    fn new(predict: Py<PyAny>, model_id: String) -> Self {
        Self {
            predict,
            model_id,
            last_ratio: None,
        }
    }
}

impl InferenceBackend for PyRatioBackend {
    fn infer(&mut self, obs: &[f64]) -> Option<Action> {
        let ratio = Python::attach(|py| {
            self.predict
                .call1(py, (obs,))
                .and_then(|result| result.extract::<f64>(py))
        });
        match ratio {
            Ok(value) if value.is_finite() => self.last_ratio = Some(value.clamp(-1.0, 1.0)),
            Ok(value) => tracing::warn!(
                model = %self.model_id,
                value,
                "rl backend: predict 返回非有限值，沿用上次目标"
            ),
            Err(err) => tracing::warn!(
                model = %self.model_id,
                error = %err,
                "rl backend: predict 调用失败，沿用上次目标"
            ),
        }
        // 从未成功过 → None：交由 Host 显式 Hold，而不是把 0.0 当目标清仓
        self.last_ratio.map(|ratio| Action::continuous(vec![ratio]))
    }

    fn model_id(&self) -> &str {
        &self.model_id
    }
}

/// 断言动作空间能无损承载 `[-1, 1]` 的目标占比
///
/// 离散空间会把 ratio 量化到 bin，窄于 `[-1, 1]` 的连续空间会裁剪，
/// 两者都会让 `ratio → Action → decode_target_ratio` 不再是恒等映射。
/// 与其造一条有损往返，不如在注册时直接拒绝。
fn ensure_ratio_passthrough(space: &ActionSpace) -> PyResult<()> {
    match space {
        ActionSpace::Continuous(space) if space.min <= -1.0 && space.max >= 1.0 => Ok(()),
        _ => Err(pyo3::exceptions::PyValueError::new_err(
            "action_space 必须是覆盖 [-1, 1] 的连续空间（如 \
             {'type': 'continuous', 'min': -1.0, 'max': 1.0}）；\
             离散或更窄的空间会量化/裁剪 predict 返回值",
        )),
    }
}

/// Python `list[dict]` → `Vec<FeatureConfig>`
///
/// 复用 `FeatureConfig` 的 serde 表示（`source` / `normalizer` 为外部标记枚举），
/// 避免在绑定层再手写一套枚举解析。
fn parse_features(features: &Bound<'_, PyAny>) -> PyResult<Vec<FeatureConfig>> {
    let json_mod = features.py().import("json")?;
    let json_str: String = json_mod.call_method1("dumps", (features,))?.extract()?;
    serde_json::from_str(&json_str).map_err(|e| {
        pyo3::exceptions::PyValueError::new_err(format!(
            "features 解析失败（期望 list[dict]）: {e}"
        ))
    })
}

/// Python `list[dict]` → `Vec<RunningStats>`
///
/// 与 `TradingEnv.observation_stats()` 的输出同格式（`RunningStats` 的 serde 表示）。
fn parse_normalizer_stats(stats: &Bound<'_, PyAny>) -> PyResult<Vec<RunningStats>> {
    let json_mod = stats.py().import("json")?;
    let json_str: String = json_mod.call_method1("dumps", (stats,))?.extract()?;
    serde_json::from_str(&json_str).map_err(|e| {
        pyo3::exceptions::PyValueError::new_err(format!(
            "stats 解析失败（期望 list[dict]，元素含 mean/m2/min/max/count/median_buffer）: {e}"
        ))
    })
}

/// Python 端统一交易内核（薄包装）
///
/// 只做类型转换与转发：参数解析复用 `BacktestRunner` 的同一组辅助函数，
/// 编排语义全部在内核里。结果与 `BacktestRunner` 等价（`BacktestSink` 的
/// 占比 → 数量换算 + `BarContextSim` 的逆运算互逆，见 `kernel_host`）。
///
/// ```python
/// from axon_quant import strategy, worker
/// k = worker.Kernel(initial_cash=100000.0)
/// k.add_strategy(strategy.RuleStrategyImpl("ma", "BTCUSDT.BINANCE"))
/// result = k.run(
///     bars_by_instrument_id={"BTCUSDT.BINANCE": [...]},
///     states_by_instrument_id={...},
/// )
/// ```
#[pyclass(name = "Kernel", module = "axon_worker")]
pub struct PyKernel {
    initial_cash: f64,
    force_liquidate: bool,
    instrument_mode: InstrumentMode,
    interval: String,
    /// 手续费率(已解析默认值并校验,`None` 在构造时即折算为默认值)
    fee_rate: f64,
    /// 卖出附加费率（A 股印花税）；None = 无附加
    sell_extra_fee_rate: Option<f64>,
    /// 买入附加费率（A 股过户费买入侧）；None = 无附加
    buy_extra_fee_rate: Option<f64>,
    /// 完整 ID → 到期期货规格；仅显式传入时启用 Future 路径。
    future_specs: BTreeMap<String, FutureInstrument>,
    margin_specs: Mutex<HashMap<String, MarginSpec>>,
    /// 已注册策略及其交易 symbol（symbol 用于构造 Host 的品种过滤）
    strategies: Mutex<Vec<(String, Arc<dyn Strategy>)>>,
    /// 已注册的 RL 策略（每次 `run` 按规格重建 `RLStrategyHost`）
    rl_strategies: Mutex<Vec<RlStrategySpec>>,
    manifest: Mutex<axon_kernel::persist::RunManifest>,
    last_result: Mutex<Option<PyBacktestResult>>,
    /// 驱动策略 `decide()` 的 runtime；`Kernel` 主回路本身是同步的
    runtime: tokio::runtime::Runtime,
}

#[pymethods]
impl PyKernel {
    #[new]
    // Python 构造参数是稳定 API，新增市场费用开关只能追加；允许参数数量多于 7。
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (initial_cash=100000.0, futures=false, force_liquidate=false, settle=None, contract_size=1.0, interval="1m".to_string(), fee_rate=None, equity=false, sell_extra_fee_rate=None, buy_extra_fee_rate=None, equity_currency=None, equity_lot_size=100.0, equity_t_plus_one=true, future_specs=None))]
    fn new(
        initial_cash: f64,
        futures: bool,
        force_liquidate: bool,
        settle: Option<String>,
        contract_size: f64,
        interval: String,
        fee_rate: Option<f64>,
        equity: bool,
        sell_extra_fee_rate: Option<f64>,
        buy_extra_fee_rate: Option<f64>,
        equity_currency: Option<String>,
        equity_lot_size: f64,
        equity_t_plus_one: bool,
        future_specs: Option<Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        let future_specs = parse_future_specs(future_specs.as_ref())?;
        if !future_specs.is_empty() && (futures || equity) {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "future_specs 不能与 futures/equity 模式同时使用",
            ));
        }
        let runtime = tokio::runtime::Runtime::new().map_err(|e| {
            pyo3::exceptions::PyRuntimeError::new_err(format!("创建 tokio runtime 失败: {e}"))
        })?;
        // `None` = 引擎默认费率(0.001);显式传入才校验,
        // 负数或 NaN/inf 会让手续费累计失真,直接在构造期拒绝
        let fee_rate = match fee_rate {
            None => KernelConfig::default().fee_rate,
            Some(rate) if rate.is_finite() && rate >= 0.0 => rate,
            Some(rate) => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "fee_rate 必须是有限非负数，收到: {rate}"
                )));
            }
        };
        Ok(Self {
            initial_cash,
            force_liquidate,
            // 与 `PyBacktestRunner::new` 同规则：futures 才谈结算方式与乘数
            instrument_mode: build_instrument_mode(
                futures,
                settle.as_deref(),
                contract_size,
                equity,
                equity_currency.as_deref(),
                equity_lot_size,
                equity_t_plus_one,
            )?,
            interval,
            fee_rate,
            sell_extra_fee_rate,
            buy_extra_fee_rate,
            future_specs,
            margin_specs: Mutex::new(HashMap::new()),
            strategies: Mutex::new(Vec::new()),
            rl_strategies: Mutex::new(Vec::new()),
            manifest: Mutex::new(axon_kernel::persist::RunManifest::default()),
            last_result: Mutex::new(None),
            runtime,
        })
    }

    /// 注册一个策略（包装规则与 `BacktestRunner.add_strategy` 完全一致）
    #[pyo3(signature = (strategy, name=None, instrument_id=None))]
    fn add_strategy(
        &self,
        strategy: &Bound<'_, PyAny>,
        name: Option<String>,
        instrument_id: Option<String>,
    ) -> PyResult<()> {
        let (instrument_id, s) = wrap_strategy(strategy, name, instrument_id)?;
        kernel_lock(&self.strategies, "strategies")?.push((instrument_id, s));
        Ok(())
    }

    /// 注册一个 RL 策略（Python 推理回调 → 内核 `RLStrategyHost`）
    ///
    /// `predict(obs: list[float]) -> float` 返回目标权益占比，内核把它原样作为
    /// `SetTarget.target_ratio`：`ratio → Action → decode_target_ratio` 必须是恒等
    /// 映射，因此 `action_space` 只接受覆盖 `[-1, 1]` 的连续空间（默认
    /// `{"type": "continuous", "min": -1.0, "max": 1.0}`）。
    ///
    /// `features` 是 `ObservationSpec` 的特征配置（与训练侧同一份实现），元素形如：
    /// ```python
    /// {"name": "close", "source": {"PriceField": "close"},
    ///  "normalizer": "None", "clip_range": None}
    /// ```
    /// `source` / `normalizer` 使用 serde 的外部标记枚举写法
    /// （`FeatureSource` / `NormalizerType`）。
    ///
    /// `symbol` 必须带分隔符（`BTC/USDT` / `BTC-USDT`）：内核按它构造 `Instrument`，
    /// 无分隔符会退化成默认品种，导致 Host 过滤不到任何 bar。
    ///
    /// `stats` 是训练期观测归一化统计量（`TradingEnv.observation_stats()` 的 JSON
    /// 反序列化结果），`None` 时保持全空（Z-Score 恒为 0，与训练分布不一致）。
    /// 传了就按特征逐条对齐，条数必须等于特征数。
    // 绑定层签名由 Python 调用方决定（7 个必填 + 2 个可选），拆结构体会破坏现有位置参数
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (predict, model_id, spec_version, window_size, features, action_space=None, instrument_id=None, stats=None))]
    fn add_rl_strategy(
        &self,
        predict: &Bound<'_, PyAny>,
        model_id: &str,
        spec_version: &str,
        window_size: usize,
        features: &Bound<'_, PyAny>,
        action_space: Option<&Bound<'_, PyDict>>,
        instrument_id: Option<&str>,
        stats: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<()> {
        let instrument_id = instrument_id.ok_or_else(|| {
            pyo3::exceptions::PyValueError::new_err(
                "add_rl_strategy 缺少 instrument_id；不再提供 symbol 默认别名",
            )
        })?;
        let spec = build_rl_spec(
            predict,
            model_id,
            spec_version,
            window_size,
            features,
            action_space,
            instrument_id,
            &self.instrument_mode,
            stats,
        )?;
        kernel_lock(&self.rl_strategies, "rl strategies")?.push(spec);
        Ok(())
    }

    /// 注入每品种保证金规格（解析逻辑与 `BacktestRunner.with_margin` 共用）
    fn with_margin(&self, specs: &Bound<'_, PyDict>) -> PyResult<()> {
        *kernel_lock(&self.margin_specs, "margin")? = parse_margin_specs(specs)?;
        Ok(())
    }

    /// 设置重演凭证（透传 `RunManifest`，默认 code_version 取 crate 版本）
    #[pyo3(signature = (config_hash=None, data_hash=None, seed=0, strategy_fingerprint=None))]
    fn set_manifest(
        &self,
        config_hash: Option<String>,
        data_hash: Option<String>,
        seed: u64,
        strategy_fingerprint: Option<String>,
    ) -> PyResult<()> {
        let manifest = axon_kernel::persist::RunManifest {
            config_hash: config_hash.unwrap_or_default(),
            data_hash: data_hash.unwrap_or_default(),
            strategy_fingerprint,
            seed,
            ..axon_kernel::persist::RunManifest::default()
        };
        *kernel_lock(&self.manifest, "manifest")? = manifest;
        Ok(())
    }

    /// 参数语义与 `BacktestRunner.run` 完全一致
    ///
    /// - `bars_by_instrument_id`: 完整 ID → 等长逐网格 bar
    /// - `states_by_instrument_id`: 完整 ID → 逐 bar state；单对象展开为同值
    /// - `funding_by_instrument_id`: 完整 ID → 资金费时间戳表
    /// - `capital_budget`: `float | None`（`initial_cash × leverage`）
    /// - `journal_path`: `str | None`，首跑录制：传入则把本次运行收到的全部外部
    ///   输入（含当帧逐 bar state）落 journal，供 `LiveRecovery.resume` 崩溃恢复
    ///   重演 / 契约测试构造 fixture。对照重演：`LiveRecovery` 构造参数必须与
    ///   本侧内核参数一致（initial_cash / interval / fee_rate / 品种口径）。
    #[pyo3(signature = (bars_by_instrument_id, states_by_instrument_id=None, funding_by_instrument_id=None, capital_budget=None, journal_path=None, on_progress=None, future_account=None))]
    #[allow(clippy::too_many_arguments)] // pyo3 强制参数扁平，无法包结构体
    fn run(
        &self,
        py: Python<'_>,
        bars_by_instrument_id: &Bound<'_, PyDict>,
        states_by_instrument_id: Option<Bound<'_, PyDict>>,
        funding_by_instrument_id: Option<Bound<'_, PyDict>>,
        capital_budget: Option<f64>,
        journal_path: Option<String>,
        on_progress: Option<Bound<'_, PyAny>>,
        future_account: Option<Bound<'_, PyDict>>,
    ) -> PyResult<PyBacktestResult> {
        let bars_map = parse_bars(bars_by_instrument_id)?;
        if bars_map.is_empty() {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "bars_by_instrument_id 不能为空",
            ));
        }
        let grid_len = bars_map.values().map(|v| v.len()).max().unwrap_or(0);
        let states = parse_states(states_by_instrument_id.as_ref(), grid_len)?;
        let funding = parse_funding(funding_by_instrument_id.as_ref())?;

        let strategies = kernel_lock(&self.strategies, "strategies")?.clone();
        let mut registry = build_python_registry_with_futures(
            bars_map.keys(),
            &self.instrument_mode,
            Some(&self.future_specs),
        )?;
        for (instrument_id, _) in &strategies {
            if let Some(spec) = self.future_specs.get(instrument_id) {
                registry
                    .register_instrument(
                        instrument_id,
                        Instrument::Future(spec.clone()),
                        spec.symbol.as_str(),
                    )
                    .map_err(|e| {
                        pyo3::exceptions::PyValueError::new_err(format!(
                            "策略 instrument_id {instrument_id} 无法注册: {e}"
                        ))
                    })?;
                continue;
            }
            registry
                .resolve_and_register(instrument_id, self.instrument_mode.clone())
                .map_err(|e| {
                    pyo3::exceptions::PyValueError::new_err(format!(
                        "策略 instrument_id {instrument_id} 无法注册: {e}"
                    ))
                })?;
        }
        for spec in kernel_lock(&self.rl_strategies, "rl strategies")?.iter() {
            registry
                .resolve_and_register(&spec.instrument_id, self.instrument_mode.clone())
                .map_err(|e| {
                    pyo3::exceptions::PyValueError::new_err(format!(
                        "RL 策略 instrument_id {} 无法注册: {e}",
                        spec.instrument_id
                    ))
                })?;
        }

        let frames = build_frames_with_registry(
            &bars_map,
            &self.instrument_mode,
            Some(&states),
            Some(&registry),
        )
        .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
        // 屏障的期望品种全集 = 本次网格里出现过的全部 instrument
        let expected_instruments: HashSet<String> = frames
            .iter()
            .flat_map(|frame| {
                frame
                    .bars
                    .iter()
                    .map(|(instrument_id, _, _)| instrument_id.clone())
            })
            .collect();

        // 先克隆出本次运行需要的状态，避免持锁跑完整段回测
        let strategies = kernel_lock(&self.strategies, "strategies")?.clone();
        let margin_specs = kernel_lock(&self.margin_specs, "margin")?.clone();
        let margin_specs = crate::backtest::margin_specs_for_registry(&margin_specs, &registry)
            .map_err(pyo3::exceptions::PyValueError::new_err)?;
        let manifest = kernel_lock(&self.manifest, "manifest")?.clone();
        let future_account_config = parse_future_account_config(future_account.as_ref())?;
        let future_bars = if future_account_config.is_some() {
            Some(parse_future_bars(bars_by_instrument_id)?)
        } else {
            None
        };

        let config = KernelConfig {
            initial_cash: self.initial_cash,
            fee_rate: self.fee_rate,
            sell_extra_fee_rate: self.sell_extra_fee_rate,
            buy_extra_fee_rate: self.buy_extra_fee_rate,
            force_liquidate: self.force_liquidate,
            margin_specs,
            instrument_mode: self.instrument_mode.clone(),
            instruments_by_id: registry.clone(),
            interval: self.interval.clone(),
            capital_budget,
            funding_by_instrument_id: funding,
            expected_instruments,
            future_account_config,
            // rebalance_threshold / seed 走默认值（0.001 / 0.0005 / 5 / 100.0），
            // 与 `BacktestRunner` 的模块常量逐位一致（parity 前提）
            ..KernelConfig::default()
        };
        let mut kernel = Kernel::new(config, Box::new(BacktestSink::new()));
        if let Some(future_bars) = future_bars {
            kernel.set_future_bars(future_bars);
        }
        kernel.set_manifest(manifest);
        if let Some(path) = journal_path {
            kernel.attach_journal(Path::new(&path)).map_err(|e| {
                pyo3::exceptions::PyValueError::new_err(format!("创建 journal 失败 {path}: {e}"))
            })?;
        }

        let handle = self.runtime.handle().clone();
        // 共享致命错误槽：策略的契约性失败（如 LLM 回放 ReplayMissError）由
        // BarContextSim 记入本槽，run 结束后统一收口抛错——kernel 的
        // StrategyHost::on_event 契约只有 Vec<OrderIntent>（无错误通道），
        // 不为此改遍内核 trait 的全部实现。
        let fatal: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        for (instrument_id, strategy) in &strategies {
            let instrument = registry.instrument(instrument_id).cloned().ok_or_else(|| {
                pyo3::exceptions::PyValueError::new_err(format!(
                    "策略 instrument_id {instrument_id} 缺少 Instrument 规格"
                ))
            })?;
            kernel.add_host(Box::new(BarContextSim::with_instrument_id_and_fatal(
                strategy.clone(),
                instrument_id.clone(),
                instrument,
                handle.clone(),
                fatal.clone(),
            )));
        }

        // RL host 每次运行重建：`RLStrategyHost` 自带逐 bar 历史窗口，
        // 跨回测复用会把上一次的窗口带进下一次观测。
        let rl_count = {
            let rl_strategies = kernel_lock(&self.rl_strategies, "rl strategies")?;
            for spec in rl_strategies.iter() {
                let backend =
                    PyRatioBackend::new(spec.predict.clone_ref(py), spec.model_id.clone());
                let host = RLStrategyHost::with_instrument_id(
                    Box::new(backend),
                    spec.spec.clone(),
                    spec.instrument_id.clone(),
                    spec.instrument.clone(),
                    spec.action_space.clone(),
                )
                .map_err(|e| {
                    pyo3::exceptions::PyValueError::new_err(format!(
                        "构造 RL host 失败 (model={}): {e}",
                        spec.model_id
                    ))
                })?;
                kernel.add_host(Box::new(host));
            }
            rl_strategies.len()
        };

        // 可选进度回调桥接：把 Python callable 包成 Send+Sync Rust 闭包，
        // 内核 load_frames 先报 (0, total)，drain_queue 每帧触发一次。
        // 闭包内部重拿 GIL 调 callable：内核跑在 Python 线程里，
        // attach() 就是获取当前线程已持有的 GIL 句柄。
        if let Some(cb) = on_progress {
            let cb_owned = cb.unbind(); // Py<PyAny>（Send）
            let cb_synced = Mutex::new(cb_owned); // Mutex<T> 当 T: Send 时 Mutex 是 Send+Sync
            let progress_cb: ProgressCb = Arc::new(move |current, total| {
                let guard = cb_synced.lock().expect("进度回调被 poison");
                // attach() 取当前线程 GIL；内核 run() 本身是 Python 调进来的，GIL 必在
                Python::attach(|py| {
                    // 返回值忽略；Python 端抛异常也不影响内核继续跑
                    let _ = guard.call1(py, (current, total));
                });
            });
            kernel.set_progress_cb(progress_cb);
        }

        // run_history 主回路 —— 释放 GIL：
        // frames/kernel/进度回调均已在此前物化为 Rust 侧所有权对象；
        // 临界区内的策略 Python 回调（RL predict 等）由 attach 语义重拿 GIL
        // （PyRatioBackend::infer / progress_cb 内部已如此），free-threaded
        // 下在 critical section 上排队，无死锁风险。
        // 同一 PyKernel 实例并发 run：#[pymethods] 的 &mut self borrow 已由
        // pyo3 在绑定层串行化（BorrowMut 互斥），多线程底层 Kernel 需各自实例。
        // 闭包 move kernel/frames：两者此后不再被本方法使用（fatal 收口与
        // last_result 写入只依赖 result/strategies/rl_count）。
        let (result, future_report) = py.detach(move || -> PyResult<_> {
            let result = kernel.run_history(frames).map_err(|e| {
                pyo3::exceptions::PyRuntimeError::new_err(format!("Kernel 回测失败: {e}"))
            })?;
            let future_report = kernel.future_report();
            Ok((result, future_report))
        })?;

        // 策略致命错误收口：BarContextSim 在逐 bar 阶段把契约性失败（如
        // LLM 回放 ReplayMissError）记入共享槽，这里统一抛错让整场回测
        // failed，而不是带着 0 交易 completed。锁被 poison 也照样取值
        // （登记时 panic 与否不改变"必须失败"的事实）。
        let fatal_msg = fatal
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|p| p.into_inner().clone());
        if let Some(msg) = fatal_msg {
            return Err(pyo3::exceptions::PyRuntimeError::new_err(format!(
                "策略致命错误，回测终止: {msg}"
            )));
        }

        let py_result = PyBacktestResult::from_kernel(
            &result,
            (strategies.len() + rl_count) as u32,
            &registry,
            future_report,
        );
        *kernel_lock(&self.last_result, "result")? = Some(py_result.clone());
        Ok(py_result)
    }

    /// 最近一次运行的结果（未跑过返回 `None`）
    fn result(&self) -> PyResult<Option<PyBacktestResult>> {
        Ok(kernel_lock(&self.last_result, "result")?.clone())
    }
}

// ── 崩溃恢复绑定（journal 重演 / 三路对账 / 恢复门禁） ─────────────────

/// journal 头 manifest → Python dict（加载 entries 条目数）
///
/// ReconcileReport / RunManifest 无 pyclass 且 pyo3 未开 serde feature：
/// serde 序列化后经 `json.loads` 还原为 dict，字段形状与 Rust 侧逐一对齐
/// （`resume_guard` 的反序列化走同一 serde 契约，两侧天然一致）。
fn manifest_dict<'py>(
    py: Python<'py>,
    manifest: &RunManifest,
    entries: usize,
) -> PyResult<Bound<'py, PyAny>> {
    let json_mod = py.import("json")?;
    let s = serde_json::to_string(manifest).map_err(|e| {
        pyo3::exceptions::PyRuntimeError::new_err(format!("manifest 序列化失败: {e}"))
    })?;
    let d = json_mod.call_method1("loads", (s,))?;
    d.set_item("entries", entries)?;
    Ok(d)
}

/// 快照 tuple 物化类型：(positions, cash, fill_ids, open_order_ids, open_orders_verified)
type SnapshotTuple = (
    BTreeMap<String, f64>,
    f64,
    BTreeSet<String>,
    BTreeSet<String>,
    bool,
);

/// 快照 dict 四字段 → (positions, cash, fill_ids, open_order_ids, open_orders_verified)
///
/// `positions` / `cash` / `fill_ids` 缺省取空值：venue 初始无仓、无成交是常态；
/// `open_order_ids` 缺省为空（调用方未接 `fetch_open_orders` 时不参与比对）；
/// `open_orders_verified` 缺省 `false`——未声明可验证即按「未拉取挂单」处理，
/// reconcile 会跳过挂单差集比对，避免空集合当真值误报孤儿单（worker_3 事故）。
/// `LocalSnapshot` 与 `VenueSnapshot` 字段同构，共用本函数（第 5 元仅 venue 有效，
/// local 侧由调用方丢弃）。
fn snapshot_from_dict(d: &Bound<'_, PyDict>) -> PyResult<SnapshotTuple> {
    let positions: BTreeMap<String, f64> = d
        .get_item("positions")?
        .map(|v| v.extract())
        .transpose()?
        .unwrap_or_default();
    let cash: f64 = d
        .get_item("cash")?
        .map(|v| v.extract())
        .transpose()?
        .unwrap_or(0.0);
    let fill_ids: BTreeSet<String> = d
        .get_item("fill_ids")?
        .map(|v| v.extract::<Vec<String>>())
        .transpose()?
        .unwrap_or_default()
        .into_iter()
        .collect();
    let open_order_ids: BTreeSet<String> = d
        .get_item("open_order_ids")?
        .map(|v| v.extract::<Vec<String>>())
        .transpose()?
        .unwrap_or_default()
        .into_iter()
        .collect();
    let open_orders_verified: bool = d
        .get_item("open_orders_verified")?
        .map(|v| v.extract())
        .transpose()?
        .unwrap_or(false);
    Ok((
        positions,
        cash,
        fill_ids,
        open_order_ids,
        open_orders_verified,
    ))
}

/// 崩溃恢复重演器：从 journal 重建 OMS 影子账本并抽取本地快照
///
/// 与 `Kernel`（回测编排，`run_history` 末尾做 finalize 收尾）不同：本类装配
/// `LiveSink::for_replay` 走 `resume_replay`（逐条重演、不做 finalize），恢复出
/// 的是「可继续跑」的内核状态。宿主必须参与重演（journal 行情条目 → 宿主重决策
/// → 订单进 OMS），因此 `resume` 前至少注册一个策略，且决策必须确定（同一输入
/// 同一输出）——这是重演保真成立的前提。
///
/// 与 Rust 侧 crash_recovery 演练同一时序：
///
/// ```python
/// rec = axon_worker.LiveRecovery(initial_cash=100_000.0)
/// rec.add_strategy(strategy)
/// snap = rec.resume("/path/live.journal")   # 构造参数必须与首跑一致
/// report = axon_worker.reconcile(snap, venue_snapshot)
/// axon_worker.resume_guard(report)          # 有 break → ValueError
/// ```
#[pyclass(name = "LiveRecovery", module = "axon_worker")]
pub struct PyLiveRecovery {
    initial_cash: f64,
    /// 重演 sink 的入金（对账现金基线），必须与首跑 LiveSink 入金一致——
    /// 静默改掉只会把账目差异藏起来
    shadow_cash: Decimal,
    instrument_mode: InstrumentMode,
    /// 合约必须 `AccountingMode::Wallet`（开仓不扣现金，cash 口径对账必偏差）
    accounting: AccountingMode,
    interval: String,
    fee_rate: f64,
    sell_extra_fee_rate: Option<f64>,
    buy_extra_fee_rate: Option<f64>,
    strategies: Mutex<Vec<(String, Arc<dyn Strategy>)>>,
    /// 驱动策略 `decide()` 的 runtime；`Kernel` 主回路本身是同步的
    runtime: tokio::runtime::Runtime,
}

#[pymethods]
impl PyLiveRecovery {
    /// `shadow_cash` 缺省取 `initial_cash`（首跑 LiveSink 以 initial_cash 入金）
    #[new]
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (initial_cash=100000.0, shadow_cash=None, accounting="cash".to_string(), futures=false, settle=None, contract_size=1.0, interval="1m".to_string(), fee_rate=None, equity=false, sell_extra_fee_rate=None, buy_extra_fee_rate=None))]
    fn new(
        initial_cash: f64,
        shadow_cash: Option<f64>,
        accounting: String,
        futures: bool,
        settle: Option<String>,
        contract_size: f64,
        interval: String,
        fee_rate: Option<f64>,
        equity: bool,
        sell_extra_fee_rate: Option<f64>,
        buy_extra_fee_rate: Option<f64>,
    ) -> PyResult<Self> {
        if !initial_cash.is_finite() || initial_cash <= 0.0 {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "initial_cash 必须是正有限数，收到: {initial_cash}"
            )));
        }
        let shadow_cash = shadow_cash.unwrap_or(initial_cash);
        if !shadow_cash.is_finite() || shadow_cash < 0.0 {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "shadow_cash 必须是有限非负数，收到: {shadow_cash}"
            )));
        }
        // `None` = 引擎默认费率；负数 / NaN 会让手续费累计失真，构造期拒绝
        let fee_rate = match fee_rate {
            None => KernelConfig::default().fee_rate,
            Some(rate) if rate.is_finite() && rate >= 0.0 => rate,
            Some(rate) => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "fee_rate 必须是有限非负数，收到: {rate}"
                )));
            }
        };
        let accounting_mode = match accounting.as_str() {
            "cash" => AccountingMode::Cash,
            "wallet" => AccountingMode::Wallet,
            other => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "unknown accounting: {other} (expected 'cash' / 'wallet')"
                )));
            }
        };
        if futures && accounting_mode == AccountingMode::Cash {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "合约账户必须用 wallet 账务模式（合约开仓不扣现金，cash 口径现金对账必然偏差）",
            ));
        }
        let runtime = tokio::runtime::Runtime::new().map_err(|e| {
            pyo3::exceptions::PyRuntimeError::new_err(format!("创建 tokio runtime 失败: {e}"))
        })?;
        Ok(Self {
            initial_cash,
            shadow_cash: Decimal::from_f64(shadow_cash).ok_or_else(|| {
                pyo3::exceptions::PyValueError::new_err("shadow_cash 转 Decimal 失败")
            })?,
            instrument_mode: build_instrument_mode(
                futures,
                settle.as_deref(),
                contract_size,
                equity,
                None,
                100.0,
                true,
            )?,
            accounting: accounting_mode,
            interval,
            fee_rate,
            sell_extra_fee_rate,
            buy_extra_fee_rate,
            strategies: Mutex::new(Vec::new()),
            runtime,
        })
    }

    /// 注册一个宿主策略（包装规则与 `PyKernel.add_strategy` 完全一致）
    #[pyo3(signature = (strategy, name=None, instrument_id=None))]
    fn add_strategy(
        &self,
        strategy: &Bound<'_, PyAny>,
        name: Option<String>,
        instrument_id: Option<String>,
    ) -> PyResult<()> {
        let (instrument_id, s) = wrap_strategy(strategy, name, instrument_id)?;
        kernel_lock(&self.strategies, "strategies")?.push((instrument_id, s));
        Ok(())
    }

    /// 重演 journal（崩溃恢复）并返回本地快照
    ///
    /// 返回 `{positions, cash, fill_ids, manifest}`：前三者是对账的
    /// local 槽（可直接传给 `reconcile`），`manifest` 供归档比对（内含
    /// `entries` 键 = 重演条目数）。manifest 取自 journal 头整份传入，杜绝
    /// Python 侧手工拼
    /// config_hash / data_hash / seed 的错配；`resume_replay` 的逐字段校验是
    /// 第二道门。恢复 kernel 不 attach_journal（会截断既有文件），接管续写由
    /// `resume_replay` 内部的 `Journal::resume` 完成。
    ///
    /// ponytail: 预读（manifest + 条目数）与 `resume_replay` 各解析一遍 journal，
    /// live 规模（万级行文本）可忽略；换内核状态透出 API 不值。
    #[pyo3(signature = (journal_path))]
    fn resume<'py>(&self, py: Python<'py>, journal_path: String) -> PyResult<Bound<'py, PyAny>> {
        let strategies = kernel_lock(&self.strategies, "strategies")?.clone();
        if strategies.is_empty() {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "重演需要至少一个宿主策略：journal 行情条目必须经宿主重决策才能恢复 OMS 状态",
            ));
        }
        let path = Path::new(&journal_path);
        // 预读：manifest 对齐 + 条目数；坏行在预读即报错，不带病进重演。
        // Journal::open 全量逐行读为纯 Rust IO 段，detach 释放 GIL
        let (manifest, entries) = py.detach(|| {
            Journal::open(path).map_err(|e| {
                pyo3::exceptions::PyValueError::new_err(format!(
                    "读取 journal 失败 {journal_path}: {e}"
                ))
            })
        })?;
        let manifest_d = manifest_dict(py, &manifest, entries.len())?;

        let mut registry = axon_kernel::InstrumentRegistry::new();
        for (instrument_id, _) in &strategies {
            registry
                .resolve_and_register(instrument_id, self.instrument_mode.clone())
                .map_err(|e| {
                    pyo3::exceptions::PyValueError::new_err(format!(
                        "策略 instrument_id {instrument_id} 无法注册: {e}"
                    ))
                })?;
        }
        let config = KernelConfig {
            initial_cash: self.initial_cash,
            fee_rate: self.fee_rate,
            sell_extra_fee_rate: self.sell_extra_fee_rate,
            buy_extra_fee_rate: self.buy_extra_fee_rate,
            instrument_mode: self.instrument_mode.clone(),
            instruments_by_id: registry.clone(),
            interval: self.interval.clone(),
            // 屏障期望品种留空：由 restore_frame_metadata 按 journal 条目重建
            //（传了反而压制重建语义，见 set_expected_if_empty）
            ..KernelConfig::default()
        };
        let sink = LiveSink::for_replay(self.shadow_cash)
            .with_accounting_mode(self.accounting)
            .with_instrument_ids(registry.clone());
        let mut kernel = Kernel::new(config, Box::new(sink));
        kernel.set_manifest(manifest);
        let handle = self.runtime.handle().clone();
        for (instrument_id, strategy) in &strategies {
            let instrument = registry.instrument(instrument_id).cloned().ok_or_else(|| {
                pyo3::exceptions::PyValueError::new_err(format!(
                    "策略 instrument_id {instrument_id} 缺少 Instrument 规格"
                ))
            })?;
            kernel.add_host(Box::new(BarContextSim::with_instrument_id(
                strategy.clone(),
                instrument_id.clone(),
                instrument,
                handle.clone(),
            )));
        }
        // journal 重演 + 快照抽取：kernel 为局部对象（不触碰 Python），
        // 纯 Rust 长耗时段整体 move 进闭包 detach 释放 GIL；返回构造持 GIL
        let local = py.detach(move || {
            kernel.resume_replay(path).map_err(|e| {
                pyo3::exceptions::PyRuntimeError::new_err(format!("journal 重演失败: {e}"))
            })?;
            let live_sink = kernel
                .sink()
                .as_any()
                .downcast_ref::<LiveSink>()
                .ok_or_else(|| {
                    pyo3::exceptions::PyRuntimeError::new_err(
                        "内核 sink 不是 LiveSink，无法抽取本地快照",
                    )
                })?;
            Ok::<LocalSnapshot, PyErr>(LocalSnapshot::from_sink(live_sink))
        })?;

        let d = local_snapshot_dict(py, &local)?;
        d.set_item("manifest", manifest_d)?;
        Ok(d.into_any())
    }
}

// ── 实盘驱动器绑定（统一内核实时原语的 Python 面） ─────────────────────

/// `LocalSnapshot` → Python dict `{positions, cash, fill_ids, open_order_ids}`
///
/// `positions` / `fill_ids` / `open_order_ids` 键序固定（BTreeMap / BTreeSet），
/// 对账两侧可逐键比对。
fn local_snapshot_dict<'py>(
    py: Python<'py>,
    local: &LocalSnapshot,
) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    let positions = PyDict::new(py);
    for (k, v) in &local.positions {
        positions.set_item(k, v)?;
    }
    d.set_item("positions", positions)?;
    d.set_item("cash", local.cash)?;
    d.set_item("fill_ids", local.fill_ids.iter().collect::<Vec<_>>())?;
    d.set_item(
        "open_order_ids",
        local.open_order_ids.iter().collect::<Vec<_>>(),
    )?;
    Ok(d)
}

fn instrument_symbol(instrument: &Instrument) -> String {
    format!(
        "{}/{}",
        instrument.base().as_str(),
        instrument.quote().as_str()
    )
}

fn py_book<'py>(py: Python<'py>, book: &BookSnapshot) -> PyResult<Bound<'py, PyDict>> {
    let result = PyDict::new(py);
    let bids = PyList::empty(py);
    let asks = PyList::empty(py);
    for (levels, target) in [(&book.bids, &bids), (&book.asks, &asks)] {
        for level in levels {
            let row = PyDict::new(py);
            row.set_item("price", level.price)?;
            row.set_item("quantity", level.quantity)?;
            target.append(row)?;
        }
    }
    result.set_item("timestamp", book.timestamp)?;
    result.set_item("sequence", book.sequence)?;
    result.set_item("bids", bids)?;
    result.set_item("asks", asks)?;
    Ok(result)
}

fn py_event_context<'py>(py: Python<'py>, ctx: &HostCtx) -> PyResult<Bound<'py, PyDict>> {
    let result = PyDict::new(py);
    let positions = PyDict::new(py);
    for (instrument_id, quantity) in &ctx.positions {
        positions.set_item(instrument_id, quantity)?;
    }
    let last_price = PyDict::new(py);
    for (instrument_id, price) in &ctx.last_price {
        last_price.set_item(instrument_id, price)?;
    }
    let books = PyDict::new(py);
    for (instrument_id, book) in &ctx.books {
        books.set_item(instrument_id, py_book(py, book)?)?;
    }
    result.set_item("equity", ctx.equity)?;
    result.set_item("positions", positions)?;
    result.set_item("last_price", last_price)?;
    result.set_item("books", books)?;
    result.set_item("event_time_ns", ctx.event_time_ns)?;
    Ok(result)
}

fn py_event_base<'py>(
    py: Python<'py>,
    event_type: &str,
    instrument_id: &str,
    timestamp_ns: i64,
) -> PyResult<Bound<'py, PyDict>> {
    let event = PyDict::new(py);
    event.set_item("type", event_type)?;
    event.set_item("instrument_id", instrument_id)?;
    event.set_item("timestamp_ns", timestamp_ns)?;
    Ok(event)
}

fn py_order_event<'py>(
    py: Python<'py>,
    view: &OrderEventView,
    instrument_id: &str,
) -> PyResult<Bound<'py, PyDict>> {
    let event = py_event_base(py, "order", instrument_id, view.ts)?;
    event.set_item("order_id", view.order_id)?;
    match &view.action {
        OrderAction::Submitted(order) => {
            event.set_item("status", "submitted")?;
            event.set_item("side", format!("{:?}", order.side).to_lowercase())?;
            event.set_item("quantity", order.quantity.as_f64())?;
            let price = match &order.order_type {
                axon_core::OrderType::Limit { price }
                | axon_core::OrderType::StopLimit { price, .. } => Some(price.as_f64()),
                _ => None,
            };
            event.set_item("price", price)?;
            event.set_item("order_type", format!("{:?}", order.order_type))?;
        }
        OrderAction::Cancelled(_) => event.set_item("status", "cancelled")?,
        OrderAction::Modified { new_quantity, .. } => {
            event.set_item("status", "modified")?;
            event.set_item("new_quantity", new_quantity.as_f64())?;
        }
        OrderAction::Rejected { reason, .. } => {
            event.set_item("status", "rejected")?;
            event.set_item("reason", reason)?;
        }
        _ => {
            // core 的非穷尽订单状态：未知变体不向 Python 编造状态。
            event.set_item("status", "unknown")?;
        }
    }
    Ok(event)
}

fn py_fill_event<'py>(
    py: Python<'py>,
    view: &FillEventView,
    instrument_id: &str,
) -> PyResult<Bound<'py, PyDict>> {
    let event = py_event_base(py, "fill", instrument_id, view.ts)?;
    event.set_item("price", view.price)?;
    event.set_item("quantity", view.quantity)?;
    event.set_item(
        "side",
        view.side.map(|side| format!("{side:?}").to_lowercase()),
    )?;
    event.set_item("buyer_order_id", view.buyer_order_id)?;
    event.set_item("seller_order_id", view.seller_order_id)?;
    event.set_item("fill_id", view.fill_id)?;
    event.set_item("taker_order_id", view.taker_order_id)?;
    event.set_item("maker_order_id", view.maker_order_id)?;
    Ok(event)
}

/// Python 事件桥：bar 决策仍委托 BarContextSim，其余事件显式 opt-in。
struct PythonEventHost {
    bars: BarContextSim,
    instrument: Instrument,
    instrument_id: String,
    callback: Py<PyAny>,
    name: String,
    warned_failures: u32,
}

impl PythonEventHost {
    fn new(
        bars: BarContextSim,
        instrument: Instrument,
        instrument_id: String,
        callback: Py<PyAny>,
    ) -> Self {
        let name = bars.name().to_string();
        Self {
            bars,
            instrument,
            instrument_id,
            callback,
            name,
            warned_failures: 0,
        }
    }

    fn instrument_matches(
        &self,
        instrument_id: Option<&str>,
        instrument: Option<&Instrument>,
    ) -> bool {
        match instrument_id {
            Some(id) => id == self.instrument_id,
            // 仅旧 journal / 缺身份事件允许确定性 legacy 规格匹配。
            None => instrument == Some(&self.instrument),
        }
    }

    fn dispatch(&mut self, py: Python<'_>, method: &str, event: Bound<'_, PyDict>, ctx: &HostCtx) {
        let context = match py_event_context(py, ctx) {
            Ok(context) => context,
            Err(error) => {
                tracing::warn!(host = %self.name, method, %error, "构造 Python 事件上下文失败");
                return;
            }
        };
        let callback = self.callback.bind(py);
        if !callback.hasattr(method).unwrap_or(false) {
            return;
        }
        if let Err(error) = callback.call_method1(method, (event, context)) {
            // 前三次保留完整告警，之后降为 debug；策略异常不能终止 driver。
            if self.warned_failures < 3 {
                tracing::warn!(
                    host = %self.name,
                    method,
                    %error,
                    "Python 事件回调失败，已忽略并继续"
                );
                self.warned_failures += 1;
            } else {
                tracing::debug!(host = %self.name, method, %error, "Python 事件回调仍失败");
            }
        }
    }
}

impl StrategyHost for PythonEventHost {
    fn name(&self) -> &str {
        &self.name
    }

    fn on_event(
        &mut self,
        ev: &axon_kernel::BarClosedEvent<'_>,
        ctx: &HostCtx,
    ) -> Vec<axon_kernel::OrderIntent> {
        self.bars.on_event(ev, ctx)
    }

    fn on_trade(&mut self, ev: &TradeEvent<'_>, ctx: &HostCtx) -> Vec<axon_kernel::OrderIntent> {
        if !self.instrument_matches(Some(ev.instrument_id), Some(ev.instrument)) {
            return Vec::new();
        }
        Python::attach(|py| {
            let Ok(event) = py_event_base(py, "trade", ev.instrument_id, ev.ts) else {
                return;
            };
            let _ = event.set_item("price", ev.price);
            let _ = event.set_item("quantity", ev.quantity);
            let _ = event.set_item("is_buy", ev.is_buy);
            self.dispatch(py, "on_trade", event, ctx);
        });
        Vec::new()
    }

    fn on_quote(&mut self, ev: &QuoteEvent<'_>, ctx: &HostCtx) -> Vec<axon_kernel::OrderIntent> {
        if !self.instrument_matches(Some(ev.instrument_id), Some(ev.instrument)) {
            return Vec::new();
        }
        Python::attach(|py| {
            let Ok(event) = py_event_base(py, "quote", ev.instrument_id, ev.ts) else {
                return;
            };
            if let Ok(book) = py_book(py, ev.book) {
                let _ = event.set_item("book", book);
            }
            self.dispatch(py, "on_quote", event, ctx);
        });
        Vec::new()
    }

    fn on_order(&mut self, ev: &OrderEventView, ctx: &HostCtx) -> Vec<axon_kernel::OrderIntent> {
        if !self.instrument_matches(ev.instrument_id.as_deref(), ev.instrument.as_ref()) {
            return Vec::new();
        }
        Python::attach(|py| {
            let instrument_id = ev.instrument_id.as_deref().unwrap_or(&self.instrument_id);
            if let Ok(event) = py_order_event(py, ev, instrument_id) {
                self.dispatch(py, "on_order", event, ctx);
            }
        });
        Vec::new()
    }

    fn on_fill(&mut self, ev: &FillEventView, ctx: &HostCtx) -> Vec<axon_kernel::OrderIntent> {
        if !self.instrument_matches(ev.instrument_id.as_deref(), ev.instrument.as_ref()) {
            return Vec::new();
        }
        Python::attach(|py| {
            let instrument_id = ev.instrument_id.as_deref().unwrap_or(&self.instrument_id);
            if let Ok(event) = py_fill_event(py, ev, instrument_id) {
                self.dispatch(py, "on_fill", event, ctx);
            }
        });
        Vec::new()
    }
}

/// 从注册容器组装宿主列表（start / resume 共用）
///
/// RL host 每次调用重建：自带逐 bar 历史窗口，复用会把上一次窗口带进
/// 下一次观测（与 `PyKernel.run` 同口径）。
fn live_hosts(driver: &PyLiveDriver, py: Python<'_>) -> PyResult<Vec<Box<dyn StrategyHost>>> {
    let strategies = clone_driver_strategies(&kernel_lock(&driver.strategies, "strategies")?, py);
    host_chain(
        &driver.instrument_mode,
        &driver.registry,
        &strategies,
        &driver.rl_strategies,
        driver.runtime.handle().clone(),
        py,
    )
}

/// hosts 组装的公共主体（PyLiveDriver / PyPaperDriver 同构）
///
/// 规则策略包 `BarContextSim`（逐 bar 累积上下文，由 handle 驱动异步
/// decide()）；RL 规格重建 `RLStrategyHost`。
type RegisteredDriverStrategy = (String, Arc<dyn Strategy>, Option<Py<PyAny>>);

fn host_chain(
    _mode: &InstrumentMode,
    registry: &axon_kernel::InstrumentRegistry,
    strategies: &[RegisteredDriverStrategy],
    rl_strategies: &Mutex<Vec<RlStrategySpec>>,
    handle: tokio::runtime::Handle,
    py: Python<'_>,
) -> PyResult<Vec<Box<dyn StrategyHost>>> {
    let mut hosts: Vec<Box<dyn StrategyHost>> = Vec::with_capacity(strategies.len());
    for (instrument_id, s, callback) in strategies {
        let instrument = registry.instrument(instrument_id).cloned().ok_or_else(|| {
            pyo3::exceptions::PyValueError::new_err(format!(
                "策略 instrument_id {instrument_id} 未在驱动合约列表中注册"
            ))
        })?;
        let bars = BarContextSim::with_instrument_id(
            s.clone(),
            instrument_id.clone(),
            instrument.clone(),
            handle.clone(),
        );
        let host: Box<dyn StrategyHost> = match callback {
            Some(callback) => Box::new(PythonEventHost::new(
                bars,
                instrument,
                instrument_id.clone(),
                callback.clone_ref(py),
            )),
            None => Box::new(bars),
        };
        hosts.push(host);
    }
    let rl_strategies = kernel_lock(rl_strategies, "rl strategies")?;
    for spec in rl_strategies.iter() {
        let backend = PyRatioBackend::new(spec.predict.clone_ref(py), spec.model_id.clone());
        let host = RLStrategyHost::with_instrument_id(
            Box::new(backend),
            spec.spec.clone(),
            spec.instrument_id.clone(),
            spec.instrument.clone(),
            spec.action_space.clone(),
        )
        .map_err(|e| {
            pyo3::exceptions::PyValueError::new_err(format!(
                "构造 RL host 失败 (model={}): {e}",
                spec.model_id
            ))
        })?;
        hosts.push(Box::new(host));
    }
    Ok(hosts)
}

/// paper/live 注册快照需要克隆 Python 对象；只在持有 GIL 时调用。
fn clone_driver_strategies(
    strategies: &[RegisteredDriverStrategy],
    py: Python<'_>,
) -> Vec<RegisteredDriverStrategy> {
    strategies
        .iter()
        .map(|(symbol, strategy, callback)| {
            (
                symbol.clone(),
                strategy.clone(),
                callback.as_ref().map(|object| object.clone_ref(py)),
            )
        })
        .collect()
}

/// 实盘驱动器：统一内核实时原语的 Python 面
///
/// 装配链：WS 行情 fan-out → KernelPump → Kernel（实时步进）→ LiveSink
/// （下单与回报簿记）。数据是拉取式：每 `tick()` 尾部拉一次 WS 消息，
/// 回报账面落定落后一拍（two-tick 语义）。
///
/// v1 边界（`LiveDriver::new` 构造期强制）：仅永续合约（Swap）+ 钱包口径
/// （Wallet）。adapter 由内部自建（收 `ExchangeConfig`），连接生命周期归
/// driver（connect 成败皆可重试）。崩溃恢复走 `resume`：journal 重演 →
/// 三路对账 → 守卫放行；纯重演子集（无交易所）见 `LiveRecovery`。
#[pyclass(name = "LiveDriver", module = "axon_worker")]
pub struct PyLiveDriver {
    /// 装配原料（add_rl_strategy 品种解析 + hosts 组装共用）
    instrument_mode: InstrumentMode,
    /// 完整统一 ID ↔ Instrument/raw 映射。
    registry: axon_kernel::InstrumentRegistry,
    /// 规则策略容器（攒列表、start/resume 时构造 hosts）；第三项为可选事件对象
    strategies: Mutex<Vec<RegisteredDriverStrategy>>,
    rl_strategies: Mutex<Vec<RlStrategySpec>>,
    /// 核心 driver；构造期即建成（adapter 封装 + v1 校验在 new 里发生）
    inner: Mutex<LiveDriver>,
    /// 驱动策略 decide() 的 runtime；Kernel 主回路本身是同步的
    runtime: tokio::runtime::Runtime,
}

#[pymethods]
impl PyLiveDriver {
    /// adapter 裸建后封进 tokio Mutex 的 trait object：gateway（自建 runtime）
    /// 接管其全部异步调用，绑定层不再直接触碰 adapter
    #[allow(clippy::too_many_arguments)]
    #[new]
    #[pyo3(signature = (config, instrument_ids, initial_cash=100000.0, shadow_cash=None, accounting="wallet".to_string(), futures=true, settle=None, contract_size=1.0, interval="1m".to_string(), fee_rate=None, existing_positions=None, min_notional=0.0, raw_symbols=None, equity=false))]
    fn new(
        config: PyExchangeConfig,
        instrument_ids: Vec<String>,
        initial_cash: f64,
        shadow_cash: Option<f64>,
        accounting: String,
        futures: bool,
        settle: Option<String>,
        contract_size: f64,
        interval: String,
        fee_rate: Option<f64>,
        existing_positions: Option<String>,
        min_notional: f64,
        raw_symbols: Option<Vec<String>>,
        equity: bool,
    ) -> PyResult<Self> {
        if !initial_cash.is_finite() || initial_cash <= 0.0 {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "initial_cash 必须是正有限数，收到: {initial_cash}"
            )));
        }
        let shadow_cash = shadow_cash.unwrap_or(initial_cash);
        if !shadow_cash.is_finite() || shadow_cash < 0.0 {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "shadow_cash 必须是有限非负数，收到: {shadow_cash}"
            )));
        }
        // `None` = 引擎默认费率；负数 / NaN 会让手续费累计失真，构造期拒绝
        let fee_rate = match fee_rate {
            None => KernelConfig::default().fee_rate,
            Some(rate) if rate.is_finite() && rate >= 0.0 => rate,
            Some(rate) => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "fee_rate 必须是有限非负数，收到: {rate}"
                )));
            }
        };
        let accounting_mode = match accounting.as_str() {
            "cash" => AccountingMode::Cash,
            "wallet" => AccountingMode::Wallet,
            other => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "unknown accounting: {other} (expected 'cash' / 'wallet')"
                )));
            }
        };
        let existing_positions = match existing_positions.as_deref() {
            None | Some("adopt") => ExistingPositions::Adopt,
            Some("reject") => ExistingPositions::Reject,
            Some(other) => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "unknown existing_positions: {other} (expected 'adopt' / 'reject')"
                )));
            }
        };
        // 与 fee_rate 同口径：负数 / NaN 会让预检语义失真，构造期拒绝
        if !min_notional.is_finite() || min_notional < 0.0 {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "min_notional 必须是有限非负数，收到: {min_notional}"
            )));
        }
        let instrument_mode = build_instrument_mode(
            futures,
            settle.as_deref(),
            contract_size,
            equity,
            None,
            100.0,
            true,
        )?;
        let mut registry = build_python_registry(&instrument_ids, &instrument_mode)?;
        if let Some(raws) = &raw_symbols {
            if raws.len() != instrument_ids.len() {
                return Err(pyo3::exceptions::PyValueError::new_err(
                    "raw_symbols 数量必须与 instrument_ids 一致",
                ));
            }
            // 显式 raw 仅覆盖交易所代码；ID 与规格不变。
            for (id, raw) in instrument_ids.iter().zip(raws) {
                let instrument = registry.instrument(id).cloned().ok_or_else(|| {
                    pyo3::exceptions::PyValueError::new_err(format!("instrument_id {id} 未注册"))
                })?;
                registry
                    .register(axon_kernel::ResolvedInstrument {
                        instrument_id: id.clone(),
                        instrument,
                        raw_symbol: raw.clone(),
                    })
                    .map_err(pyo3::exceptions::PyValueError::new_err)?;
            }
        }
        let exchange_symbols = instrument_ids
            .iter()
            .map(|id| {
                registry.raw_symbol(id).map(str::to_string).ok_or_else(|| {
                    pyo3::exceptions::PyValueError::new_err(format!(
                        "instrument_id {id} 缺少 raw symbol 映射"
                    ))
                })
            })
            .collect::<PyResult<Vec<_>>>()?;
        let kernel_config = KernelConfig {
            initial_cash,
            fee_rate,
            instrument_mode: instrument_mode.clone(),
            instruments_by_id: registry.clone(),
            interval: interval.clone(),
            ..KernelConfig::default()
        };
        // kline 订阅粒度必须与内核 config.interval 一致（同一个 interval 字符串），
        // 否则 1h 策略会每分钟收到 1m bar 触发 on_bar（历史踩坑：订阅硬编码 1m）。
        // session 构造是 async 契约（内部纯同步、无网络副作用），而本
        // 构造线程无 ambient runtime，用下面的 runtime block_on 完成装配；
        // runtime 随后就是 Self::runtime（GC 生命周期覆盖驱动器的全部 use）。
        let runtime = tokio::runtime::Runtime::new().map_err(|e| {
            pyo3::exceptions::PyRuntimeError::new_err(format!("创建 tokio runtime 失败: {e}"))
        })?;
        // 会话由 `config.exchange_id` 分派：交易所身份是配置属性，驱动层不猜品牌。
        // Binance 行为不变（新会话 + 订阅粒度注入）；OKX 走 OkxSession（REST/WS
        // 端点与 passphrase 由 config 决定，订阅频道固定 tickers/books5/trades）。
        let exchange_id = config.inner.exchange_id;
        let session: Box<dyn ExchangeSession> = match exchange_id {
            ExchangeId::Binance => {
                let session = runtime
                    .block_on(async { BinanceSession::new(config.inner).await })
                    .map_err(|e| {
                        pyo3::exceptions::PyValueError::new_err(format!(
                            "构建 binance session 失败: {e}"
                        ))
                    })?;
                // 粒度是会话字段（订阅前必须设置）：与内核 config.interval 保持同一字符串
                session.set_kline_interval(&interval);
                Box::new(session)
            }
            ExchangeId::Okx => {
                let session = runtime
                    .block_on(async { OkxSession::new(config.inner).await })
                    .map_err(|e| {
                        pyo3::exceptions::PyValueError::new_err(format!(
                            "构建 okx session 失败: {e}"
                        ))
                    })?;
                Box::new(session)
            }
        };
        // LiveDriver::new 会校验 v1 边界（Spot / Cash / 空品种在此报错），不放行坏配置
        let mut live = LiveDriver::new(
            Arc::new(tokio::sync::Mutex::new(session)),
            kernel_config,
            accounting_mode,
            shadow_cash,
            exchange_symbols,
            existing_positions,
        )
        .map_err(pyo3::exceptions::PyValueError::new_err)?;
        // 最小名义预检（0 = 关闭，set 内部钳到非负）
        live.set_min_notional(min_notional);
        Ok(Self {
            instrument_mode,
            registry,
            strategies: Mutex::new(Vec::new()),
            rl_strategies: Mutex::new(Vec::new()),
            inner: Mutex::new(live),
            runtime,
        })
    }

    /// 注册一个宿主策略；`enable_events=True` 时转发 quote/trade/order/fill。
    #[pyo3(signature = (strategy, name=None, instrument_id=None, enable_events=false))]
    fn add_strategy(
        &self,
        strategy: &Bound<'_, PyAny>,
        name: Option<String>,
        instrument_id: Option<String>,
        enable_events: bool,
    ) -> PyResult<()> {
        let (instrument_id, s) = wrap_strategy(strategy, name, instrument_id)?;
        let callback = if enable_events {
            Some(strategy.clone().unbind())
        } else {
            None
        };
        kernel_lock(&self.strategies, "strategies")?.push((instrument_id, s, callback));
        Ok(())
    }

    /// 注册 RL 策略（校验链统一在 `build_rl_spec`，与 `Kernel.add_rl_strategy` 同口径）
    ///
    /// 文档同 `Kernel.add_rl_strategy`：`predict` 是 `(list[float]) -> float`
    /// 的目标占比回调；`stats` 是训练期归一化统计量，条数必须等于特征数。
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (predict, model_id, spec_version, window_size, features, action_space=None, instrument_id=None, stats=None))]
    fn add_rl_strategy(
        &self,
        predict: &Bound<'_, PyAny>,
        model_id: &str,
        spec_version: &str,
        window_size: usize,
        features: &Bound<'_, PyAny>,
        action_space: Option<&Bound<'_, PyDict>>,
        instrument_id: Option<&str>,
        stats: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<()> {
        let instrument_id = instrument_id.ok_or_else(|| {
            pyo3::exceptions::PyValueError::new_err(
                "add_rl_strategy 缺少 instrument_id；不再提供 symbol 默认别名",
            )
        })?;
        let spec = build_rl_spec(
            predict,
            model_id,
            spec_version,
            window_size,
            features,
            action_space,
            instrument_id,
            &self.instrument_mode,
            stats,
        )?;
        kernel_lock(&self.rl_strategies, "rl strategies")?.push(spec);
        Ok(())
    }

    fn connect(&mut self, py: Python<'_>) -> PyResult<()> {
        // connect 内部同步等待交易所连接就绪（listenKey user data stream 有 30s
        // 超时），全程持 GIL 会把整个 Python 进程冻结（FastAPI 事件循环、WS 心跳、
        // 其余 API 线程全部挂起 30s）。connect 是纯 Rust 实现（不触碰 Python 对象），
        // 用 detach 释放 GIL，只把纯数据结果带出临界区。
        py.detach(|| {
            let mut driver = kernel_lock(&self.inner, "live driver")?;
            driver
                .connect()
                .map_err(pyo3::exceptions::PyRuntimeError::new_err)
        })
    }

    /// 全新起跑：建内核、挂 journal、注册 hosts（需先 connect 成功）
    ///
    /// journal 是崩溃恢复的根基，路径必须是文件（目录会报错 fail-fast）。
    #[pyo3(signature = (journal_path))]
    fn start(&self, py: Python<'_>, journal_path: String) -> PyResult<()> {
        // 解析段：live_hosts 触碰 Py 策略对象（RL backend 持 Python callable），
        // 持 GIL 在前；journal 创建与 host 注册为纯 Rust 段，detach 释放 GIL
        let hosts = live_hosts(self, py)?;
        let path = Path::new(&journal_path);
        py.detach(|| {
            kernel_lock(&self.inner, "live driver")?
                .start(path, hosts)
                .map_err(pyo3::exceptions::PyRuntimeError::new_err)
        })
    }

    /// 崩溃恢复：journal 重演 → 本地快照 → 交易所对账 → 守卫放行
    ///
    /// 守卫拒绝（对账超容差 / fill 断裂）时报错且网关放回 driver 可整体重试；
    /// 成功返回 ReconcileReport dict（serde → `json.loads`，与 `reconcile`
    /// 的返回契约一致）。
    #[pyo3(signature = (journal_path))]
    fn resume<'py>(&self, py: Python<'py>, journal_path: String) -> PyResult<Bound<'py, PyAny>> {
        // 解析段同 start：live_hosts 持 GIL 在前；journal 重演 → 三路对账 →
        // 守卫放行为纯 Rust 长耗时段，detach 释放 GIL；返回构造（serde →
        // json.loads）持 GIL 留在临界区后
        let hosts = live_hosts(self, py)?;
        let path = Path::new(&journal_path);
        let report = py.detach(|| {
            kernel_lock(&self.inner, "live driver")?
                .resume(path, hosts)
                .map_err(pyo3::exceptions::PyRuntimeError::new_err)
        })?;
        let json_mod = py.import("json")?;
        let s = serde_json::to_string(&report).map_err(|e| {
            pyo3::exceptions::PyRuntimeError::new_err(format!("report 序列化失败: {e}"))
        })?;
        json_mod.call_method1("loads", (s,))
    }

    /// 推进一拍：泵行情 → 步进内核 → 尾部拉 WS 回报（下一拍消化）
    fn tick(&mut self, py: Python<'_>) -> PyResult<()> {
        // 全部运行状态封在 inner Mutex 内（不触碰 Py 对象），tick 泵行情
        // 为纯 Rust 长耗时段，detach 释放 GIL（与 connect 段同口径）
        py.detach(|| {
            kernel_lock(&self.inner, "live driver")?
                .tick()
                .map_err(pyo3::exceptions::PyRuntimeError::new_err)
        })
    }

    /// 本驱动装配到的交易所（`"binance"` / `"okx"`）：构造期由
    /// `ExchangeConfig.exchange_id` 分派会话后取回，供宿主核对不会装错 venue。
    #[getter]
    fn exchange_id(&self) -> PyResult<String> {
        Ok(kernel_lock(&self.inner, "live driver")?
            .exchange_id()
            .to_string())
    }

    /// 本地账面快照：`{positions, cash, fill_ids}`（需已 start/resume）
    fn snapshot<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let snap = kernel_lock(&self.inner, "live driver")?
            .snapshot()
            .map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
        local_snapshot_dict(py, &snap)
    }

    /// M5 衍生数据最近值（独立通道，不并入对账快照）：
    /// `{open_interest: {symbol: {contracts, notional, timestamp_ms}},
    ///   funding: {symbol: {rate, next_funding_ms, ts_ms}}}`
    ///
    /// OI 来自 5min 定期轮询池、funding 来自 markPrice 推流事件（均仅受管
    /// 品种）；未拍到的品种不在字典内，与账务无关只供前端表格列与诊断。
    /// notional/rate 按 Decimal→str 精度惯例出（同 depth/balance 绑定出口）。
    fn deri_view<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        // guard 必须先行绑定：deri_view 返回的引用借用 guard，链式写在同一条
        // 语句里临时 guard 会立即释放（E0716，仅在 python feature 构建路径出现）
        let kernel = kernel_lock(&self.inner, "live driver")?;
        let (open_interest, funding) = kernel.deri_view();
        let d = PyDict::new(py);
        let oi_d = PyDict::new(py);
        for (sym, oi) in open_interest.iter() {
            let item = PyDict::new(py);
            item.set_item("contracts", oi.contracts)?;
            item.set_item("notional", oi.notional.to_string())?;
            item.set_item("timestamp_ms", oi.timestamp_ms)?;
            oi_d.set_item(sym, item)?;
        }
        d.set_item("open_interest", oi_d)?;
        let fr_d = PyDict::new(py);
        for (sym, fr) in funding.iter() {
            let item = PyDict::new(py);
            item.set_item("rate", fr.rate.to_string())?;
            item.set_item("next_funding_ms", fr.next_funding_ms)?;
            item.set_item("ts_ms", fr.ts_ms)?;
            fr_d.set_item(sym, item)?;
        }
        d.set_item("funding", fr_d)?;
        Ok(d)
    }

    /// 收尾：请求 sink 终止（.flush 状态下的持仓/订单收口由内核编排决定）
    fn shutdown(&mut self, py: Python<'_>) -> PyResult<()> {
        // 同 tick：运行状态封在 inner Mutex 内，纯 Rust 段 detach 释放 GIL
        py.detach(|| {
            kernel_lock(&self.inner, "live driver")?
                .shutdown()
                .map_err(pyo3::exceptions::PyRuntimeError::new_err)
        })
    }

    /// 装配 pre-trade 风控（B3，start 前调用；未配置时驱动保持默认无风控行为）
    ///
    /// `config` 为可省略键的 dict（键见 `risk_config_from_dict`），缺省键用
    /// 引擎默认值；`max_position_value` 是单品种目标仓名义额上限（金额口径），
    /// `None` 表示不做该检查。`event_limits` 为可选的事件驱动额外限制 dict
    /// （max_intents_per_window / window_ns / max_price_deviation）。
    /// resume 恢复路径不装配风控。
    #[pyo3(signature = (config, max_position_value=None, event_limits=None))]
    fn set_risk_config(
        &self,
        config: &Bound<'_, PyDict>,
        max_position_value: Option<f64>,
        event_limits: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<()> {
        let cfg = risk_config_from_dict(config)?;
        let limits = event_limits.map(event_limits_from_dict).transpose()?;
        let mut driver = kernel_lock(&self.inner, "live driver")?;
        driver.set_risk(cfg, max_position_value);
        if let Some(limits) = limits {
            driver.set_event_risk_limits(limits);
        }
        Ok(())
    }

    /// 回灌当日盈亏（**增量**语义）：累计亏损触达 `max_daily_loss` 时熔断开仓；
    /// 未配置风控时 no-op（行为同未接线）
    fn update_risk_pnl(&self, pnl: f64) -> PyResult<()> {
        let handle = kernel_lock(&self.inner, "live driver")?
            .risk_handle()
            .cloned();
        if let Some(handle) = handle {
            handle.update_daily_pnl(pnl);
        }
        Ok(())
    }

    /// 跨日清零当日盈亏与熔断器（未配置风控时 no-op）
    fn reset_risk_daily(&self) -> PyResult<()> {
        let handle = kernel_lock(&self.inner, "live driver")?
            .risk_handle()
            .cloned();
        if let Some(handle) = handle {
            handle.reset_daily();
        }
        Ok(())
    }

    /// 风控运行时句柄是否已就绪（set_risk_config + start 后装配）；热更方法需它为真
    fn risk_assembled(&self) -> PyResult<bool> {
        Ok(kernel_lock(&self.inner, "live driver")?
            .risk_handle()
            .is_some())
    }

    /// 运行时热更风控配置与单品种名义额上限（实时生效、免重启）
    ///
    /// 阈值替换不追溯熔断激活态（已触发的熔断不因放宽而解除）；需已
    /// `set_risk_config` 装配，未装配时报错（用 `risk_assembled` 探测）。
    #[pyo3(signature = (config, max_position_value=None))]
    fn update_risk_config(
        &self,
        config: &Bound<'_, PyDict>,
        max_position_value: Option<f64>,
    ) -> PyResult<()> {
        let cfg = risk_config_from_dict(config)?;
        let handle = kernel_lock(&self.inner, "live driver")?
            .risk_handle()
            .cloned();
        let Some(handle) = handle else {
            return Err(pyo3::exceptions::PyRuntimeError::new_err(
                "风控运行时未装配（需先 set_risk_config 并 start），无法热更",
            ));
        };
        handle.update_config(cfg, max_position_value);
        Ok(())
    }

    /// 人工启停风控（实时生效）：停用后所有订单放行（含熔断态扩仓），
    /// 停用期间当日盈亏回灌照常累计；未装配时 no-op（本就无风控检查）
    fn set_risk_enabled(&self, enabled: bool) -> PyResult<()> {
        let handle = kernel_lock(&self.inner, "live driver")?
            .risk_handle()
            .cloned();
        if let Some(handle) = handle {
            handle.set_enabled(enabled);
        }
        Ok(())
    }
}

/// 纸面驱动器：PaperDriver 的 Python 面（模拟盘，纯内存账本）
///
/// 装配链对齐 [`PyLiveDriver`]（同一的 `host_chain` 组装），执行换成
/// `PaperSink` 虚拟撮合：不下真实单、无 journal / resume，账面重启即重置
/// （对齐应用层 paper 语义）。行情走 [`PyPaperDriver::feed_bar`] 手工灌
/// 收市 bar（宿主应用拉自有行情后逐根灌入）；接 testnet WS 的
/// gateway 模式只在 Rust 侧开放，需要时再把 adapter 参数补进 `new`。
#[pyclass(name = "PaperDriver", module = "axon_worker")]
pub struct PyPaperDriver {
    /// 装配原料（add_rl_strategy 品种解析 + hosts 组装共用）
    instrument_mode: InstrumentMode,
    /// 完整统一 ID ↔ Instrument/raw 映射。
    registry: axon_kernel::InstrumentRegistry,
    /// 规则策略容器（与 PyLiveDriver 同构：攒列表、start 时构造 hosts）
    strategies: Mutex<Vec<RegisteredDriverStrategy>>,
    rl_strategies: Mutex<Vec<RlStrategySpec>>,
    /// 核心 driver；构造期即建成（feed_bar / tick / snapshot 要求已 start）
    inner: Mutex<PaperDriver>,
    /// 驱动策略 decide() 的 runtime；内核主回路本身是同步的
    runtime: tokio::runtime::Runtime,
}

#[pymethods]
impl PyPaperDriver {
    /// 纯内存撮合不接交易所，`new` 无 exchange config；默认模拟盘口
    /// （`SeedLiquidity` half_spread=0.0005）保证市价单有对手价可成交
    #[new]
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (instrument_ids, initial_cash=100000.0, futures=true, settle=None, contract_size=1.0, interval="1m".to_string(), fee_rate=None, book_recording_path=None, book_replay_path=None, book_replay_rows_per_tick=1, gateway_config=None, rest_bar_source=false, raw_symbols=None, equity=false))]
    fn new(
        instrument_ids: Vec<String>,
        initial_cash: f64,
        futures: bool,
        settle: Option<String>,
        contract_size: f64,
        interval: String,
        fee_rate: Option<f64>,
        book_recording_path: Option<String>,
        book_replay_path: Option<String>,
        book_replay_rows_per_tick: i64,
        gateway_config: Option<PyExchangeConfig>,
        rest_bar_source: bool,
        raw_symbols: Option<Vec<String>>,
        equity: bool,
    ) -> PyResult<Self> {
        if !initial_cash.is_finite() || initial_cash <= 0.0 {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "initial_cash 必须是正有限数，收到: {initial_cash}"
            )));
        }
        // `None` = 引擎默认费率；负数 / NaN 会让手续费累计失真，构造期拒绝
        let fee_rate = match fee_rate {
            None => KernelConfig::default().fee_rate,
            Some(rate) if rate.is_finite() && rate >= 0.0 => rate,
            Some(rate) => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "fee_rate 必须是有限非负数，收到: {rate}"
                )));
            }
        };
        let instrument_mode = build_instrument_mode(
            futures,
            settle.as_deref(),
            contract_size,
            equity,
            None,
            100.0,
            true,
        )?;
        let mut registry = build_python_registry(&instrument_ids, &instrument_mode)?;
        if let Some(raws) = &raw_symbols {
            if raws.len() != instrument_ids.len() {
                return Err(pyo3::exceptions::PyValueError::new_err(
                    "raw_symbols 数量必须与 instrument_ids 一致",
                ));
            }
            for (id, raw) in instrument_ids.iter().zip(raws) {
                let instrument = registry.instrument(id).cloned().ok_or_else(|| {
                    pyo3::exceptions::PyValueError::new_err(format!("instrument_id {id} 未注册"))
                })?;
                registry
                    .register(axon_kernel::ResolvedInstrument {
                        instrument_id: id.clone(),
                        instrument,
                        raw_symbol: raw.clone(),
                    })
                    .map_err(pyo3::exceptions::PyValueError::new_err)?;
            }
        }
        let config = KernelConfig {
            initial_cash,
            fee_rate,
            instrument_mode: instrument_mode.clone(),
            instruments_by_id: registry.clone(),
            interval: interval.clone(),
            ..KernelConfig::default()
        };
        if book_recording_path.is_some() && book_replay_path.is_some() {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "book_recording_path 与 book_replay_path 不能同时配置",
            ));
        }
        if book_replay_rows_per_tick < 0 {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "book_replay_rows_per_tick 必须是非负整数，收到: {book_replay_rows_per_tick}"
            )));
        }
        // gateway 构造只创建 session（无网络）；真正连接由 Python connect() 完成。
        // runtime 必须先于 session 创建，生命周期覆盖 driver 的全部使用。
        let runtime = tokio::runtime::Runtime::new().map_err(|e| {
            pyo3::exceptions::PyRuntimeError::new_err(format!("创建 tokio runtime 失败: {e}"))
        })?;
        let session = match gateway_config {
            Some(gateway_config) => {
                if book_replay_path.is_some() {
                    return Err(pyo3::exceptions::PyValueError::new_err(
                        "簿文件回放不能与 gateway 实时行情同时使用",
                    ));
                }
                let session = runtime
                    .block_on(BinanceSession::new_public_market(
                        gateway_config.inner,
                        false,
                    ))
                    .map_err(|e| {
                        pyo3::exceptions::PyValueError::new_err(format!(
                            "构建公开行情 session 失败: {e}"
                        ))
                    })?;
                session.set_kline_interval(&interval);
                Some(Arc::new(tokio::sync::Mutex::new(
                    Box::new(session) as Box<dyn ExchangeSession>
                )))
            }
            None => None,
        };
        let raw_symbols = instrument_ids
            .iter()
            .map(|id| {
                registry.raw_symbol(id).map(str::to_string).ok_or_else(|| {
                    pyo3::exceptions::PyValueError::new_err(format!(
                        "instrument_id {id} 缺少 raw symbol 映射"
                    ))
                })
            })
            .collect::<PyResult<Vec<_>>>()?;
        let mut paper = PaperDriver::new_with_instrument_ids(
            session,
            config,
            instrument_ids,
            Some(raw_symbols),
        )
        .map_err(pyo3::exceptions::PyValueError::new_err)?;
        paper.set_rest_bar_source(rest_bar_source);
        if let Some(path) = book_recording_path {
            paper = paper
                .with_book_recording(Path::new(&path))
                .map_err(pyo3::exceptions::PyValueError::new_err)?;
        }
        if let Some(path) = book_replay_path {
            paper = paper
                .with_book_replay(Path::new(&path), book_replay_rows_per_tick as usize)
                .map_err(pyo3::exceptions::PyValueError::new_err)?;
        }
        Ok(Self {
            instrument_mode,
            registry,
            strategies: Mutex::new(Vec::new()),
            rl_strategies: Mutex::new(Vec::new()),
            inner: Mutex::new(paper),
            runtime,
        })
    }

    /// 连接公开行情 gateway；feed_bar/replay 模式为 no-op。
    fn connect(&mut self, py: Python<'_>) -> PyResult<()> {
        py.detach(|| {
            kernel_lock(&self.inner, "paper driver")?
                .connect()
                .map_err(pyo3::exceptions::PyRuntimeError::new_err)
        })
    }

    /// 注册一个宿主策略；`enable_events=True` 时转发 quote/trade/order/fill。
    #[pyo3(signature = (strategy, name=None, instrument_id=None, enable_events=false))]
    fn add_strategy(
        &self,
        strategy: &Bound<'_, PyAny>,
        name: Option<String>,
        instrument_id: Option<String>,
        enable_events: bool,
    ) -> PyResult<()> {
        let (instrument_id, s) = wrap_strategy(strategy, name, instrument_id)?;
        let callback = if enable_events {
            Some(strategy.clone().unbind())
        } else {
            None
        };
        kernel_lock(&self.strategies, "strategies")?.push((instrument_id, s, callback));
        Ok(())
    }

    /// 注册 RL 策略（校验链统一在 `build_rl_spec`，与 `LiveDriver` 同口径）
    ///
    /// `predict` 是 `(list[float]) -> float` 的目标权益占比回调；`stats` 是
    /// 训练期归一化统计量，条数必须等于特征数。
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (predict, model_id, spec_version, window_size, features, action_space=None, instrument_id=None, stats=None))]
    fn add_rl_strategy(
        &self,
        predict: &Bound<'_, PyAny>,
        model_id: &str,
        spec_version: &str,
        window_size: usize,
        features: &Bound<'_, PyAny>,
        action_space: Option<&Bound<'_, PyDict>>,
        instrument_id: Option<&str>,
        stats: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<()> {
        let instrument_id = instrument_id.ok_or_else(|| {
            pyo3::exceptions::PyValueError::new_err(
                "add_rl_strategy 缺少 instrument_id；不再提供 symbol 默认别名",
            )
        })?;
        let spec = build_rl_spec(
            predict,
            model_id,
            spec_version,
            window_size,
            features,
            action_space,
            instrument_id,
            &self.instrument_mode,
            stats,
        )?;
        kernel_lock(&self.rl_strategies, "rl strategies")?.push(spec);
        Ok(())
    }

    /// 起跑：建内核（PaperSink 虚拟撮合）、注册 hosts（无外部连接，直接 start）
    fn start(&self, py: Python<'_>) -> PyResult<()> {
        let strategies = clone_driver_strategies(&kernel_lock(&self.strategies, "strategies")?, py);
        let hosts = host_chain(
            &self.instrument_mode,
            &self.registry,
            &strategies,
            &self.rl_strategies,
            self.runtime.handle().clone(),
            py,
        )?;
        kernel_lock(&self.inner, "paper driver")?
            .start(hosts)
            .map_err(pyo3::exceptions::PyRuntimeError::new_err)
    }

    /// 手工灌一根收市 bar（feed_bar 驱动模式）
    ///
    /// `timestamp` 为 bar 开市时刻（纳秒），事件时间戳 = 收市时刻（防前视）；
    /// `instrument_id` 必须是 `new` 时声明过的统一身份。调用后需 `tick()` 步进。
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (instrument_id, timestamp, open, high, low, close, volume))]
    fn feed_bar(
        &mut self,
        instrument_id: &str,
        timestamp: i64,
        open: f64,
        high: f64,
        low: f64,
        close: f64,
        volume: f64,
    ) -> PyResult<()> {
        kernel_lock(&self.inner, "paper driver")?
            .feed_bar(instrument_id, timestamp, open, high, low, close, volume)
            .map_err(pyo3::exceptions::PyRuntimeError::new_err)
    }

    /// 推进一拍：步进消化已灌事件（多品种时栅栏未齐则空转等待）
    fn tick(&mut self) -> PyResult<()> {
        kernel_lock(&self.inner, "paper driver")?
            .tick()
            .map_err(pyo3::exceptions::PyRuntimeError::new_err)
    }

    /// 运行中账面快照：`{equity, positions}`
    ///
    /// equity = 现金 + 持仓按最近价盯市；positions key = 完整 `instrument_id`、
    /// 值 = 净持仓数量（非零仓才出现在 dict 里）。
    fn snapshot<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let snap = kernel_lock(&self.inner, "paper driver")?
            .snapshot()
            .map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
        let dict = PyDict::new(py);
        dict.set_item("equity", snap.equity)?;
        let positions = PyDict::new(py);
        for (key, qty) in &snap.positions {
            positions.set_item(key, qty)?;
        }
        dict.set_item("positions", positions)?;
        Ok(dict)
    }

    /// 运行期成交增量读取：`list[dict]`，字段与 `BacktestResult.fills_detail` 一致
    ///
    /// `cursor` 传上次游标即可增量拉新：fill_id = fills_detail 下标，全局唯一且
    /// 单调递增，调用方拉走后把游标推进返回 len。越界游标安全为空；
    /// paper 账纯内存、重启即清零，游标随之从 0 重新开始。
    #[pyo3(signature = (cursor = 0))]
    fn fills_since<'py>(&self, py: Python<'py>, cursor: usize) -> PyResult<Bound<'py, PyList>> {
        let fills = kernel_lock(&self.inner, "paper driver")?
            .fills_since(cursor)
            .map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
        let list = PyList::empty(py);
        for fr in &fills {
            list.append(fill_record_dict(py, fr)?)?;
        }
        Ok(list)
    }

    /// 运行期已配对交易增量读取：`list[dict]`，字段与 `BacktestResult.trades` 一致
    ///
    /// `cursor` 传上次游标即可增量拉新：游标 = 引擎已配对交易下标（只在完全
    /// 平仓/反手时 append），调用方拉走后推进返回 len；越界游标安全为空，
    /// paper 账重启即清零、游标从 0 重新开始。
    #[pyo3(signature = (cursor = 0))]
    fn trades_since<'py>(&self, py: Python<'py>, cursor: usize) -> PyResult<Bound<'py, PyList>> {
        let trades = kernel_lock(&self.inner, "paper driver")?
            .trades_since(cursor)
            .map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
        let list = PyList::empty(py);
        for tr in &trades {
            let d = PyDict::new(py);
            d.set_item("timestamp_ns", tr.trade.timestamp.nanos)?;
            d.set_item("price", tr.trade.price.as_f64())?;
            d.set_item("quantity", tr.trade.quantity.as_f64())?;
            d.set_item("buyer_order_id", tr.trade.buyer_order_id)?;
            d.set_item("seller_order_id", tr.trade.seller_order_id)?;
            d.set_item("realized_pnl", tr.realized_pnl as f64 / 1e6)?;
            d.set_item("commission", tr.commission as f64 / 1e6)?;
            d.set_item("net_quantity", tr.net_quantity as f64 / 1e6)?;
            d.set_item("entry_price", tr.entry_price as f64 / 1e6)?;
            d.set_item("entry_time_ns", tr.entry_time_ns)?;
            d.set_item("instrument", instrument_to_tuple(py, &tr.instrument)?)?;
            d.set_item("instrument_id", tr.effective_instrument_id())?;
            d.set_item("entry_fill_ids", tr.entry_fill_ids.clone())?;
            d.set_item("exit_fill_ids", tr.exit_fill_ids.clone())?;
            list.append(d)?;
        }
        Ok(list)
    }

    /// 收尾：paper 账纯内存、无外部挂起资源，幂等 no-op（保持接口对称）
    fn shutdown(&mut self) -> PyResult<()> {
        kernel_lock(&self.inner, "paper driver")?
            .shutdown()
            .map_err(pyo3::exceptions::PyRuntimeError::new_err)
    }

    /// 装配 pre-trade 风控（B3，start 前调用；未配置时驱动保持默认无风控行为）
    ///
    /// 参数语义与 `LiveDriver.set_risk_config` 一致（含可选 event_limits）。
    #[pyo3(signature = (config, max_position_value=None, event_limits=None))]
    fn set_risk_config(
        &self,
        config: &Bound<'_, PyDict>,
        max_position_value: Option<f64>,
        event_limits: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<()> {
        let cfg = risk_config_from_dict(config)?;
        let limits = event_limits.map(event_limits_from_dict).transpose()?;
        let mut driver = kernel_lock(&self.inner, "paper driver")?;
        driver.set_risk(cfg, max_position_value);
        if let Some(limits) = limits {
            driver.set_event_risk_limits(limits);
        }
        Ok(())
    }

    /// 回灌当日盈亏（**增量**语义，paper 由 equity 差值法在 Python 侧算 delta）；
    /// 未配置风控时 no-op
    fn update_risk_pnl(&self, pnl: f64) -> PyResult<()> {
        let handle = kernel_lock(&self.inner, "paper driver")?
            .risk_handle()
            .cloned();
        if let Some(handle) = handle {
            handle.update_daily_pnl(pnl);
        }
        Ok(())
    }

    /// 跨日清零当日盈亏与熔断器（未配置风控时 no-op）
    fn reset_risk_daily(&self) -> PyResult<()> {
        let handle = kernel_lock(&self.inner, "paper driver")?
            .risk_handle()
            .cloned();
        if let Some(handle) = handle {
            handle.reset_daily();
        }
        Ok(())
    }

    /// 风控运行时句柄是否已就绪（set_risk_config + start 后装配）；热更方法需它为真
    fn risk_assembled(&self) -> PyResult<bool> {
        Ok(kernel_lock(&self.inner, "paper driver")?
            .risk_handle()
            .is_some())
    }

    /// 运行时热更风控配置与单品种名义额上限（实时生效、免重启）
    ///
    /// 阈值替换不追溯熔断激活态（已触发的熔断不因放宽而解除）；需已
    /// `set_risk_config` 装配，未装配时报错（用 `risk_assembled` 探测）。
    #[pyo3(signature = (config, max_position_value=None))]
    fn update_risk_config(
        &self,
        config: &Bound<'_, PyDict>,
        max_position_value: Option<f64>,
    ) -> PyResult<()> {
        let cfg = risk_config_from_dict(config)?;
        let handle = kernel_lock(&self.inner, "paper driver")?
            .risk_handle()
            .cloned();
        let Some(handle) = handle else {
            return Err(pyo3::exceptions::PyRuntimeError::new_err(
                "风控运行时未装配（需先 set_risk_config 并 start），无法热更",
            ));
        };
        handle.update_config(cfg, max_position_value);
        Ok(())
    }

    /// 人工启停风控（实时生效）：停用后所有订单放行（含熔断态扩仓），
    /// 停用期间当日盈亏回灌照常累计；未装配时 no-op（本就无风控检查）
    fn set_risk_enabled(&self, enabled: bool) -> PyResult<()> {
        let handle = kernel_lock(&self.inner, "paper driver")?
            .risk_handle()
            .cloned();
        if let Some(handle) = handle {
            handle.set_enabled(enabled);
        }
        Ok(())
    }
}

/// 只读探查 journal 头 manifest（不接管文件、不重演）
///
/// 供恢复前预检（journal 是否可读 / 归档 manifest 指纹）；任何坏行直接报错，
/// 与 `Journal::open` 的全量严格口径一致。
#[pyfunction]
#[pyo3(signature = (path))]
fn read_manifest(py: Python<'_>, path: String) -> PyResult<Bound<'_, PyAny>> {
    // Journal::open 全量逐行读 journal 为纯 Rust IO/解析段（path 已物化），
    // detach 释放 GIL；manifest_dict 返回构造持 GIL
    let (manifest, entries) = py.detach(|| {
        Journal::open(Path::new(&path)).map_err(|e| {
            pyo3::exceptions::PyValueError::new_err(format!("读取 journal 失败 {path}: {e}"))
        })
    })?;
    manifest_dict(py, &manifest, entries.len())
}

/// 三路对账：`local`（`resume()` 返回的快照）vs `venue`（交易所流水组装）
///
/// 只报告不修账。`position_tolerance` / `cash_tolerance` 缺省走引擎默认
///（1e-8 / 1e-6）；负容差会把「差异必报」退化成「永不报」，构造期拒绝。
/// `local` 可直接传 `resume()` 的返回值（多出的 entries / manifest 键被忽略）。
/// `venue` 可带可选键 `open_orders_verified`（缺省 `false`）：只有真实拉过
/// 在挂单才声明 `true`，否则跳过挂单差集比对并在报告标注 `open_orders_unverified`。
#[pyfunction]
#[pyo3(name = "reconcile", signature = (local, venue, position_tolerance=None, cash_tolerance=None))]
fn reconcile_snapshots<'py>(
    py: Python<'py>,
    local: &Bound<'_, PyAny>,
    venue: &Bound<'_, PyAny>,
    position_tolerance: Option<f64>,
    cash_tolerance: Option<f64>,
) -> PyResult<Bound<'py, PyAny>> {
    let mut config = ReconcileConfig::default();
    for (name, value, target) in [
        (
            "position_tolerance",
            position_tolerance,
            &mut config.position_tolerance,
        ),
        ("cash_tolerance", cash_tolerance, &mut config.cash_tolerance),
    ] {
        let Some(t) = value else { continue };
        if !t.is_finite() || t < 0.0 {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "{name} 必须是有限非负数，收到: {t}"
            )));
        }
        *target = t;
    }
    let (positions, cash, fill_ids, open_order_ids, _) =
        snapshot_from_dict(local.cast::<PyDict>()?)?;
    let local = LocalSnapshot {
        positions,
        cash,
        fill_ids,
        open_order_ids,
    };
    // venue 侧第 5 元 open_orders_verified 生效：未声明即按未拉取挂单处理
    let (positions, cash, fill_ids, open_order_ids, open_orders_verified) =
        snapshot_from_dict(venue.cast::<PyDict>()?)?;
    let venue = VenueSnapshot {
        positions,
        cash,
        fill_ids,
        open_order_ids,
        open_orders_verified,
    };
    let report = reconcile_impl(&local, &venue, &config);
    let json_mod = py.import("json")?;
    let s = serde_json::to_string(&report).map_err(|e| {
        pyo3::exceptions::PyRuntimeError::new_err(format!("report 序列化失败: {e}"))
    })?;
    json_mod.call_method1("loads", (s,))
}

/// 恢复门禁（Rust 侧 `resume_guard` 语义原样透传，不在 Python 侧重写）
///
/// 持仓 break 或现金 break → `ValueError` 禁止自动续跑；仅成交差异 → 放行，
/// 但调用方必须告警人工核对（交易所侧在崩溃窗口内可能已发生 journal 之外的
/// 状态变化）。`report` 形状以 serde 契约为准（`reconcile()` 的返回值可直接
/// 传入）。
#[pyfunction]
#[pyo3(name = "resume_guard", signature = (report))]
fn enforce_resume_guard(py: Python<'_>, report: &Bound<'_, PyAny>) -> PyResult<()> {
    let json_mod = py.import("json")?;
    let value = dict_to_json_value(&json_mod, report)?;
    let parsed: ReconcileReport = serde_json::from_value(value).map_err(|e| {
        pyo3::exceptions::PyValueError::new_err(format!(
            "report 不符合 ReconcileReport serde 契约: {e}"
        ))
    })?;
    resume_guard_impl(&parsed)
        .map_err(|e| pyo3::exceptions::PyValueError::new_err(format!("恢复门禁: {e}")))
}

/// `Kernel` 的可变状态加锁（统一错误信息，避免每处复制 map_err）
fn kernel_lock<'a, T>(m: &'a Mutex<T>, what: &str) -> PyResult<MutexGuard<'a, T>> {
    m.lock().map_err(|e| {
        pyo3::exceptions::PyRuntimeError::new_err(format!("Kernel {what} lock 失败: {e}"))
    })
}

/// 解析可选的事件驱动风控限制 dict（缺省字段 = 关闭/默认窗口）
fn event_limits_from_dict(dict: &Bound<'_, PyDict>) -> PyResult<EventRiskLimits> {
    let mut limits = EventRiskLimits::default();
    for (key, value) in dict.iter() {
        let key: String = key.extract()?;
        match key.as_str() {
            "max_intents_per_window" => {
                limits.max_intents_per_window = if value.is_none() {
                    None
                } else {
                    Some(value.extract()?)
                };
            }
            "window_ns" => limits.window_ns = value.extract()?,
            "max_price_deviation" => {
                limits.max_price_deviation = if value.is_none() {
                    None
                } else {
                    Some(value.extract()?)
                };
            }
            other => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "未知事件风控配置键 `{other}`（可用键: max_intents_per_window / \
                     window_ns / max_price_deviation）"
                )));
            }
        }
    }
    Ok(limits)
}

/// 风控配置 dict → `RiskConfig`（B3）：缺省键用引擎默认值，未知键直接报错
/// （防调用方拼错键名后静默走默认值）
fn risk_config_from_dict(dict: &Bound<'_, PyDict>) -> PyResult<RiskConfig> {
    let mut cfg = RiskConfig::default();
    for (key, value) in dict.iter() {
        let key: String = key.extract()?;
        match key.as_str() {
            "max_order_value" => cfg.max_order_value = value.extract()?,
            "max_daily_loss" => cfg.max_daily_loss = value.extract()?,
            "max_leverage" => cfg.max_leverage = value.extract()?,
            "max_drawdown" => cfg.max_drawdown = value.extract()?,
            "circuit_breaker_cooldown_secs" => {
                let secs: u64 = value.extract()?;
                cfg.circuit_breaker_cooldown = std::time::Duration::from_secs(secs);
            }
            other => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "未知风控配置键 `{other}`（可用键: max_order_value / max_daily_loss / \
                     max_leverage / max_drawdown / circuit_breaker_cooldown_secs）"
                )));
            }
        }
    }
    Ok(cfg)
}

/// futures / settle / contract_size / equity(+规格) → 品种撮合口径
fn build_instrument_mode(
    futures: bool,
    settle: Option<&str>,
    contract_size: f64,
    equity: bool,
    equity_currency: Option<&str>,
    equity_lot_size: f64,
    equity_t_plus_one: bool,
) -> PyResult<InstrumentMode> {
    if equity {
        if futures {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "equity 与 futures 不能同时为 true：股票与永续合约是不同品种口径",
            ));
        }
        return Ok(InstrumentMode::Equity {
            currency: Symbol::from(equity_currency.unwrap_or("CNY")),
            lot_size: equity_lot_size,
            t_plus_one: equity_t_plus_one,
        });
    }
    if !futures {
        return Ok(InstrumentMode::Spot);
    }
    Ok(InstrumentMode::Swap {
        settle: parse_settle(settle)?,
        contract_size,
    })
}

/// 结算方式字符串 → `SwapSettle`（缺省 `usd_margin`）
fn parse_settle(settle: Option<&str>) -> PyResult<SwapSettle> {
    match settle.unwrap_or("usd_margin") {
        "usd_margin" => Ok(SwapSettle::UsdMargin),
        "coin_margin" => Ok(SwapSettle::CoinMargin),
        other => Err(pyo3::exceptions::PyValueError::new_err(format!(
            "unknown settle: {other} (expected 'usd_margin' / 'coin_margin')"
        ))),
    }
}

/// `dict[str, list[dict | None]]` → 逐网格点 bar 列
fn parse_bars(bars_by_symbol: &Bound<'_, PyDict>) -> PyResult<BTreeMap<String, Vec<Option<Bar>>>> {
    let mut bars_map: BTreeMap<String, Vec<Option<Bar>>> = BTreeMap::new();
    for (k, v) in bars_by_symbol.iter() {
        let key: String = k.extract()?;
        let items: Vec<Bound<'_, PyAny>> = v.extract()?;
        let mut per_grid: Vec<Option<Bar>> = Vec::with_capacity(items.len());
        for it in items.iter() {
            if it.is_none() {
                per_grid.push(None);
            } else {
                per_grid.push(Some(dict_to_bar(it.cast::<PyDict>()?)?));
            }
        }
        bars_map.insert(key, per_grid);
    }
    Ok(bars_map)
}

/// `states_by_symbol` → 逐 bar state 列
///
/// 值为 list 时按逐 bar 注入；值为单对象时展开成 `grid_len` 份「每 bar 同值」。
fn parse_states(
    states_by_symbol: Option<&Bound<'_, PyDict>>,
    grid_len: usize,
) -> PyResult<BTreeMap<String, Vec<serde_json::Value>>> {
    let Some(d) = states_by_symbol else {
        return Ok(BTreeMap::new());
    };
    let py = d.py();
    let json_mod = py.import("json")?;
    let mut m = BTreeMap::new();
    for (k, v) in d.iter() {
        let key: String = k.extract()?;
        let list = if v.is_instance_of::<PyList>() {
            let items: Vec<Bound<'_, PyAny>> = v.extract()?;
            items
                .iter()
                .map(|it| dict_to_json_value(&json_mod, it))
                .collect::<PyResult<Vec<_>>>()?
        } else {
            vec![dict_to_json_value(&json_mod, &v)?; grid_len]
        };
        m.insert(key, list);
    }
    Ok(m)
}

/// 资金费查找表：`instrument_id -> (纳秒时间戳 -> (rate, mark_price))`
type FundingTable = BTreeMap<String, BTreeMap<i64, (f64, f64)>>;

/// `funding_by_instrument_id` → 资金费查找表（键为 bar 纳秒时间戳）
fn parse_funding(funding_by_instrument_id: Option<&Bound<'_, PyDict>>) -> PyResult<FundingTable> {
    let Some(d) = funding_by_instrument_id else {
        return Ok(BTreeMap::new());
    };
    let mut m = BTreeMap::new();
    for (k, v) in d.iter() {
        let key: String = k.extract()?;
        if !key.contains('.') {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "funding_by_instrument_id 的键必须是完整 instrument_id（如 BTCUSDT-PERP.BINANCE），收到 {key}"
            )));
        }
        let sched: BTreeMap<i64, (f64, f64)> = v.extract()?;
        m.insert(key, sched);
    }
    Ok(m)
}

/// Python dict → 每品种保证金规格
fn parse_margin_specs(specs: &Bound<'_, PyDict>) -> PyResult<HashMap<String, MarginSpec>> {
    let mut parsed: HashMap<String, MarginSpec> = HashMap::new();
    for (k, v) in specs.iter() {
        let sym: String = k.extract()?;
        let d = v.cast::<PyDict>()?;

        let leverage: f64 = d
            .get_item("leverage")?
            .map(|x| x.extract::<f64>())
            .transpose()?
            .unwrap_or(1.0);
        let mode = match d
            .get_item("mode")?
            .map(|x| x.extract::<String>())
            .transpose()?
            .unwrap_or_else(|| "cross".to_string())
            .as_str()
        {
            "isolated" => MarginMode::Isolated,
            "cross" => MarginMode::Cross,
            other => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "unknown margin mode: {other} (expected 'isolated' / 'cross')"
                )));
            }
        };

        // brackets 没有默认值：缺档位就无法算维持保证金，宁可直接报错
        let brackets_obj = d.get_item("brackets")?.ok_or_else(|| {
            pyo3::exceptions::PyValueError::new_err(format!("{sym} 缺少 brackets"))
        })?;
        let brackets_list: Vec<Bound<'_, PyAny>> = brackets_obj.extract()?;
        let mut brackets = Vec::with_capacity(brackets_list.len());
        for item in brackets_list {
            let bd = item.cast::<PyDict>()?;
            brackets.push(Bracket {
                notional_floor: bd
                    .get_item("notional_floor")?
                    .map(|x| x.extract::<f64>())
                    .transpose()?
                    .unwrap_or(0.0),
                notional_cap: bd
                    .get_item("notional_cap")?
                    .map(|x| x.extract::<Option<f64>>())
                    .transpose()?
                    .flatten(),
                mmr: bd
                    .get_item("mmr")?
                    .map(|x| x.extract::<f64>())
                    .transpose()?
                    .unwrap_or(0.0),
                cum: bd
                    .get_item("cum")?
                    .map(|x| x.extract::<f64>())
                    .transpose()?
                    .unwrap_or(0.0),
                liquidation_fee_rate: bd
                    .get_item("liquidation_fee_rate")?
                    .map(|x| x.extract::<f64>())
                    .transpose()?
                    .unwrap_or(0.001),
                max_leverage: bd
                    .get_item("max_leverage")?
                    .map(|x| x.extract::<f64>())
                    .transpose()?
                    .unwrap_or(125.0),
            });
        }
        // 档位来源只用于结果回显，缺省按 "default"（旧调用方不传该键）
        let bracket_source = d
            .get_item("bracket_source")?
            .map(|x| x.extract::<String>())
            .transpose()?
            .unwrap_or_else(|| "default".to_string());
        parsed.insert(
            sym,
            MarginSpec {
                leverage,
                mode,
                brackets,
                bracket_source,
            },
        );
    }
    Ok(parsed)
}

/// 把 Python 策略对象包装成 `Arc<dyn Strategy>`，同时返回它声明的交易 symbol
///
/// - `strategy.RuleStrategyImpl`：直接取内部 `Arc`，symbol 从策略自身读
/// - 任意 Python 对象：包装成 `PythonStrategyImpl`，symbol 优先取显式参数
fn wrap_strategy(
    strategy: &Bound<'_, PyAny>,
    name: Option<String>,
    instrument_id: Option<String>,
) -> PyResult<(String, Arc<dyn Strategy>)> {
    if let Ok(py_rule) = strategy.extract::<PyRef<'_, PyRuleStrategyImpl>>() {
        let inner = py_rule.inner.clone();
        let resolved_id = inner.instrument_id().to_string();
        if let Some(explicit) = instrument_id
            && explicit != resolved_id
        {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "显式 instrument_id {explicit} 与策略自身身份 {resolved_id} 不一致"
            )));
        }
        return Ok((resolved_id, inner));
    }

    let name = name.unwrap_or_else(|| {
        strategy
            .getattr("name")
            .and_then(|v| v.extract::<String>())
            .unwrap_or_else(|_| "python_strategy".to_string())
    });
    // 新协议不读取 strategy.symbol，也不回退 UNKNOWN；缺少统一身份必须显式失败。
    let instrument_id = match instrument_id {
        Some(id) => id,
        None => strategy
            .getattr("instrument_id")
            .and_then(|v| v.extract::<String>())
            .map_err(|_| {
                pyo3::exceptions::PyValueError::new_err(
                    "策略缺少 instrument_id；新 API 不接受 symbol 作为静默别名",
                )
            })?,
    };
    if instrument_id.trim().is_empty() {
        return Err(pyo3::exceptions::PyValueError::new_err(
            "instrument_id 不能为空",
        ));
    }
    Ok((
        instrument_id.clone(),
        Arc::new(PythonStrategyImpl::new(
            name,
            instrument_id,
            strategy.clone().unbind(),
        )),
    ))
}

/// Python 对象 → serde_json::Value（经 json.dumps，避免 str() 的单引号问题）
fn dict_to_json_value(
    json_mod: &Bound<'_, PyAny>,
    v: &Bound<'_, PyAny>,
) -> PyResult<serde_json::Value> {
    let json_str: String = json_mod.call_method1("dumps", (v,))?.extract()?;
    Ok(serde_json::from_str(&json_str).unwrap_or(serde_json::Value::Null))
}

/// 从 Python dict 构造 Bar
fn dict_to_bar(d: &Bound<'_, PyDict>) -> PyResult<Bar> {
    let ts_nanos: i64 = d
        .get_item("timestamp")?
        .ok_or_else(|| pyo3::exceptions::PyKeyError::new_err("bar 缺少 timestamp"))?
        .extract()?;
    let open: f64 = d
        .get_item("open")?
        .ok_or_else(|| pyo3::exceptions::PyKeyError::new_err("bar 缺少 open"))?
        .extract()?;
    let high: f64 = d
        .get_item("high")?
        .ok_or_else(|| pyo3::exceptions::PyKeyError::new_err("bar 缺少 high"))?
        .extract()?;
    let low: f64 = d
        .get_item("low")?
        .ok_or_else(|| pyo3::exceptions::PyKeyError::new_err("bar 缺少 low"))?
        .extract()?;
    let close: f64 = d
        .get_item("close")?
        .ok_or_else(|| pyo3::exceptions::PyKeyError::new_err("bar 缺少 close"))?
        .extract()?;
    let volume: f64 = d
        .get_item("volume")?
        .ok_or_else(|| pyo3::exceptions::PyKeyError::new_err("bar 缺少 volume"))?
        .extract()?;

    Ok(Bar {
        timestamp: Timestamp { nanos: ts_nanos },
        open: Price::from_f64(open),
        high: Price::from_f64(high),
        low: Price::from_f64(low),
        close: Price::from_f64(close),
        volume: Quantity::from_f64(volume),
    })
}

/// 在给定 PyModule 上注册 axon_worker 的 Python 绑定
pub fn register_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyBacktestResult>()?;
    m.add_class::<PyBacktestRunner>()?;
    m.add_class::<PyKernel>()?;
    m.add_class::<PyLiveRecovery>()?;
    m.add_class::<PyLiveDriver>()?;
    m.add_class::<PyPaperDriver>()?;
    m.add_function(wrap_pyfunction!(read_manifest, m)?)?;
    m.add_function(wrap_pyfunction!(reconcile_snapshots, m)?)?;
    m.add_function(wrap_pyfunction!(enforce_resume_guard, m)?)?;
    // tracing→Python logging 桥：live 链路的 warn! 对 Python 侧可见
    m.add_function(wrap_pyfunction!(install_rust_logging, m)?)?;
    // 排障用：页面动态切换 Rust 日志级别（默认 WARN）
    m.add_function(wrap_pyfunction!(set_rust_log_level, m)?)?;
    m.add_function(wrap_pyfunction!(_emit_test_info_event, m)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `KernelResult.quality` 的三个计数必须原样暴露给 Python DTO（additive）
    #[test]
    fn test_py_backtest_result_exposes_quality_counts() {
        let result = KernelResult {
            run: axon_backtest::engine::RunResult::default(),
            duration: std::time::Duration::from_millis(5),
            bars_processed: 3,
            orders_submitted: 1,
            quality: axon_kernel::QualityReport {
                ohlc_rejected: 7,
                invalid_qty_dropped: 2,
                duplicates_missed: 1,
            },
        };
        let py = PyBacktestResult::from_kernel(&result, 2, &Default::default(), None);
        assert_eq!(py.quality_ohlc_rejected, 7);
        assert_eq!(py.quality_invalid_qty_dropped, 2);
        assert_eq!(py.quality_duplicates_missed, 1);
        assert_eq!(py.n_bars, 3);
    }
}
