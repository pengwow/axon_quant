# Kernel Internals: Nine-Step Orchestration and the Strategy Contract

> Applicable version: AXON v0.22.1+ ── Readers: strategy developers / platform integrators
> Prerequisites: [Architecture Overview](architecture.md) (system overview), [Strategy Development Pipeline](strategy-development.md) (getting started)

## The Three Questions This Page Answers

**① What is the nine-step orchestration?**
Whenever a batch of closed bars arrives, the kernel does not run a two-step "compute signal → place order": it always walks a fixed nine steps (snapshot → decision → budget → execution → funding → margin check …). In one sentence: the nine-step orchestration is the per-bar main-loop skeleton of the kernel's `BarLifecycle::on_bar_closed`, and the step order itself is the semantics. Expanded in **§2**.

**② Who owns the order lifecycle?**
Once a strategy emits an intent, order registration, matching and booking, and state transitions are no longer the strategy's business. In one sentence: the order lifecycle is taken over by the `ExecutionSink` and the execution / accounting layer behind it; the strategy only holds intents. Details in **§3 / §4**.

**③ What does "event-driven" actually mean?**
Not polling, and not manipulating orders or accounts directly inside strategy callbacks. In one sentence: the `EventQueue` advances the main loop; closed bars drive the primary decisions, while live tick/quote and order/fill reports may trigger optional callbacks, and all intents still go through the kernel and sink. The precise meaning is in **§5**.

## The Nine-Step Orchestration

### Position in the Main Loop

The event pipeline of the outer `Kernel::run()` looks like this: the `EventQueue` (binary heap) pulls events in ascending timestamp order → journal event sourcing persists them to disk → `BarGridBarrier` collects all instruments **with a real bar** at the same grid point into one `GridFrame` → hands it to `BarLifecycle::on_bar_closed` for the nine-step orchestration (source `crates/axon-kernel/src/lifecycle.rs`) → orchestration results flow back into the kernel through the `ExecutionSink`.

```text
EventQueue (binary heap, events pulled in timestamp order)
      │
      ▼
Journal (event sourcing, persisted to disk)
      │
      ▼
BarGridBarrier ── all instruments with a real bar at this grid point ──► GridFrame
      │
      ▼
BarLifecycle::on_bar_closed (one nine-step pass per frame, see "The Nine Steps at a Glance" below)
      │
      ▼
ExecutionSink (register / match / settle) ── results flow back into the kernel
```

The six-parameter signature of `on_bar_closed` — `(frame, config, core, ctx, hosts, sink)` — is a direct mapping of the orchestration signature from design doc 4.8. The source carries `#[allow(clippy::too_many_arguments)]`, and the accompanying comment gives the reason (comment in `crates/axon-kernel/src/lifecycle.rs`): wrapping the same set of dependencies in a struct would only put one more layer around it without reducing coupling, so the long parameter list is kept.

`HostCtx` is back-filled by the accounting core with `equity / positions / last_price` after step 3, ready for host decision-making — the decision sees the accounting view **after this bar has been processed**, not stale state left over from the previous frame.

### The Nine Steps at a Glance

Step-by-step breakdown (excerpted from the `lifecycle.rs` header comment):

| Step | Stage | What it does |
|------|-------|--------------|
| 1 | pre_bar | set_clock(frame_ts) + update last_price (forward-fill instruments without bars) |
| 2 | pre_bar | snapshot liquidated_symbols |
| 3 | pre_bar | begin_bar_multi (seed + auto rebalance + funding scheduling + NAV sampling) |
| 4 | decide | per-BarClosed per-Host → OrderIntent |
| 5 | allocate | budget scales effective_targets down proportionally (only when margin is not enabled) |
| 6 | execute | targets handed to the sink for registration → finish_bar does one set_target + rebalance |
| 7 | post_bar | push_funding + drain engine queues |
| 8 | post_bar | check_margin (forced liquidation) |
| 9 | post_bar | sample_bar_nav (already done inside step 3; do not repeat) |

> Note: the object each "step" processes is a frame (`GridFrame`, composition in "Position in the Main Loop"), not a single instrument's bar.

### Ordering Is Semantics: Four Causal Design Points

The nine steps are not a process description but a set of causal constraints — reverse one and it is a bug. The four critical orderings:

