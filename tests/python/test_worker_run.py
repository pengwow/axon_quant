"""BacktestRunner.run 绑定层行为验证（统一回测路径：单品种 + 共享资金池）。"""

from axon_quant import worker


def _bars(start: float, step: float, n: int):
    return [
        {
            "timestamp": i * 60_000_000_000,
            "open": start + i * step - 0.5,
            "high": start + i * step + 0.3,
            "low": start + i * step - 0.8,
            "close": start + i * step,
            "volume": 1000.0,
        }
        for i in range(n)
    ]


class AlternatingStrategy:
    """鸭子类型策略：逐 bar 交替买卖，保证产生 round-trip 平仓成交。"""

    def __init__(self, instrument_id: str):
        self.instrument_id = instrument_id
        self._n = 0

    def on_bar(self, bar):
        self._n += 1
        if self._n % 2 == 1:
            return {"action_type": "buy", "confidence": 0.8, "target_position": 100.0}
        return {"action_type": "sell", "confidence": 0.8, "target_position": -100.0}


def test_run_aligned_bars_returns_result():
    n = 6
    bars_by_instrument_id = {
        "BTCUSDT.BINANCE": _bars(100.0, 1.0, n),
        "ETHUSDT.BINANCE": _bars(20.0, 0.5, n),
    }
    runner = worker.BacktestRunner(initial_cash=100_000.0, force_liquidate=True)
    runner.add_strategy(AlternatingStrategy("BTCUSDT.BINANCE"), instrument_id="BTCUSDT.BINANCE")
    runner.add_strategy(AlternatingStrategy("ETHUSDT.BINANCE"), instrument_id="ETHUSDT.BINANCE")

    result = runner.run(bars_by_instrument_id=bars_by_instrument_id)
    assert result.n_bars == n
    assert result.n_strategies == 2


def test_run_none_slot_supported():
    n = 6
    bars_by_instrument_id = {
        "BTCUSDT.BINANCE": _bars(100.0, 1.0, n),
        # ETH 前两根无数据 → None 占位（价格由 Rust 侧前向填充）
        "ETHUSDT.BINANCE": [None, None] + _bars(20.0, 0.5, n)[2:],
    }
    runner = worker.BacktestRunner(initial_cash=100_000.0, force_liquidate=True)
    runner.add_strategy(AlternatingStrategy("BTCUSDT.BINANCE"), instrument_id="BTCUSDT.BINANCE")
    runner.add_strategy(AlternatingStrategy("ETHUSDT.BINANCE"), instrument_id="ETHUSDT.BINANCE")

    result = runner.run(bars_by_instrument_id=bars_by_instrument_id)
    assert result.n_bars == n


def test_trades_expose_instrument():
    """共享模式按品种拆分成交依赖 trades 的 instrument 字段。

    force_liquidate=True 保证 EOD 平仓产生 round-trip 记录。
    """
    n = 6
    runner = worker.BacktestRunner(initial_cash=100_000.0, force_liquidate=True)
    runner.add_strategy(AlternatingStrategy("BTCUSDT.BINANCE"), instrument_id="BTCUSDT.BINANCE")

    # 单品种：包装成单 symbol 的网格（无 None 缺口）
    result = runner.run(bars_by_instrument_id={"BTCUSDT.BINANCE": _bars(100.0, 1.0, n)})

    # 每个 fill 明细必然带 instrument（既有行为，作为兜底断言）
    for fr in result.fills_detail:
        assert "instrument" in fr
        assert fr["instrument_id"] == "BTCUSDT.BINANCE"

    assert len(result.trades) > 0, (
        "expected round-trip trades (alternating buy/sell + EOD liquidate); "
        "若仍为空，改为断言 fills_detail 的 instrument 字段并在此注明"
    )
    for tr in result.trades:
        assert "instrument" in tr
        assert tr["instrument_id"] == "BTCUSDT.BINANCE"
        assert tr["instrument"][1] == "BTC"
        assert tr["instrument"][2] == "USDT"


class BuyStrategy:
    def on_bar(self, bar):
        return {"action_type": "buy", "confidence": 1.0, "target_position": 1.0}


def test_same_raw_symbol_different_venues_stay_separate():
    """旧 Runner 用 BTC/USDT 作内部键，会把同 raw 的 BINANCE/OKX 合并。"""
    n = 4
    ids = ["BTCUSDT.BINANCE", "BTCUSDT.OKX"]
    runner = worker.BacktestRunner(initial_cash=1_000_000.0, force_liquidate=False)
    for instrument_id in ids:
        runner.add_strategy(BuyStrategy(), instrument_id=instrument_id)
    result = runner.run(
        bars_by_instrument_id={
            instrument_id: _bars(100.0 if instrument_id.endswith("BINANCE") else 200.0, 1.0, n)
            for instrument_id in ids
        }
    )

    assert set(result.final_positions) == set(ids)
    assert all(result.final_positions[item] > 0 for item in ids)
    filled_ids = {item["instrument_id"] for item in result.fills_detail}
    assert filled_ids == set(ids)


def test_legacy_symbol_keywords_are_not_silently_accepted():
    import pytest

    runner = worker.BacktestRunner(initial_cash=100_000.0)
    strategy = AlternatingStrategy("BTCUSDT.BINANCE")
    with pytest.raises(TypeError):
        runner.add_strategy(strategy, symbol="BTCUSDT.BINANCE")
    with pytest.raises(TypeError):
        runner.run(bars_by_symbol={"BTCUSDT.BINANCE": _bars(100.0, 1.0, 2)})
