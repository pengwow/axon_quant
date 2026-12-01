"""双线程并行回测加速守护（spec Layer 3 / G3）。

同一个 worker.BacktestRunner 绑定在 detach 后应允许两个线程的真并行
（每线程独立实例——同一实例内部 Mutex 会串行化，这是明确语义）。

阈值 1.8 来自 spec 验收清单：调度噪声下 2 线程加速比应有 >1.1。
CPU < 2 核跳过（spec：CI 核数不足时 skip）。
"""

import os
import time
from concurrent.futures import ThreadPoolExecutor

import pytest

from axon_quant import worker

pytestmark = pytest.mark.skipif(
    os.cpu_count() and os.cpu_count() < 2,
    reason="至少 2 核才能验证真并行",
)


def _bars(start: float, n: int):
    return [
        {
            "timestamp": i * 60_000_000_000,
            "open": start * (1 + (i % 7 - 3) / 200),
            "high": start * (1 + (i % 7 - 3) / 150),
            "low": start * (1 + (i % 7 - 3) / 250),
            "close": start * (1 + (i % 5 - 2) / 180),
            "volume": 1000.0 + i,
        }
        for i in range(n)
    ]


class _SeqStrategy:
    """确定性序列策略：让回测有足量计算量。"""

    def on_bar(self, bar):
        px = bar["close"]
        # 模拟轻量决策（避免空 on_bar 被快速跳过）
        return {
            "action_type": "buy" if (px * 100) % 7 > 3 else "sell",
            "confidence": 0.8,
            "target_position": 100.0,
        }


def _run_once(n_bars: int) -> None:
    runner = worker.BacktestRunner(initial_cash=100_000.0, force_liquidate=True)
    runner.add_strategy(_SeqStrategy(), symbol="BTC/USDT")
    result = runner.run(bars_by_symbol={"BTC/USDT": _bars(100.0, n_bars)})
    assert result.n_bars == n_bars


def test_two_thread_parallel_backtest_speedup():
    n_bars = 6000  # 单次 wall 约 100ms~500ms 量级（机器不同），足以滤过 GIL 切换噪声

    # 预热（JIT/内存分配稳定）
    _run_once(200)

    t0 = time.perf_counter()
    _run_once(n_bars)
    single = time.perf_counter() - t0

    t0 = time.perf_counter()
    with ThreadPoolExecutor(max_workers=2) as pool:
        futures = [pool.submit(_run_once, n_bars) for _ in range(2)]
        for f in futures:
            f.result()
    parallel = time.perf_counter() - t0

    assert parallel < single * 1.8, (
        f"并行 wall {parallel:.3f}s ~2× 单次 {single:.3f}s —— detach 未生效"
    )
