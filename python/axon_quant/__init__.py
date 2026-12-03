"""axon_quant Python 顶层包。

0.27.0 起基于 CPython 3.15 的 PEP 810 模块级 lazy import：
`import axon_quant` 不加载任何原生扩展（_native 首次绑定访问时才物化），
ORT_DYLIB_PATH 探测也被推迟到 _native 真实加载前（PEP 302 finder 钩子）。
"""

import importlib as _importlib
import os as _os
import sys as _sys
import types as _types

__docformat__ = "restructuredtext"


# ---------------------------------------------------------------------------
# ORT dylib 探测钩子（原实现为 import 期 eager 执行，现推迟到 _native 加载前）
# ---------------------------------------------------------------------------
def _probe_ort_dylib() -> None:
    """探测 onnxruntime dylib 路径并设置 ORT_DYLIB_PATH。

    逻辑逐行来自 0.26.x 的 import 期 eager 块（capi/ 子目录 + 平台判断），
    仅执行时机推迟到 _native.so 真实加载前；探测失败静默（默认 ort 行为）。
    """
    if "ORT_DYLIB_PATH" in _os.environ:
        return
    try:
        import onnxruntime as _ort  # 类型: 可选依赖

        _ort_dir = _os.path.dirname(_ort.__file__)
        _capi_dir = _os.path.join(_ort_dir, "capi")
        if _sys.platform == "darwin":
            _lib_name = "libonnxruntime.dylib"
        elif _sys.platform == "win32":
            _lib_name = "onnxruntime.dll"
        else:
            _lib_name = "libonnxruntime.so"
        _lib_path = _os.path.join(_capi_dir, _lib_name)
        if _os.path.isfile(_lib_path):
            _os.environ["ORT_DYLIB_PATH"] = _lib_path
    except ImportError:
        pass


class _PreNativeProbeFinder:
    """PEP 302 meta_path finder：只在 `axon_quant._native` 的 spec 查找点上
    触发一次 ORT 探测，然后把自己从 sys.meta_path 移除（一次性钩子）。
    """

    def find_spec(self, fullname, path=None, target=None):
        if fullname == "axon_quant._native":
            try:
                _sys.meta_path.remove(self)
            except ValueError:  # pragma: no cover - 竞态兜底
                pass
            _probe_ort_dylib()
        return None  # 永远不接管导入，交给默认 PathFinder


_sys.meta_path.insert(0, _PreNativeProbeFinder())


# ---------------------------------------------------------------------------
# native-only 子模块的 sys.modules 占位代理
# ---------------------------------------------------------------------------
class _NativeProxy(_types.ModuleType):
    """针对"真实子模块只存在于 _native.so 内部"的名字（hpo 等 5 个 + trajectory）。

    首次属性访问时 import _native、解析真实子模块、写回 sys.modules 自替换。
    """

    def __init__(self, name: str, attr_path: tuple[str, ...]):
        super().__init__(name)
        # attr_path: 在 _native 内的取值路径，如 ("hpo",) 或 ("llm", "trajectory")
        self.__dict__["_attr_path"] = attr_path

    def __getattr__(self, attr: str):
        obj = _importlib.import_module("axon_quant._native")
        for part in self.__dict__["_attr_path"]:
            obj = getattr(obj, part)
        # 真模块入表，占位自淘汰
        _sys.modules[self.__name__] = obj
        return getattr(obj, attr)

    def __dir__(self):
        obj = _importlib.import_module("axon_quant._native")
        for part in self.__dict__["_attr_path"]:
            obj = getattr(obj, part)
        # 与 __getattr__ 对称：dir() 探测同样触发物化，占位自替换
        _sys.modules[self.__name__] = obj
        return dir(obj)


def _register_proxy(modname: str, attr_path: tuple[str, ...]):
    proxy = _NativeProxy(modname, attr_path)
    _sys.modules.setdefault(modname, proxy)
    return proxy


# import axon_quant.hpo 必须命中占位：PEP 810 的 lazy 绑定与 PEP 562 都覆盖不到
# "import 轴"的子模块查找，只有 sys.modules 占位能承接（spec Layer 2 硬边界）。
# 这 6 名必须直接持有占位对象而非走 lazy 绑定：懒绑定会让 IMPORT_FROM 的
# getattr 抢在 sys.modules fallback 之前物化 _native，返回 _native 内部子模块、
# sys.modules 里的占位永不自替换（test_native_only_submodules_importable 守护点）。
hpo = _register_proxy("axon_quant.hpo", ("hpo",))
registry = _register_proxy("axon_quant.registry", ("registry",))
distributed = _register_proxy("axon_quant.distributed", ("distributed",))
tracker = _register_proxy("axon_quant.tracker", ("tracker",))
walk_forward = _register_proxy("axon_quant.walk_forward", ("walk_forward",))
trajectory = _register_proxy("axon_quant.trajectory", ("llm", "trajectory"))

# ---------------------------------------------------------------------------
# 顶层懒绑定 —— PEP 810 字面语法（3.15 编译器托管物化）
# ---------------------------------------------------------------------------

