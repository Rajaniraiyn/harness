# bench results

- date (UTC): 2026-11-17
- commit: bb18454-dirty
- os/arch: windows/x86_64
- cpu: Intel64 Family 6 Model 186 Stepping 2, GenuineIntel (16 logical)
- runs: 5 (median), scale 1

## net

| scenario | metric | net | reqwest | ureq | winner |
|---|---|---:|---:|---:|---|
| seq | cpu_ms | 703 | 500 | 219 | ureq ×3.21 |
| seq | cpu_ns_op | 70312 | 50000 | 21875 | ureq ×3.21 |
| seq | cycles_op | 221457 | 150984 | 63081 | ureq ×3.51 |
| seq | ops_s | 13464 | 20462 | 29864 | ureq ×2.22 |
| seq | p50_lat_us | 71.00 | 47.00 | 32.00 | ureq ×2.22 |
| seq | p99_lat_us | 125 | 81.00 | 61.00 | ureq ×2.05 |
| seq | peak_rss_kb | 9328 | 7252 | 6124 | ureq ×1.52 |
| seq | rss_kb | 9328 | 7252 | 6124 | ureq ×1.52 |
| seq | threads | 8.00 | 21.00 | 4.00 | ureq ×2.00 |
| seq | wall_ms | 743 | 489 | 335 |  |
| conc | cpu_ms | 2938 | 1094 | 2188 | reqwest ×2.69 |
| conc | cpu_ns_op | 147110 | 54775 | 109550 | reqwest ×2.69 |
| conc | cycles_op | 425386 | 174045 | 313819 | reqwest ×2.44 |
| conc | ops_s | 77798 | 108823 | 96690 | reqwest ×1.40 |
| conc | peak_rss_kb | 18560 | 13824 | 27584 | reqwest ×1.34 |
| conc | rss_kb | 16840 | 13668 | 23248 | reqwest ×1.23 |
| conc | threads | 30.00 | 21.00 | 4.00 | ureq ×7.50 |
| conc | wall_ms | 257 | 183 | 207 |  |
| big | cpu_ms | 78.12 | 46.88 | 46.88 | reqwest ×1.67 |
| big | cpu_ns_op | 7812500 | 4687500 | 4687500 | reqwest ×1.67 |
| big | cycles_op | 16857986 | 15886234 | 9561906 | ureq ×1.76 |
| big | mb_s | 1396 | 1595 | 2277 | ureq ×1.63 |
| big | ops_s | 133 | 152 | 217 | ureq ×1.63 |
| big | peak_rss_kb | 9768 | 8228 | 6024 | ureq ×1.62 |
| big | rss_kb | 9740 | 7824 | 6024 | ureq ×1.62 |
| big | threads | 8.00 | 21.00 | 4.00 | ureq ×2.00 |
| big | wall_ms | 75.12 | 65.75 | 46.07 |  |
| sse | cpu_ms | 15.62 | 0.00 | 0.00 | reqwest ×inf |
| sse | cpu_ns_op | 156 | 0.00 | 0.00 | reqwest ×inf |
| sse | cycles_op | 527 | 160 | 109 | ureq ×4.84 |
| sse | ops_s | 4933862 | 22005589 | 24244187 | ureq ×4.91 |
| sse | peak_rss_kb | 10212 | 7888 | 6024 | ureq ×1.70 |
| sse | rss_kb | 10200 | 7404 | 6024 | ureq ×1.69 |
| sse | threads | 8.00 | 21.00 | 4.00 | ureq ×2.00 |
| sse | wall_ms | 20.27 | 4.54 | 4.12 |  |
| ws | cpu_ms | 672 | – | – |  |
| ws | cpu_ns_op | 33594 | – | – |  |
| ws | cycles_op | 91971 | – | – |  |
| ws | ops_s | 25427 | – | – |  |
| ws | p50_rtt_us | 37.00 | – | – |  |
| ws | p99_rtt_us | 65.00 | – | – |  |
| ws | peak_rss_kb | 9100 | – | – |  |
| ws | rss_kb | 9100 | – | – |  |
| ws | threads | 9.00 | – | – |  |
| ws | wall_ms | 787 | – | – |  |

Legend: medians over runs, each run a fresh process. `ops_s`/`mb_s`/`speedup` higher is
better, everything else lower. **winner** compares ours (first column) against the best
other column: `ours ×k` = ours better by k, `<name> ×k` = that system better by k.
`cpu_ns_op` = process CPU (all threads, user+kernel) per op; `p50/p99_*` are per-op
latencies (`rtt_ns` = two wakes, `join_ns` = spawn→complete→join, `late_us` = timer
lateness past its deadline). Baseline SSE (`reqwest`/`ureq`) only frames events, it does
not parse fields. ureq gets 64 idle connections per host to match the 64 clients.
