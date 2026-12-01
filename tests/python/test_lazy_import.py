"""顶层懒加载行为守护（spec Layer 2 / G2：import axon_quant 零 .so 加载）。

五类断言对应 spec 兼容语义 1-5：
1. import axon_quant 后 _native 不在 sys.modules
2. 顶层符号首次访问时物化且唯一（幂等物化）
3. 5 个 native-only 子模块（hpo/registry/distributed/tracker/walk_forward）
   可被 import 且走 sys.modules 占位代理
4. dir(axon_quant) 含全部符号（PEP 810 绑定对 dir 可见）
5. 导出面覆盖：_native 每个 public 名都能从 axon_quant 顶层访问
"""

import subprocess
import sys


def test_import_axon_quant_does_not_load_native():
    code = (
        "import sys; import axon_quant; "
        "assert 'axon_quant._native' not in sys.modules, sys.modules.get('axon_quant._native')"
    )
    r = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True)
    assert r.returncode == 0, r.stderr


def test_top_level_binding_materializes_once():
    # Task 7 原稿第一行误写 assert in sys.modules——与 spec 语义 1（物化只发生在
    # 首次属性访问）及计划 Step 4 冒烟互斥，按权威语义修正为：import 后 not in，
    # 首次绑定访问后 in。
    code = (
        "import axon_quant, sys; "
        "assert 'axon_quant._native' not in sys.modules; "
        "from axon_quant import BacktestEngine; "
        "assert 'axon_quant._native' in sys.modules; "
        "assert BacktestEngine is not None"
    )
    r = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True)
    assert r.returncode == 0, r.stderr


def test_native_only_submodules_importable():
    # 5 个 native-only 子模块：import + dir() 必须成功；dir() 触发材料化后
    # sys.modules 中的占位应被 _native 真模块自替换（真模块无 _attr_path 标记）
    for modname in ("hpo", "registry", "distributed", "tracker", "walk_forward"):
        code = (
            f"import sys; import axon_quant; "
            f"import axon_quant.{modname} as m; "
            f"assert dir(m), 'empty dir'; "
            f"assert not hasattr(sys.modules['axon_quant.{modname}'], '_attr_path'), "
            f"'placeholder not replaced'"
        )
        r = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True)
        assert r.returncode == 0, r.stderr

    # trajectory 挂在 llm 命名空间下（源为 _native.llm.trajectory），
    # sys.modules 注册名按 Task 8 设计为 axon_quant.trajectory
    code = (
        "import sys; import axon_quant; "
        "import axon_quant.trajectory as t; "
        "assert dir(t); "
        "assert not hasattr(sys.modules['axon_quant.trajectory'], '_attr_path')"
    )
    r = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True)
    assert r.returncode == 0, r.stderr


def test_dir_contains_symbols():
    import axon_quant

    d = dir(axon_quant)
    for name in ("BacktestEngine", "DefaultRiskEngine", "DataService", "hpo", "walk_forward"):
        assert name in d, (name, d[:20])


def test_native_export_surface_covered():
    """spec 兼容语义 5：_native 公开导出面 ⊆ 顶层可达集合。

    hasattr 会强制物化全部 lazy 绑定 —— 本测试本身就承担物化回归。
    """
    import axon_quant
    import axon_quant._native as native

    missing = [
        n for n in dir(native)
        if not n.startswith("_") and not hasattr(axon_quant, n)
    ]
    assert not missing, f"_native 新增导出未在顶层可达: {missing}"


def test_no_lazy_binding_resolves_to_none():
    """清单防错列守护：lazy from 源模块缺符号时静默绑 None 而非抛错。

    背景：0.27.0 清单曾把 AxonError 同时列进 .exchange / .inference 块，
    而 native 子模块并不持有该符号，物化后顶层 AxonError 被覆盖为 None。
    hasattr 探测（test_native_export_surface_covered）对 None 绑定返回 True
    而漏检 —— 必须强制物化全部 __all__ 后显式断言无 None。
    """
    import axon_quant

    for name in axon_quant.__all__:
        assert getattr(axon_quant, name) is not None, (
            f"{name} 物化为 None：lazy from 清单错列（源子模块不持有该符号）"
        )


def test_version_lazy():
    code = "import axon_quant; assert axon_quant.__version__"
    r = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True)
    assert r.returncode == 0, r.stderr
