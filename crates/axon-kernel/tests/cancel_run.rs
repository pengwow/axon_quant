//! M2-A：可取消回测的契约测试。

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axon_kernel::sink::BacktestSink;
use axon_kernel::{
    BarClosedEvent, ExecutionTiming, HostCtx, Kernel, KernelConfig, KernelError, OrderIntent,
    StrategyHost,
};
use common::{config, frames};

/// 在第一根 bar 的 Host 回调里置取消位；本帧仍会完整收尾（含成交），
/// 取消只在 bar 边界生效。
struct CancelOnFirstBar {
    token: Arc<AtomicBool>,
}

impl StrategyHost for CancelOnFirstBar {
    fn name(&self) -> &str {
        "cancel-on-first-bar"
    }

    fn on_event(&mut self, ev: &BarClosedEvent<'_>, _ctx: &HostCtx) -> Vec<OrderIntent> {
        self.token.store(true, Ordering::Relaxed);
        vec![OrderIntent::SetTarget {
            instrument_id: ev.instrument_id.to_string(),
            instrument: ev.instrument.clone(),
            target_ratio: 0.5,
        }]
    }
}

#[test]
fn cancel_token_stops_at_bar_boundary_without_finalize() {
    let token = Arc::new(AtomicBool::new(false));
    let mut kernel = Kernel::new(
        KernelConfig {
            force_liquidate: true,
            ..config(ExecutionTiming::SameClose)
        },
        Box::new(BacktestSink::new()),
    );
    kernel.add_host(Box::new(CancelOnFirstBar {
        token: token.clone(),
    }));
    kernel.set_cancel_token(token);

    let err = kernel
        .run_history(frames())
        .expect_err("第一帧后置令牌应取消运行");
    assert!(
        matches!(err, KernelError::Cancelled { bars_processed: 1 }),
        "应停在第 1 帧边界，实际: {err:?}"
    );
    assert_eq!(
        kernel.fills_len(),
        1,
        "取消后不得进入 finalize/EOD 强平（force_liquidate=true 也不应多出平仓成交）"
    );
}

#[test]
fn cancel_token_set_before_run_stops_before_first_bar() {
    let token = Arc::new(AtomicBool::new(true));
    let mut kernel = Kernel::new(
        config(ExecutionTiming::SameClose),
        Box::new(BacktestSink::new()),
    );
    kernel.set_cancel_token(token);

    let err = kernel
        .run_history(frames())
        .expect_err("预置令牌应取消运行");
    assert!(
        matches!(err, KernelError::Cancelled { bars_processed: 0 }),
        "应在任何 bar 处理前停止，实际: {err:?}"
    );
    assert_eq!(kernel.fills_len(), 0);
}
