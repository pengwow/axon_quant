"""set_rust_log_level 绑定层行为验证：动态切换 Rust 引擎日志级别。

页面排障流程的底层契约：Rust tracing 事件的级别过滤由 reload 层动态控制
（默认 WARN），桥只负责转发通过过滤的事件到 `logging.getLogger("axon_quant.rust")`。
"""

import logging

from axon_quant import worker


class _Capture(logging.Handler):
    def __init__(self):
        super().__init__()
        self.records = []

    def emit(self, record):
        self.records.append(record)


def test_set_level_accepts_valid_and_rejects_invalid():
    """合法级别（大小写不敏感）静默生效；非法级别抛 ValueError（信任边界）。"""
    worker.install_rust_logging()  # 幂等；其余用例可能已装好桥
    worker.set_rust_log_level("INFO")
    worker.set_rust_log_level("warn")
    try:
        worker.set_rust_log_level("verbose")
    except ValueError:
        pass
    else:
        raise AssertionError("非法级别应抛 ValueError")


def test_info_events_reach_python_logger_when_enabled():
    """级别切到 info 后 INFO 事件经桥可见；切回 warn 后新 INFO 事件被过滤。"""
    logger = logging.getLogger("axon_quant.rust")
    cap = _Capture()
    logger.addHandler(cap)
    try:
        logger.setLevel(logging.DEBUG)  # Python 侧不拦，过滤完全由 Rust reload 层决定
        worker.install_rust_logging()
        worker.set_rust_log_level("info")
        worker._emit_test_info_event("bridge-test-marker")
        worker.set_rust_log_level("warn")
        worker._emit_test_info_event("should-be-filtered")
    finally:
        logger.removeHandler(cap)

    matched = [r for r in cap.records if "bridge-test-marker" in r.getMessage()]
    assert matched, (
        f"INFO 事件未桥接到 Python logging：{[r.getMessage() for r in cap.records]}"
    )
    assert matched[0].levelno == logging.INFO
    # 动态生效闭环：切回 warn 后同级别事件必须立即被拦（modify 会重建 interest 缓存）
    leaked = [r for r in cap.records if "should-be-filtered" in r.getMessage()]
    assert not leaked, f"切回 warn 后 INFO 事件仍泄漏：{[r.getMessage() for r in leaked]}"