**② before ③**: the liquidation snapshot must be taken before `begin_bar_multi`'s auto rebalance. Otherwise an instrument just liquidated would be repositioned by the auto rebalance within the same frame, voiding the liquidation (verbatim from the step-2 comment, `crates/axon-kernel/src/lifecycle.rs`: "the liquidation snapshot must be taken before begin_bar_multi's auto rebalance").

**Back-fill after ③**: before decisions (step 4) start, `equity / positions / last_price` are written into `HostCtx`. This guarantees that the accounting view a host sees includes the latest state after this frame's seed / rebalance / funding scheduling.

**⑦ before ⑧**: funding fee settlement comes before `check_margin`. Fees are booked at mark price first and equity computed afterwards, so the equity figure used for the forced-liquidation decision is complete — understate equity by a cent and a position that should be liquidated may slip through (verbatim from the step-7/8 comment, `crates/axon-kernel/src/lifecycle.rs`: "margin check and forced liquidation (placed after funding fees, so the equity figure is complete)").

**⑨ is an idempotency note**: `sample_bar_nav` is already done inside step 3's `begin_bar_multi`; step 9 does **not** call it again. The comment specifically warns future maintainers: this entry exists only so the numbering is complete — sampling twice would produce a doubled NAV series.

### What Hold Really Means: resolve_hold

Instruments with a real bar this frame but no `SetTarget` from any host are resolved by `resolve_hold`, with two outcomes:

- **Not in the liquidation snapshot**: the instrument keeps its current `effective_targets` — i.e. "do nothing": last frame's target is this frame's target (an explicit decision, not an omission);
- **In the liquidation snapshot**: the target is zeroed. Otherwise a single Hold would "revive" the position that was just liquidated, directly conflicting with the liquidation semantics of steps 2 and 8.

This semantics (paraphrased from the post-step-4 comment, `crates/axon-kernel/src/lifecycle.rs`) is guarded by kernel unit tests: `test_hold_keeps_previous_effective_target` / `test_hold_after_liquidation_resolves_to_zero`.

### Execution Details

- **Single point of target conversion**: the conversion from `target_ratio` (equity fraction) to absolute quantity happens **only** in the sink. Neither the kernel nor hosts converts quantities, preventing the conversion convention from drifting apart at multiple sites.

- **When budget scaling applies**: only when `margin_specs` is empty and `capital_budget` exists. When total notional exposure exceeds the budget, `scale_effective_targets(budget / total_notional)` scales all targets down proportionally. Forced off when margin is enabled — leverage is exactly what target quantities amplify; scaling would cancel it (verbatim from the step-5 comment, `crates/axon-kernel/src/lifecycle.rs`).

- **Funding lookup guards against silently missed settlement**: `lookup_funding` tries three key spellings in order — as-is, with `/` stripped, `/` replaced by `-`. Reason: tables on the historical-data path use the exchange's raw symbol (e.g. `BTCUSDT`) while the kernel uses `BTC/USDT` internally; if the two normalization conventions disagree, funding fees are **silently missed**. When mark price data is missing, the instrument's most recent close is used as a fallback (aligned with `BacktestRunner`).