# _native 直出面：显式清单（不做 import *，清单由覆盖测试守护，见 test_lazy_import）。
# 基础清单 = 0.26.x `from ._native import (...)` 块逐项搬运；ensemble/explain/
# harness/rl/strategy/worker 由 test_native_export_surface_covered 守护补入
# （0.26.x 靠 `from ._native import *` 注入顶层，计划显式清单漏列）。
# hpo/registry/distributed/tracker/walk_forward/trajectory 不在此清单——
# 它们是 native-only 子模块名，走上方占位绑定（勿回移，见占位段注释）。
lazy from ._native import (
    __version__,
    backtest,      # Stage 2:axon-backtest 暴露
    data,          # Stage 1:axon-data 暴露
    defi,          # 0.3.0 P0 Batch 4:axon-defi 暴露
    ensemble,
    exchange,      # Stage 5:axon-exchange 暴露
    explain,
    harness,
    inference,     # Stage 6:axon-inference 暴露
    oms,           # Stage 4:axon-oms 暴露
    rl,
    risk,          # Stage 3:axon-risk 暴露
    strategy,
    worker,
)

# .py 包装子模块的 re-export（符号清单 = 0.26.x 逐项搬运，一条不改语义）。
# 0.26.x 的 `from ._native import *` 把 _native 顶层公开注册面全部注入顶层
# globals——新版去掉 import * 后该面由覆盖测试守护（hasattr 探测式）。
# 包内从未顶层导入的子模块（decision/ensemble/explain/env）不在 __all__，
# `import axon_quant.decision` 走 import 系统按 .py 加载，行为不变。
lazy from .agent import ReActAgent, TradingTools, TrajectoryRecorder
lazy from .backtest import (
    ArbitrageOpportunity,
    AuctionResult,
    BacktestEngine,
    BacktestError,
    CrossPair,
    DarkOrder,
    ImpactedMatchingEngine,
    ImpactedMatchingEngineBuilder,
    L1MatchingEngine,
    L2MatchingEngine,
    MultiAssetMatchingEngine,
    OrderBookEntry,
    RunResult,
    RunStats,
    limit_order,
    market_order,
    spot_instrument,   # 0.5.0:Instrument 工厂
    swap_instrument,   # 0.5.0:Instrument 工厂
)
lazy from .compliance import (
    AuditEventType,
    ComplianceConfig,
    ComplianceError,
    ComplianceModule,
    LiquidityType,
    OrderType,
    TradeRecord,
    TradeSide,
    TradeStatus,
    load_config_from_toml,
)
lazy from .data import (
    AxonError,
    CacheControl,
    CacheStats,
    DataError,
    DataRequest,
    DataService,
    Dataset,
    DataType,
    Frequency,
    MockSource,
    SchemaField,
    Tick,
)
lazy from .defi import (
    BridgeConfig,
    BridgeManager,
    Chain,
    DefiError,
    DefiOrder,
    Erc20Client,
    EvmConfig,
    EvmProvider,
    LocalSigner,
    MevShareClient,
    MevShareConfig,
    Multicall,
    ProviderConfig,
    RiskCheckResult,
    SwapRoute,
    UniswapV3Contracts,
    V3Quoter,
    V3Router,
    erc20_client,
    evm_provider,
    local_signer,
)
lazy from .exchange import (
    # 注：此处不列 AxonError——native exchange 子模块不持有该符号（只有
    # ExchangeError），0.27.0 清单搬运时误列，PEP 810 物化会把顶层 AxonError
    # 静默覆盖为 None（lazy from 缺符号不抛错）；真正持有源是 .data 块。
    BinanceAdapter,
    BinanceSession,
    CapabilitySet,
    ExchangeConfig,
    ExchangeError,
    ExchangeId,
    OkxAdapter,
    OkxSession,
    OrderLifecycleManager,
    RateLimitConfig,
    ReconnectConfig,
    TokenBucketRateLimiter,
    binance_testnet_config,
    create_session,
    okx_testnet_config,
)
lazy from .inference import (
    Action,
    ActionType,
    # 同 exchange 块：native inference 子模块不持有 AxonError（只有 InferenceError），
    # 不得列进 lazy 清单，否则物化后顶层 AxonError 被覆盖为 None。
    BatchConfig,
    BatchInferencePipeline,
    Device,
    InferenceBackend,
    InferenceEngine,
    InferenceError,
    InferenceStats,
    ModelConfig,
    ModelHotReloader,
    Observation,
    create_candle_engine,
    create_inference_engine,
    create_onnx_engine,
)
lazy from .llm import (
    LLMBackend,
    LLMConfig,
    LLMMessage,
    OllamaBackend,
    load_config_from_toml,
    make_backend,
    make_ollama_backend,
)
# swarm 段：0.26.x 为 try/except 的可选导入（依赖 llm.py 内部 swarm 可用性）。
# _has_swarm 顶层标志无任何外部消费方（已 grep 核实），删除标志；符号缺失时
# 在首次访问点报 ImportError（lazy 语义），行为收敛为"访问才失败"。
lazy from .llm import (
    AgentRole,
    AgentStatus,
    MarketSignal,
    SignalType,
    SwarmConfig,
    SwarmOrchestrator,
    VoteProposal,
    VoteResult,
    VoteType,
)
lazy from .oms import (
    OmsError,
    Order,
    OrderDict,
    OrderManager,
    OrderStatus,
    OrderType,
    Portfolio,
    Position,
    Side,
    limit_order,
    market_order,
)
# risk：0.26.x 顶层从未显式 re-export 这些符号（__all__ 列名依赖 import * 兜底，
# 实为损坏状态）；新版经 .risk.py thin wrapper 显式补齐（与 risk.py __all__ 一致）
lazy from .risk import (
    DefaultRiskEngine,
    RiskConfig,
    CircuitBreaker,
    RiskMetrics,
    RiskResult,
    RiskReason,
    RiskError,
    make_order,
    make_portfolio,
    make_portfolio_with_positions,
    make_risk_config,
    make_circuit_breaker,
)
lazy from .trading import (
    BacktestTradingBackend,
    CancelOrderTool,
    MockTradingBackend,
    PlaceOrderTool,
    QueryPortfolioTool,
    ReplaceOrderTool,
    RiskLimits,
    TradingMetrics,
)

