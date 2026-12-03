"""exchange Python 门面冒烟测试（0.28.0 审查 #12/#16）。

全程离线：不连接交易所、不读凭据环境变量。只验证顶层 lazy 导入面、
CapabilitySet 默认基线、create_session 工厂参数校验与未连接 session
的最小可观测行为。事件序列化的细节契约（单次配发、JSON 键）由 Rust
侧单测覆盖（python/binance.rs::take_event_rx_json_single_dispatch），
本文件守住 Python 侧「导入得进来、构造得出来、调错能报错」，
防修复/重构后 Python 面签名与 Rust 面脱节。

运行（pytest）：.venv/bin/python -m pytest tests/python/test_python_facade.py -q
运行（脚本）： .venv/bin/python tests/python/test_python_facade.py
"""

from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "python"))


def test_top_level_exports_session_symbols():
    # 0.28.0 审查 #12 回归：顶层 lazy 块曾漏列 Session 工厂四符号，
    # `from axon_quant import BinanceSession` 直接 ImportError
    from axon_quant import (  # noqa: F401
        BinanceSession,
        CapabilitySet,
        OkxSession,
        create_session,
    )


def test_capability_set_default_baseline():
    from axon_quant import CapabilitySet

    caps = CapabilitySet()
    expected_flags = (
        "user_events",
        "amend",
        "cancel_batch",
        "cancel_all",
        "fetch_order",
        "order_book",
        "mark_price_stream",
        "derivatives_data",
        "account_view",
    )
    for flag in expected_flags:
        assert getattr(caps, flag) is False, f"{flag} 默认应为 False"
    assert "none disclosed" in repr(caps)


def _spot_config():
    from axon_quant import ExchangeConfig, ExchangeId

    return ExchangeConfig(
        exchange_id=ExchangeId.Binance,
        api_key="k",
        api_secret="s",
        rest_base_url="https://testnet.binance.vision",
        ws_url="wss://stream.testnet.binance.vision/ws",
        testnet=True,
    )


def test_create_session_builds_offline_binance():
    # Session 构造无网络副作用（连接需显式 connect()）；只验证装配面可达
    from axon_quant import create_session

    session = create_session("Binance", _spot_config())
    assert session.exchange_id == "Binance"
    # 未连接时事件通道行为确定：要么尚未装配（None）要么抽干为空列表
    rx = session.take_event_rx_json()
    assert rx is None or list(rx) == []


def test_create_session_unknown_name_raises_value_error():
    import pytest

    from axon_quant import create_session

    with pytest.raises(ValueError, match="no provider registered"):
        create_session("nyse", _spot_config())


def test_unconnected_session_place_order_fails_fast():
    # 未 connect() 直接下单必须以 ExchangeError 快速失败，不允许静默返回
    import pytest

    from axon_quant import ExchangeError, create_session

    session = create_session("Binance", _spot_config())
    order = {
        "symbol": "BTCUSDT",
        "side": "buy",
        "type": "limit",
        "quantity": "0.001",
        "tif": "GTC",
        "price": "50000",
    }
    with pytest.raises(ExchangeError):
        session.place_order(order)


if __name__ == "__main__":
    import traceback

    _fails = 0
    for _name, _fn in sorted(globals().items()):
        if _name.startswith("test_") and callable(_fn):
            try:
                _fn()
                print(f"  ok {_name}")
            except Exception:  # noqa: BLE001
                _fails += 1
                print(f"  FAIL {_name}")
                traceback.print_exc()
    raise SystemExit(1 if _fails else 0)
