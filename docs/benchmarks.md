# Benchmarks

Measured numbers only, with host and method stated. Absolute values
move with host load; comparisons are valid within a run on the same
Chromium build and page. Reproduce with:

```bash
jx-browser benchmark --rounds 9 --json bench.json
```

The benchmark serves a local fixture page (form + 300 link/button
rows, ~600 interactive elements) on loopback and measures startup,
idle RSS, navigation, screenshot, DOM snapshot, compact snapshot
(time + markdown bytes), click latency, and session density
(create+navigate 1/5/10 sessions, process vs context isolation,
summed RSS with shared-process RSS split across contexts).

## 2026-12-30 run (v0.5.0 + perf pass)

Host: Linux x64 VM, 4 vCPU, 8 GB RAM, **under parallel load**
(load average 3.5–6.2 during the runs; other agents building).
Chrome for Testing 159.0.8154.112, lightweight mode
(chrome-headless-shell), release binary, rounds=9, p50.

| Metric | p50 |
|---|---|
| Startup + first session | 134 ms |
| Idle RSS (lightweight / full) | 367 MB / ~1070 MB |
| Navigation (local fixture) | 24 ms |
| Screenshot PNG | 44 ms |
| DOM snapshot (~600 elements) | 79 ms |
| Compact snapshot | 81 ms, 7,727 B markdown |
| Click (auto-wait + dispatch) | 20.7 ms |

Density, create+navigate sequentially, summed RSS:

| Sessions | Process mode | Context mode |
|---|---|---|
| 1 | 230 ms / 394 MB | 240 ms / 466 MB |
| 5 | 1,339 ms / 2,005 MB | 671 ms / 875 MB |
| 10 | 2,479 ms / 4,011 MB | 1,574 ms / 1,384 MB |

Context mode at 10 sessions: ~1.6x faster to create+navigate and
~2.9x less summed RSS than process mode on this loaded host. The
2026-12-27 recording on a quieter host was context 1.05 s / 1242 MB
vs process 2.33 s / 3889 MB (~2.2x / ~3.1x); the memory ratio
reproduces, the time ratio compresses under load. Process mode
remains the default isolation boundary; context mode is opt-in for
trusted same-tenant agents.

## Click latency fix (before/after, same harness)

Auto-wait stability polling used a fixed 50 ms sleep between the
two bounding-box samples, and each poll re-ran the full locator
scan (including re-parsing the ~27 KB locator-helpers script).
Measured click p50 was 56.5 ms. The stability re-check now happens
after one frame (~16 ms) and re-reads only the matched element's
box/enabled state by its hit selector; not-found/disabled waits
keep the 50 ms cadence. Click p50 after: **20.7 ms** (host load was
higher during the after run, so this understates the gain).

## Playwright head-to-head (2026-12-30, same loaded host)

Same Chrome 159 build and locally served store page (9.9 KB, 30
product cards), jx via TS SDK → MCP stdio, Playwright via
playwright-core. Medians; treat as directional under load.

| Metric | jx (shell) | PW full | PW shell |
|---|---|---|---|
| Startup + first session | 335 ms | 1,022 ms | 285 ms |
| Navigation | 131 ms | 210 ms | 99 ms |
| Click | 94 ms | 72 ms | 62 ms |
| Screenshot | 82 ms | 103 ms | 55 ms |
| Agent snapshot | 6.7 ms, 4,482 B | 29 ms, 10,324 B | 20 ms, 10,324 B |
| 10 sessions create+navigate | 4,118 ms, +575 MB PSS | 5,582 ms, +822 MB | 1,230 ms, +211 MB |

Reading: the compact snapshot remains ~3x faster and ~2.3x smaller
than ariaSnapshot. Click through the full MCP/SDK stack under load
still trails Playwright in this run (the in-process click measured
above is 20.7 ms; MCP stdio + SDK + load account for the rest).
10-session density in process mode remains the structural gap vs
Playwright contexts — context mode (above) is the answer when
isolation allows it. The 2026-12-24 quieter-host recording had jx
click at 2.2–3.3 ms in-process and snapshot 7.8–8.4 ms; do not
compare absolute numbers across hosts/loads.

## Real-site corpus + snapshot hot path (2026-12-30, wave 5)

Local fixtures simulating messy real pages live in
`crates/jx-session/tests/corpus/` (SPA re-render, infinite scroll,
cookie wall, heavy DOM with 5,000 interactive elements,
shadow+iframe mix, 200-row table + forms), served on loopback —
no external network in CI. `corpus_messy_real_pages` asserts
snapshot/locator/action success and compact-payload bounds on
every fixture (heavy: 2,000 elements at cap, 3,004 truncated,
9,614 B compact markdown). Timing harness (release, rounds=15,
p50 per fixture):

```bash
cargo test --release -p jx-session --test corpus corpus_perf -- --ignored --nocapture
```

Host: same 4 vCPU VM, Chrome 159 headless-shell, under parallel
agent load (load average 0.5–3.1 across runs), so absolutes move;
the heavy-page change is far outside that noise. Before = one run
(load ~2.8); after = median of four runs' p50s.

| Fixture | Snapshot before | Snapshot after | Compact after | Locator after |
|---|---|---|---|---|
| SPA (33 els) | 3.8 ms | ~2.8 ms | ~2.7 ms | ~2.5 ms |
| Cookie wall (5 els) | 1.3 ms | ~1.4 ms | ~1.4 ms | ~2.4 ms |
| Heavy DOM (2,000 els, cap) | **2,102 ms** | **~254 ms** | ~241 ms | ~67 ms |
| Shadow+iframe (42 els) | 3.6 ms | ~3.2 ms | ~3.5 ms | ~2.9 ms |
| Tables+forms (204 els) | 28.6 ms | ~17 ms | ~17 ms | ~7.6 ms |

What was slow: the snapshot script walked the composed tree
three times, interleaved `data-jx-ref` assignment with
`checkVisibility`/`getBoundingClientRect` reads (forcing a
style/layout recalc per element), computed `nth-of-type` by
scanning all siblings for every element and ancestor (O(n²) on
long lists), and did label/text work for elements past the
2,000-element payload cap. Fixes: one shared traversal, a
read-only visibility phase before any DOM mutation, a per-parent
sibling-index cache, cap check before label/text/selector work,
wrapping-label lookup only for labelable elements, null fields
omitted from the CDP payload, and locator helpers parsed once
per resolve instead of twice. In-page primitives on the heavy
fixture measure ~40 ms total; most of the remaining ~254 ms is
CDP `returnByValue` transfer/parse of the 2,000-row payload.
Semantic-locator scan on the heavy page (~67 ms) did not
measurably move and remains the next hot path.
