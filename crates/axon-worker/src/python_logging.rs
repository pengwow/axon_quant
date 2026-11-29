//! tracing → Python logging 桥接（级别由 reload 层动态控制，默认 WARN）
//!
//! live 链路的排障线索（live_sink / exchange_gateway 等十余处 warn!）只
//! 存在于 tracing 系统，Python 侧完全看不到，生产排障没有抓手。零新依赖：
//! 自定义 tracing Layer 把事件转发给 `logging.getLogger("axon_quant.rust")`，
//! 级别过滤由 `reload::Layer`（LevelFilter）在链路层面完成，可通过
//! `set_rust_log_level` 页面级动态切换，O(1) 生效。
//!
//! 默认 WARN：回测热路径每 bar 有 debug!（1m K 线一年百万级事件），常驻
//! 桥接会拖慢热路径一个量级；WARN+ 量小且是排障主力线索。live/paper 排障
//! 时可临时切到 info/debug（回测子进程不装桥，天然不受影响）。Python 侧可
//! 用 `logging.getLogger("axon_quant.rust").setLevel(logging.ERROR)` 自行
//! 再过滤（`Logger.log` 内部自检 `isEnabledFor`，Rust 侧无需感知 Python 级别）。

use std::fmt;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::Registry;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::{Context, Layer as LayerTrait, SubscriberExt};
use tracing_subscriber::reload;
use tracing_subscriber::util::SubscriberInitExt;

/// 动态级别把手：reload 层挂在 registry 最内侧（S = Registry），modify 时
/// 同步重建 callsite interest 缓存让级别切换 O(1) 生效；Python 侧经 GIL
/// 串行调用，无并发安全问题。
static LEVEL_HANDLE: OnceLock<reload::Handle<LevelFilter, Registry>> = OnceLock::new();

/// 重入保护：桥转发期间若 Python logging handler 又触发 Rust warn!（如
/// handler 内调回 Rust），on_event 会再次 attach 形成无限递归。转发期间
/// 的新事件直接丢弃——反馈循环场景里的日志本就没有观察意义。
static IN_BRIDGE: AtomicBool = AtomicBool::new(false);

/// RAII 兜底释放重入标记（Python 侧 panic / 转发失败也不能卡死后续转发）
struct ResetGuard;

impl Drop for ResetGuard {
    fn drop(&mut self) {
        IN_BRIDGE.store(false, Ordering::SeqCst);
    }
}

/// 提取事件消息与结构化字段。tracing 的 typed 字段（i64/f64/str...）默认
/// 都委托到 `record_debug`，只重写这一个方法即可全量捕获。
struct MessageVisitor {
    message: Option<String>,
    fields: Vec<(String, String)>,
}

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.message = Some(format!("{value:?}"));
        } else {
            self.fields
                .push((field.name().to_string(), format!("{value:?}")));
        }
    }
}

/// 事件转发 Layer：按 subscriber 链上 reload 层放行的级别，同步拿 GIL 调
/// Python `logger.log`。级别判断不在这里做——过滤完全交给 reload 层。
struct PyLogBridge;

impl<S: Subscriber> LayerTrait<S> for PyLogBridge {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let meta = event.metadata();
        let py_level = match *meta.level() {
            Level::ERROR => logging::ERROR,
            Level::WARN => logging::WARNING,
            Level::INFO => logging::INFO,
            Level::DEBUG => logging::DEBUG,
            _ => return, // TRACE 低于 LevelFilter::DEBUG 上限，留作防御
        };

        let mut visitor = MessageVisitor {
            message: None,
            fields: Vec::new(),
        };
        event.record(&mut visitor);
        let mut msg = visitor.message.unwrap_or_default();
        for (key, value) in &visitor.fields {
            msg.push_str(&format!(" {key}={value}"));
        }
        msg.push_str(&format!(
            " [rust_target={}, rust_file={}, rust_line={}]",
            meta.target(),
            meta.file().unwrap_or("<unknown>"),
            meta.line().unwrap_or(0),
        ));

        if IN_BRIDGE
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let _guard = ResetGuard;

        // 同线程重入安全（GIL 线程内可重入）；跨线程窗口见模块顶部说明
        let _ = Python::attach(|py| -> PyResult<()> {
            let logging_mod = py.import("logging")?;
            let logger = logging_mod.call_method1("getLogger", ("axon_quant.rust",))?;
            logger.call_method1("log", (py_level, msg))?;
            Ok(())
        });
        // 转发失败静默：桥的职责是尽力投递，不能反过来把 Rust 调用方炸掉；
        // 且 Python logging 自身不可用时（极少见），也没有更好的上报通道。
    }
}

/// 安装 Rust → Python logging 桥（幂等）。
///
/// 全局 tracing subscriber 只能装一次：首次安装成功返回 True，已存在
/// （重复调用）返回 False。装上后 Rust 侧 WARN+（默认）会以对应级别
/// （WARNING/ERROR 等）投递给 `logging.getLogger("axon_quant.rust")`，
/// 消息尾部附带 `rust_target / rust_file / rust_line` 定位信息；级别可用
/// `set_rust_log_level` 动态调整。
#[pyfunction]
pub fn install_rust_logging() -> bool {
    let (reload_layer, handle) = reload::Layer::new(LevelFilter::WARN);
    // 先挂载再登记把手：try_init 失败（subscriber 已被占用）时不留指向未
    // 挂载层的悬空把手，set_rust_log_level 会如实地报"桥未安装"
    let installed = tracing_subscriber::registry()
        .with(reload_layer)
        .with(PyLogBridge)
        .try_init()
        .is_ok();
    if installed {
        let _ = LEVEL_HANDLE.set(handle);
    }
    installed
}

/// 页面侧动态切换 Rust 日志级别（进程级全局，O(1) 生效）。
///
/// 非法输入抛 ValueError（Web 输入是信任边界）；桥未安装（如回测子进程
/// 不装桥）抛 RuntimeError。
#[pyfunction]
pub fn set_rust_log_level(level: &str) -> PyResult<()> {
    let filter = match level.to_ascii_lowercase().as_str() {
        "error" => LevelFilter::ERROR,
        "warn" => LevelFilter::WARN,
        "info" => LevelFilter::INFO,
        "debug" => LevelFilter::DEBUG,
        other => {
            return Err(PyValueError::new_err(format!(
                "不支持的日志级别: {other}（可选 error|warn|info|debug）"
            )));
        }
    };
    let handle = LEVEL_HANDLE
        .get()
        .ok_or_else(|| PyRuntimeError::new_err("Rust 日志桥未安装，无法设置级别"))?;
    handle
        .modify(|l| *l = filter)
        .map_err(|e| PyRuntimeError::new_err(format!("级别更新失败: {e}")))
}

/// 仅测试/诊断用途：发一条 Rust info! 事件（下划线开头表明非公开 API）。
#[pyfunction]
pub fn _emit_test_info_event(msg: &str) {
    tracing::info!("{}", msg);
}

mod logging {
    // Python logging 模块的级别常量数值，与官方 slog 标准保持一致：
    // DEBUG=10、INFO=20、WARNING=30、ERROR=40（reload 层只放行到 DEBUG）
    pub const DEBUG: i64 = 10;
    pub const INFO: i64 = 20;
    pub const WARNING: i64 = 30;
    pub const ERROR: i64 = 40;
}