- **Multi-instrument broadcast**: every `BarClosedEvent` of a frame is delivered to **all** hosts; each host must filter by `ev.instrument` itself (verbatim from `on_bar_closed`'s doc comment, `crates/axon-kernel/src/lifecycle.rs`: "hosts must filter by ev.instrument themselves (symbol-fixed adapters do so naturally)").

### The Three Consistency Contracts

CHANGELOG 0.22.0 (2026-10-26) declared it the moment axon-kernel was introduced: the nine-step per-bar orchestration replicates `BacktestRunner` semantics; from 0.26.0 onward a canonical golden fingerprint regression additionally locks the numeric results of fixed workloads as baselines (details below). In terms of behavior, this means three contracts:

1. **Hold carries the last effective target forward**;
2. **Hold after liquidation resolves to zero** — the mechanisms and guard tests for both Hold outcomes are covered in "What Hold Really Means" above; not repeated here;
3. **Multi-instrument alignment per frame** (each frame decides only the instruments with a real bar this frame).

These three are backed by layered guards: the kernel unit tests named above, the canonical golden fingerprint regression (five fixed workloads, each run through `Kernel` + `BacktestSink`, comparing `RunResult` field-by-field against persisted fingerprints — source `crates/axon-integration-tests/src/canonical.rs`), and `crates/axon-worker/tests/kernel_parity.rs`, which compares the unified kernel against the legacy `BacktestRunner` field-by-field. Change any one of the nine steps, and these guards must pass before it merges.

### A Minimal Python Example: An Intent-Style Host

The host contract on the Python side is thin: a custom strategy **needs no base class** — implement `decide(bar)` or `on_bar(bar)` returning a dict with `action_type` (`"buy"` / `"sell"` / `"hold"`) / `confidence` / `target_position`; the registration entry point is `kernel.add_strategy(strategy, name=None, instrument_id=None)`. The complete, runnable shape of that contract:

```python
from axon_quant import worker

class DualMAStrategy:
    """Minimal host strategy: closed bar in, intent out; no orders, no optional callbacks."""

    def __init__(self, fast=10, slow=30):
        self.fast, self.slow = fast, slow
        self.closes = []

    def on_bar(self, bar: dict):
        self.closes.append(bar["close"])
        if len(self.closes) < self.slow:
            return {"action_type": "hold", "confidence": 0.0, "target_position": 0.0}

        fast_ma = sum(self.closes[-self.fast:]) / self.fast
        slow_ma = sum(self.closes[-self.slow:]) / self.slow
        if fast_ma > slow_ma:
            # The three intent essentials: direction + confidence + target equity fraction (the sink is the single converter to absolute quantity)
            return {"action_type": "buy", "confidence": 0.8, "target_position": 0.5}
        return {"action_type": "sell", "confidence": 0.8, "target_position": 0.0}

kernel = worker.Kernel(initial_cash=100_000.0)
kernel.add_strategy(DualMAStrategy(), name="dual_ma", instrument_id="BTCUSDT.BINANCE")
# For a bars_by_instrument_id example see modules.md; states_by_instrument_id uses the same keys
result = kernel.run(bars_by_instrument_id={"BTCUSDT.BINANCE": bars})
# This example does not implement on_fill: on the next on_bar, the bar plus the kernel-backfilled book (positions / equity) is the latest truth
```

This example differs in viewpoint from the one in [strategy-development.md](strategy-development.md) — that one shows how to write a strategy, this one stresses the **host contract surface**: emit intents only and hold no orders; the optional callbacks are left unimplemented here (empty by default). The example is deliberately minimal; for richer usage (RL / LLM hosts) see the `axon-worker` and `axon-strategy` sections of [modules.md](modules.md).

## The Kernel Owns the Order Lifecycle

### The StrategyHost Contract Surface

All interaction between a strategy and the kernel converges on a single trait, `StrategyHost` (source `crates/axon-kernel/src/host.rs`). Its header comment opens bluntly (verbatim, translated): "to the kernel, rule strategies, RL inference, and LLM signal strategies are all the same kind of thing: **after a closed bar arrives, synchronously emit a set of `OrderIntent`s**".

Three types make up the contract surface, read from the handle upward:

- **`OrderId = u64`**: a kernel-side order id is just a bare `u64`. Comment verbatim: "no order state machine is kept; all that is needed is a handle that points back to an intent" — the kernel does not need an order object; it needs the minimal credential that routes a fill back to the intent that caused it.
- **`OrderSpec`** (order specification): instrument, side, quantity, optional limit price. Comment verbatim: "`axon_core::Order` is deliberately not reused: that is the data structure of the accounting/matching layer (with order type, time-in-force, and state-machine fields), while this only expresses 'what the strategy wants to order'" — that sentence is exactly the type boundary: no accounting / matching state ever appears on the strategy side.
- **`OrderIntent`** (everything a strategy can output), three intents:

| Intent | Payload | Semantics |
|--------|---------|-----------|
| `Submit(OrderSpec)` | full order spec | order a specified quantity (limit price optional; omitted = market order, interpreted by the sink's own matching convention) |
| `Cancel(OrderId)` | kernel-side order id | cancel an order |
| `SetTarget { instrument, target_ratio }` | instrument + target equity fraction | rebalance to the target equity fraction (`∈ [-1, 1]`); fraction→quantity conversion is the sink's sole responsibility |

The trait signature itself (verbatim from the source):

```rust
pub trait StrategyHost: Send {
    /// Host name (for logging / diagnostics)
    fn name(&self) -> &str;

    /// Decision entry point for bar-closed events (required)
    fn on_event(&mut self, ev: &BarClosedEvent<'_>, ctx: &HostCtx) -> Vec<OrderIntent>;

    // The following all have default empty implementations (event foundation);
    // existing bar strategies do not need to change:
    // fn on_trade(&mut self, ev: &TradeEvent<'_>, ctx: &HostCtx) -> Vec<OrderIntent>;
    // fn on_quote(&mut self, ev: &QuoteEvent<'_>, ctx: &HostCtx) -> Vec<OrderIntent>;
    // fn on_order(&mut self, ev: &OrderEventView, ctx: &HostCtx) -> Vec<OrderIntent>;
    // fn on_fill(&mut self, ev: &FillEventView, ctx: &HostCtx) -> Vec<OrderIntent>;
}
```

The signature reveals two things:

- **Bar decisions still take only the closed-bar event and a read-only context**: `&BarClosedEvent` triggers `on_event`; `&HostCtx` carries positions / equity / last price / book snapshots / event time. Tick/quote and order reports go through separate optional callbacks and do not alter the bar main path.
- **The bar-path disciplines are unchanged**: the return value is `Vec<OrderIntent>`; "`on_event` is called only on **bar-closed** events, once per bar" and "an **empty `Vec<OrderIntent>` means 'keep the last effective target'**, not close" still hold. The new `on_trade` / `on_quote` / `on_order` / `on_fill` methods default to empty implementations. Market-data callbacks fire only outside replay and when the instrument is attributable; Order/Fill callbacks fire after accounting and are suppressed during replay. Intents returned from callbacks use the same sink submission and counter; `SetTarget` still lands only at `finish_bar`.

### Five Lifecycle Stages and Their Owners

Split an order's journey from "idea" to "booked" and the five stages are owned as follows:

| Lifecycle stage | Owner | Notes |
|-----------------|-------|-------|
| target→quantity conversion | sink | the single conversion point: `SetTarget` fraction→absolute quantity; exactly one such place allowed in the whole chain |
| order placement | kernel | lands once in step 6 `finish_bar` (`SetTarget` only registers the target at submit time; rebalance happens uniformly at bar end) |
| matching | sink (`BacktestSink` / `PaperSink` / `LiveSink`) | all mode differences are isolated inside implementations |
| bookkeeping (positions / equity) | the engine inside `KernelCore` | invisible to the strategy side |
| informing the strategy | bar snapshot back-fill + optional event callbacks | `on_event` remains bar-driven; Order/Fill additionally go through `on_order`/`on_fill` after accounting (empty by default) |

The matching and bookkeeping stages are not a documentation convention but a boundary written in source: the sink module comment (`crates/axon-kernel/src/sink.rs`) verbatim — "`ExecutionSink` is the sole exit from 'intent → fills/reports': the differences in matching fidelity across the backtest / paper / live tiers all converge inside implementations; the main loop is unaware"; and `KernelCore` (`crates/axon-kernel/src/core.rs`) is "the kernel-side proxy for the `BacktestEngine`", its module comment verbatim — "the kernel itself does **no bookkeeping** — matching, cash, positions, margin, and funding fees are all reused from the `BacktestEngine`". The kernel itself adds only three pieces of orchestration state: forward-filled last prices, final effective targets, and liquidated-instrument snapshots.

This ownership table can be verified directly from the API surface. Scan `core.rs`'s public API (31 `pub fn`s) and group by name: the nine-step orchestration advance surface (`begin_bar_multi` / `push_funding` / `check_margin` / `step` / `run` etc.), the clock (`set_clock` / `frame_ts`), read-only book views (`equity` / `positions` / `get_position` / the `last_price` family), effective-target registration and scaling (`set_effective_target` / `scale_effective_targets` / `resolve_hold` / `apply_effective_targets`), liquidation snapshots (`snapshot_liquidated` / `liquidated_before`), and fill/trade history lookup (`fills_since` / `trades_since`, paired with the `fills_len` / `trades_len` cursors). **There is no query-order / modify-order-style order-operation entry point.** Fill history can be queried — but that is a read-only lookup of **already-landed facts** (for callers to assemble fill details), not an operational surface of an order state machine.

### Contrast: The Order-Event-Callback Paradigm

Another common trading-engine paradigm hands order objects to strategies: the engine pushes receipt events (submitted / partially filled / fully filled / rejected) to the strategy as callbacks; the order state machine is self-recorded and self-managed by the strategy, so execution details become part of strategy code. This kernel chose the intent-style contract: the strategy states a target, the kernel answers for the account — the reasons are in §4.

## Why Bar Decisions Dominate and Callbacks Stay Auxiliary

### Reason 1: AI Strategies Are Not Consumers of Order Events

None of the three host strategy classes has "orders" in its mental model. Rule strategies compute indicators and target positions; RL inference is a pure function — observation in, target out (`add_rl_strategy` produces the target_ratio through an SB3 `predict` callback; see modules.md); one decision of an LLM signal strategy is a single expensive inference call, and having it interrupted by asynchronous execution details like "partial fill" only makes context management uncontrollable. Order receipts are an execution-layer detail; pushing them at any of the three classes forces it to carry its own execution bookkeeping, while "closed bar in, intent out" is the one shape all three classes can unify on (for the host.rs header quote see §3.1). Design doc 4.4 also adds a performance footnote for the synchronous signature — `on_event` comment verbatim: "synchronous call: deliberately no async, avoiding a runtime switch once per bar".

### Reason 2: Deterministic Replay Requires a Single Owner for the Order State Machine

From 0.22.0 the kernel is event-sourced: an append-only JSONL journal + RunManifest + stateful replay, and resume reconciliation holds only because "the same event stream replays into the same book" (CHANGELOG 0.22.0, original text: `resume_replay` is "field-by-field equal to the full run after replay"). For that sentence to hold, order state transitions must have exactly **one** owner: if the state machine were scattered across strategies — each recording its own open orders, each computing its own partial fills — journal replay could restore only the kernel's book, not the strategies' memory, and reconciliation would never line up.

The hard evidence comes from fixing resume reconciliation: the reconciliation false-positive fixes recorded in CHANGELOG 0.23.0 (routing replayed fills through `add_fill_replay` to grow the order mirror, skipping the set-difference comparison for the unverified open-order set, and the start of the fill-reconciliation window) are all kernel-side order / fill state accuracy issues. With the state machine collapsed to a kernel single point, replay correctness is backed by the three guard layers introduced in §2: kernel unit tests (including the two-branch Hold cases), the canonical golden fingerprint regression (0.26.0), and the unified-kernel ↔ legacy `BacktestRunner` field-by-field comparison in `crates/axon-worker/tests/kernel_parity.rs` (no `#[ignore]`; it runs with the full test suite).

### Reason 3: One Implementation, Zero Differences across Backtest / Paper / Live

The three modes share the same main loop (§2); differences are compressed into exactly two places: the data pump and the `ExecutionSink`. Historical backtesting feeds bar sequences straight in as `BarClosed` events via `build_frames` (`crates/axon-kernel/src/pump.rs`); the real-time path uses `KernelPump` on top of a WS feed; on the execution side, per the sink.rs quote, "the differences in matching fidelity across the three tiers all converge inside implementations; the main loop is unaware". For strategies this is a hard promise: the same `StrategyHost` runs in paper / live exactly as it ran in backtest.

Run it the other way: if strategies subscribed to receipt callbacks, three things would each have to be aligned — receipt **timing** (live reports are naturally out of order, backtest knows the frame already), **partial-fill granularity** (the three matching tiers differ), and **rejection-reason formats** (a real counterparty venue and local matching cannot be made to behave identically). Each of the three would need per-mode adaptation — three execution adaptations per strategy. Under the intent-style contract that adaptation lives only in the sink: change it in one place and all three modes get it at once.

### Reason 4: A Smaller Error Surface

Open orders, cancellations, and partial fills are the disaster zone of strategy bugs: forgetting to cancel stale orders after forced liquidation (orphan orders), duplicate orders from one signal, Hold-semantics drift moving positions it should not touch. Once execution is collapsed, this logic exists in exactly one place — in the kernel and the sink — covered by kernel unit tests and the three consistency contracts of §2; the strategy layer never gets a chance to write a second state machine that fights the first.

The shrinkage has type-level evidence too: what a strategy can express is narrowed to the finite set of the three `OrderIntent` variants (submit / cancel / set target), with no backdoors such as "set position directly" or "set cash directly" — the API surface scanned in §3.2 is the proof. The room for error is removed by the architecture, not caught by review.

### The Cost and the Boundary

The trade-off is not free: bar decisions remain the main path, but the kernel now offers optional read-only `on_trade` / `on_quote` / `on_order` / `on_fill` callbacks (empty by default, suppressed during replay). Intents returned by callbacks go through the same submission and risk checks, and callback `SetTarget` requests are deferred to bar end. Market-making repricing, book features, and fill reactions are therefore possible without taking over the order state machine. The boundary: callbacks must not hold or mutate order objects, keep a second OMS, or bypass the kernel to change positions; tick/quote callbacks are live/paper only, and historical tick replay is out of scope.

- **When the bar period equals the decision period** (this repository's default shape), the cost for bar-target decisions is roughly zero — decisions already happen after bar close;
- **Intra-bar triggers** (tick-level repricing, book-event driving) use those optional callbacks, while orders and accounting remain owned by the kernel/sink. Strategies requiring deep historical books, L3 tick matching, or synchronous rebalancing inside a callback still exceed the current contract.

## The Layered Meaning of "Event-Driven"

### Claim ↔ Implementation-Layer Mapping

"Event-driven trading engine" is the repository's self-description in several places. Read literally, it maps onto the three implementation layers as follows:

| Where the claim appears | Content | Implementation anchor |
|--------------------------|---------|------------------------|
| README (EN / CN) introduction | "An event-driven trading engine for quantitative trading and reinforcement learning" | architecture-philosophy layer: events, determinism, replayability |
| docs index (`docs/en/index.md`) | AXON brand positioning sentence: "…is an event-driven trading engine designed for quantitative trading and reinforcement learning" | same as above (brand-name semantics) |
| ADR 0001 (`docs/zh/adr/0001-rust-as-core-language.md`) | "AXON is an event-driven trading engine with extreme requirements on latency, throughput, and memory safety" | same as above |
| — | **scheduling layer ✔** | the `EventQueue` binary heap driving by timestamp (a frame assembles into a full `GridFrame` before a lifecycle pass triggers) + journal deterministic replay + resume reconciliation |
| — | **matching layer ✔** | the `BacktestEngine` order-event main loop of `crates/axon-backtest` (`order_submitted` / `order_cancelled` / `order_modified` / `fill`) |
| — | **strategy layer = a deliberate trade-off** | primarily bar-level target decisions (`on_bar → OrderIntent`), with optional read-only tick/quote/order/fill callbacks; the kernel still owns the order state machine; reasons in §4 |

This mapping agrees with the README's strategy-paradigm note: the event-driven design lives in the scheduling layer (EventQueue main loop + deterministic journal replay) and the matching layer (`BacktestEngine` order events). The kernel owns the order lifecycle and accounting; strategies receive read-only event views and return intents. The same position as §3 / §4.

### Relation to the Project's Own Evolution

On the timeline this is not a "change of mind" but consistency:

- When `axon-kernel` was introduced in 0.22.0 (2026-10-26), it declared up front that the nine-step per-bar orchestration replicates `BacktestRunner` semantics (original quoted in §2) — bar-level target decisions have been the behavioral baseline since the `BacktestRunner` era, and the `StrategyHost` contract is a consolidation of existing behavior, not a new invention;
- The "true event engine" was never deprecated: `BacktestEngine` is not only still maintained, it is the bookkeeping substance of `KernelCore` (§3.2: matching, cash, positions, margin, funding fees are all reused from it). The two paths coexist in the repository, and 0.27.0 even made the three backtest entry points (`BacktestEngine.run` / `BacktestRunner.run` / `Kernel.run_history`) release the GIL in the same batch — they are members of the same lineage, maintained in parallel and optimized together, not an old-replaced-by-new relation.

Conclusion: the README's "event-driven" is a sentence that holds layer by layer — the scheduling layer and the matching layer are **fact**, the strategy layer is a **deliberate promise** (written in plain text in the README paradigm note). Read layer by layer, what you get is a layered implementation, not a drifting roadmap.