# __all__ —— 0.26.x L364-524 清单原样搬运，逐条如下（无省略；Stage 4 oms 与
# Stage 7 compliance 重复出现 "OrderType" 系 0.26.x 原状，保留）：
__all__ = [
    "__version__",
    "data",
    "backtest",
    "risk",
    "oms",
    "exchange",
    "inference",
    "rl",
    "hpo",
    "walk_forward",
    "tracker",
    "registry",
    "distributed",
    "llm",
    "trading",
    "defi",
    "AxonError",
    "DataError",
    "L1MatchingEngine",
    "L2MatchingEngine",
    "MultiAssetMatchingEngine",
    "ImpactedMatchingEngine",
    "ImpactedMatchingEngineBuilder",
    "OrderBookEntry",
    "DarkOrder",
    "CrossPair",
    "AuctionResult",
    "ArbitrageOpportunity",
    "BacktestEngine",
    "RunResult",
    "RunStats",
    "BacktestError",
    "limit_order",
    "market_order",
    "spot_instrument",
    "swap_instrument",
    "DataService",
    "DataRequest",
    "DataType",
    "Frequency",
    "MockSource",
    "Tick",
    "Dataset",
    "SchemaField",
    "CacheStats",
    "CacheControl",
    "DefaultRiskEngine",
    "RiskConfig",
    "CircuitBreaker",
    "RiskMetrics",
    "RiskResult",
    "RiskReason",
    "RiskError",
    "make_order",
    "make_portfolio",
    "make_portfolio_with_positions",
    "make_risk_config",
    "make_circuit_breaker",
    "OrderManager",
    "Order",
    "OrderStatus",
    "Side",
    "OrderType",
    "Portfolio",
    "Position",
    "OmsError",
    "OrderDict",
    "BinanceAdapter",
    "OkxAdapter",
    "ExchangeConfig",
    "ExchangeId",
    "RateLimitConfig",
    "ReconnectConfig",
    "OrderLifecycleManager",
    "TokenBucketRateLimiter",
    "ExchangeError",
    "binance_testnet_config",
    "okx_testnet_config",
    "LLMConfig",
    "LLMBackend",
    "OllamaBackend",
    "LLMMessage",
    "make_backend",
    "make_ollama_backend",
    "load_config_from_toml",
    "SwarmOrchestrator",
    "SwarmConfig",
    "AgentRole",
    "AgentStatus",
    "VoteType",
    "SignalType",
    "VoteProposal",
    "VoteResult",
    "MarketSignal",
    "RiskLimits",
    "MockTradingBackend",
    "BacktestTradingBackend",
    "PlaceOrderTool",
    "QueryPortfolioTool",
    "CancelOrderTool",
    "ReplaceOrderTool",
    "TradingMetrics",
    "ReActAgent",
    "TradingTools",
    "TrajectoryRecorder",
    "InferenceBackend",
    "Device",
    "ModelConfig",
    "BatchConfig",
    "InferenceStats",
    "Observation",
    "Action",
    "ActionType",
    "InferenceEngine",
    "BatchInferencePipeline",
    "ModelHotReloader",
    "InferenceError",
    "create_inference_engine",
    "create_onnx_engine",
    "create_candle_engine",
    "ComplianceModule",
    "ComplianceConfig",
    "ComplianceError",
    "TradeSide",
    "OrderType",
    "LiquidityType",
    "TradeStatus",
    "AuditEventType",
    "TradeRecord",
    "Chain",
    "EvmConfig",
    "DefiOrder",
    "SwapRoute",
    "RiskCheckResult",
    "UniswapV3Contracts",
    "ProviderConfig",
    "EvmProvider",
    "LocalSigner",
    "Erc20Client",
    "V3Quoter",
    "V3Router",
    "Multicall",
    "BridgeConfig",
    "BridgeManager",
    "MevShareConfig",
    "MevShareClient",
    "DefiError",
    "evm_provider",
    "local_signer",
    "erc20_client",
]
