# Benchmarking methodology

Goal: reproducible numbers, no unsupported claims.

## What is measured

| Metric | How |
|---|---|
| Startup | wall time from `BrowserProcess::spawn` call to the DevTools endpoint answering |
| Idle RSS | `/proc` resident memory summed over the whole Chromium process tree, 500 ms after startup |
| Navigation | `Page.navigate` + `Page.loadEventFired`, median of N rounds on a local static page |
| Screenshot | `Page.captureScreenshot` (PNG, viewport), median |
| DOM snapshot | the interactive-element snapshot script, median |

CPU time is available per process tree (`ProcessSnapshot::cpu_ticks`) but is
not yet summarized in the report.

## Procedure

```bash
cargo build --release -p jx-browser
./target/release/jx-browser benchmark --rounds 5 --json benchmarks/results-local.json
```

- Same host, same Chromium binary, same local test page for every metric.
- Each round starts a fresh browser with a fresh profile; the profile is
  removed afterwards.
- Lightweight and Full modes are measured identically in the same run
  (`by_mode` in the JSON) so the comparison is fair.
- p50 is reported; the raw JSON includes the rounds count, Chromium path,
  platform and page URL.

## Reference measurement

Ubuntu 26.04, x86_64, 2 vCPU, 7.7 GiB RAM, Chromium 160.0.8195.19, 3 rounds:

| Metric | lightweight | full |
|---|---|---|
| startup p50 | 111 ms | 343 ms |
| idle RSS p50 | 366 MB | 1095 MB |

Lightweight mode ran the Chromium headless shell (1259); full mode ran the
full Chromium browser. Absolute numbers depend on the host, the Chromium
build and the page; only same-host comparisons are meaningful.

## Comparing against other browsers

The harness currently measures JX Browser itself. Comparing against plain
Chrome/Playwright requires driving those tools with the same page and
metrics; until that harness exists, no comparative claims are made.
