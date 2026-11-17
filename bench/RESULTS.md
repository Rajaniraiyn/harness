# bench results

- date (UTC): 2026-11-17
- commit: 013714a-dirty
- os/arch: windows/x86_64
- cpu: Intel64 Family 6 Model 186 Stepping 2, GenuineIntel (16 logical)
- runs: 5 (median), scale 1

## rt

| scenario | metric | rt | tokio-mt | tokio-ct | winner |
|---|---|---:|---:|---:|---|
| spawn | cpu_ms | 438 | 188 | 62.50 | tokio-ct ×7.00 |
| spawn | cpu_ns_op | 2188 | 938 | 312 | tokio-ct ×7.00 |
| spawn | cycles_op | 6806 | 2769 | 943 | tokio-ct ×7.22 |
| spawn | ops_s | 592214 | 2062221 | 3064617 | tokio-ct ×5.17 |
| spawn | p50_join_ns | 2000 | 400 | 300 | tokio-ct ×6.67 |
| spawn | p99_join_ns | 3700 | 800 | 500 | tokio-ct ×7.40 |
| spawn | peak_rss_kb | 5756 | 6404 | 5964 | **ours ×1.04** |
| spawn | rss_kb | 5756 | 6404 | 5964 | **ours ×1.04** |
| spawn | threads | 7.00 | 20.00 | 4.00 | tokio-ct ×1.75 |
| spawn | wall_ms | 338 | 96.98 | 65.26 |  |
| fanout | cpu_ms | 906 | 1047 | 297 | tokio-ct ×3.05 |
| fanout | cpu_ns_op | 906 | 1047 | 297 | tokio-ct ×3.05 |
| fanout | cycles_op | 2565 | 2951 | 876 | tokio-ct ×2.93 |
| fanout | ops_s | 1867745 | 2424783 | 3296226 | tokio-ct ×1.76 |
| fanout | peak_rss_kb | 113876 | 279004 | 286204 | **ours ×2.45** |
| fanout | rss_kb | 12372 | 5596 | 13308 | tokio-mt ×2.21 |
| fanout | threads | 11.00 | 20.00 | 4.00 | tokio-ct ×2.75 |
| fanout | wall_ms | 535 | 412 | 303 |  |
| pingpong | cpu_ms | 1594 | 766 | 250 | tokio-ct ×6.38 |
| pingpong | cpu_ns_op | 1594 | 766 | 250 | tokio-ct ×6.38 |
| pingpong | cycles_op | 4652 | 2211 | 760 | tokio-ct ×6.12 |
| pingpong | ops_s | 804497 | 2573981 | 3816740 | tokio-ct ×4.74 |
| pingpong | p50_rtt_ns | 700 | 300 | 200 | tokio-ct ×3.50 |
| pingpong | p99_rtt_ns | 4300 | 800 | 400 | tokio-ct ×10.75 |
| pingpong | peak_rss_kb | 12644 | 13276 | 12816 | tie |
| pingpong | rss_kb | 12644 | 13276 | 12076 | tokio-ct ×1.05 |
| pingpong | threads | 8.00 | 20.00 | 4.00 | tokio-ct ×2.00 |
| pingpong | wall_ms | 1243 | 389 | 262 |  |
| timers | cpu_ms | 1641 | 1141 | 93.75 | tokio-ct ×17.50 |
| timers | cpu_ns_op | 16406 | 11406 | 938 | tokio-ct ×17.50 |
| timers | cycles_op | 53276 | 29881 | 2685 | tokio-ct ×19.84 |
| timers | ops_s | 261401 | 1153476 | 1078345 | tokio-mt ×4.41 |
| timers | p50_late_us | 183692 | 14182 | 30103 | tokio-mt ×12.95 |
| timers | p99_late_us | 237910 | 24584 | 33794 | tokio-mt ×9.68 |
| timers | peak_rss_kb | 77540 | 57476 | 58676 | tokio-mt ×1.35 |
| timers | rss_kb | 11244 | 6524 | 7076 | tokio-mt ×1.72 |
| timers | threads | 28.00 | 20.00 | 4.00 | tokio-ct ×7.00 |
| timers | wall_ms | 383 | 86.69 | 92.73 |  |
| blocking | cpu_ms | 0.00 | 766 | 516 | **ours ×inf** |
| blocking | cpu_ns_op | 0.00 | 76562 | 51562 | **ours ×inf** |
| blocking | cycles_op | 5612 | 183154 | 164569 | **ours ×29.33** |
| blocking | ops_s | 1244400 | 143570 | 148187 | **ours ×8.40** |
| blocking | peak_rss_kb | 5320 | 10704 | 9736 | **ours ×1.83** |
| blocking | rss_kb | 4364 | 7084 | 6332 | **ours ×1.45** |
| blocking | threads | 8.00 | 128 | 78.00 | **ours ×9.75** |
| blocking | wall_ms | 8.04 | 69.65 | 67.48 |  |
| cpu | cores | 16.00 | 16.00 | – |  |
| cpu | cpu_ms | 656 | 672 | – | tie |
| cpu | cpu_ns_op | 10253906 | 10498047 | – | tie |
| cpu | cycles_op | 30899568 | 30326246 | – | tie |
| cpu | ops_s | 1211 | 1216 | – | tie |
| cpu | peak_rss_kb | 4316 | 4684 | – | **ours ×1.09** |
| cpu | rss_kb | 4316 | 4680 | – | **ours ×1.08** |
| cpu | speedup | 11.86 | 11.88 | – | tie |
| cpu | threads | 20.00 | 20.00 | – | tie |
| cpu | wall_ms | 52.84 | 52.64 | – |  |
| idle | idle_cpu_ms | 0.00 | 0.00 | 0.00 | tie |
| idle | idle_mcycles | 0.88 | 0.73 | 0.70 | tokio-ct ×1.25 |
| idle | peak_rss_kb | 4020 | 4684 | 4268 | **ours ×1.06** |
| idle | rss_create_kb | 12.00 | 408 | 48.00 | **ours ×4.00** |
| idle | rss_kb | 4020 | 4680 | 4268 | **ours ×1.06** |
| idle | threads | 6.00 | 19.00 | 4.00 | tokio-ct ×1.50 |

## net

| scenario | metric | net | reqwest | ureq | winner |
|---|---|---:|---:|---:|---|
| seq | cpu_ms | 1656 | 766 | 219 | ureq ×7.57 |
| seq | cpu_ns_op | 165625 | 76562 | 21875 | ureq ×7.57 |
| seq | cycles_op | 484420 | 232730 | 89057 | ureq ×5.44 |
| seq | ops_s | 5969 | 13248 | 20737 | ureq ×3.47 |
| seq | p50_lat_us | 159 | 69.00 | 46.00 | ureq ×3.46 |
| seq | p99_lat_us | 332 | 136 | 98.00 | ureq ×3.39 |
| seq | peak_rss_kb | 9624 | 7284 | 6132 | ureq ×1.57 |
| seq | rss_kb | 9624 | 7284 | 6128 | ureq ×1.57 |
| seq | threads | 8.00 | 21.00 | 4.00 | ureq ×2.00 |
| seq | wall_ms | 1675 | 755 | 482 |  |
| conc | cpu_ms | 7016 | 1656 | 3000 | reqwest ×4.24 |
| conc | cpu_ns_op | 351343 | 82945 | 150240 | reqwest ×4.24 |
| conc | cycles_op | 1045924 | 250500 | 453228 | reqwest ×4.18 |
| conc | ops_s | 8568 | 69726 | 62695 | reqwest ×8.14 |
| conc | peak_rss_kb | 17284 | 13372 | 27584 | reqwest ×1.29 |
| conc | rss_kb | 16376 | 13356 | 23236 | reqwest ×1.23 |
| conc | threads | 76.00 | 21.00 | 4.00 | ureq ×19.00 |
| conc | wall_ms | 2331 | 286 | 318 |  |
| big | cpu_ms | 234 | 109 | 125 | reqwest ×2.14 |
| big | cpu_ns_op | 23437500 | 10937500 | 12500000 | reqwest ×2.14 |
| big | cycles_op | 63944146 | 30793068 | 25383566 | ureq ×2.52 |
| big | mb_s | 332 | 468 | 512 | ureq ×1.54 |
| big | ops_s | 31.65 | 44.66 | 48.86 | ureq ×1.54 |
| big | peak_rss_kb | 9360 | 8208 | 6020 | ureq ×1.55 |
| big | rss_kb | 9068 | 8208 | 6020 | ureq ×1.51 |
| big | threads | 8.00 | 20.00 | 4.00 | ureq ×2.00 |
| big | wall_ms | 316 | 224 | 205 |  |
| sse | cpu_ms | 46.88 | 0.00 | 15.62 | reqwest ×inf |
| sse | cpu_ns_op | 469 | 0.00 | 156 | reqwest ×inf |
| sse | cycles_op | 1044 | 149 | 99.07 | ureq ×10.54 |
| sse | ops_s | 2401422 | 23449408 | 26202704 | ureq ×10.91 |
| sse | peak_rss_kb | 10300 | 7908 | 6028 | ureq ×1.71 |
| sse | rss_kb | 9416 | 7908 | 6024 | ureq ×1.56 |
| sse | threads | 9.00 | 21.00 | 4.00 | ureq ×2.25 |
| sse | wall_ms | 41.64 | 4.26 | 3.82 |  |
| ttfb | cold_ms | 528 | 730 | 491 | ureq ×1.07 |
| ttfb | p50_warm_us | 162196 | 169820 | 166564 | tie |
| ttfb | p99_warm_us | 169904 | 179764 | 171188 | tie |

## startup & size

| binary | startup_ms (noop, median of 20) | size_kb |
|---|---:|---:|
| bench-std | 5.12 | 110 |
| bench-rt | 5.32 | 225 |
| bench-tokio | 7.43 | 403 |
| bench-tokio (ct) | 6.87 | 403 |
| bench-net | 8.19 | 321 |
| bench-reqwest | 10.35 | 3286 |
| bench-ureq | 8.99 | 1661 |

Legend: medians over runs, each run a fresh process. `ops_s`/`mb_s`/`speedup` higher is
better, everything else lower. **winner** compares ours (first column) against the best
other column: `ours ×k` = ours better by k, `<name> ×k` = that system better by k.
`cpu_ns_op` = process CPU (all threads, user+kernel) per op; `p50/p99_*` are per-op
latencies (`rtt_ns` = two wakes, `join_ns` = spawn→complete→join, `late_us` = timer
lateness past its deadline). Baseline SSE (`reqwest`/`ureq`) only frames events, it does
not parse fields. ureq gets 64 idle connections per host to match the 64 clients.

---

# Baseline: committed 013714a (git worktree, same harness, run ~15 min later)

Machine was shared with concurrent compiles in both runs; compare ratios within a run, not absolute numbers across runs.

## rt

| scenario | metric | rt | tokio-mt | tokio-ct | winner |
|---|---|---:|---:|---:|---|
| spawn | cpu_ms | 250 | 156 | 62.50 | tokio-ct ×4.00 |
| spawn | cpu_ns_op | 1250 | 781 | 312 | tokio-ct ×4.00 |
| spawn | cycles_op | 3668 | 2366 | 866 | tokio-ct ×4.24 |
| spawn | ops_s | 949204 | 2403687 | 3352600 | tokio-ct ×3.53 |
| spawn | p50_join_ns | 700 | 400 | 300 | tokio-ct ×2.33 |
| spawn | p99_join_ns | 4000 | 700 | 400 | tokio-ct ×10.00 |
| spawn | peak_rss_kb | 5744 | 6388 | 5968 | **ours ×1.04** |
| spawn | rss_kb | 5744 | 6388 | 5968 | **ours ×1.04** |
| spawn | threads | 6.00 | 20.00 | 4.00 | tokio-ct ×1.50 |
| spawn | wall_ms | 211 | 83.21 | 59.66 |  |
| fanout | cpu_ms | 1125 | 938 | 297 | tokio-ct ×3.79 |
| fanout | cpu_ns_op | 1125 | 938 | 297 | tokio-ct ×3.79 |
| fanout | cycles_op | 3271 | 2888 | 851 | tokio-ct ×3.84 |
| fanout | ops_s | 1591249 | 2490191 | 3404671 | tokio-ct ×2.14 |
| fanout | peak_rss_kb | 145864 | 279000 | 286180 | **ours ×1.91** |
| fanout | rss_kb | 20000 | 5580 | 13332 | tokio-mt ×3.58 |
| fanout | threads | 13.00 | 20.00 | 4.00 | tokio-ct ×3.25 |
| fanout | wall_ms | 628 | 402 | 294 |  |
| pingpong | cpu_ms | 1188 | 703 | 234 | tokio-ct ×5.07 |
| pingpong | cpu_ns_op | 1188 | 703 | 234 | tokio-ct ×5.07 |
| pingpong | cycles_op | 3237 | 2024 | 685 | tokio-ct ×4.72 |
| pingpong | ops_s | 1078223 | 2817792 | 4228337 | tokio-ct ×3.92 |
| pingpong | p50_rtt_ns | 600 | 200 | 200 | tokio-mt ×3.00 |
| pingpong | p99_rtt_ns | 3800 | 600 | 400 | tokio-ct ×9.50 |
| pingpong | peak_rss_kb | 12632 | 13284 | 12800 | tie |
| pingpong | rss_kb | 12632 | 13284 | 12060 | tokio-ct ×1.05 |
| pingpong | threads | 7.00 | 19.00 | 3.00 | tokio-ct ×2.33 |
| pingpong | wall_ms | 927 | 355 | 236 |  |
| timers | cpu_ms | 734 | 1109 | 93.75 | tokio-ct ×7.83 |
| timers | cpu_ns_op | 7344 | 11094 | 938 | tokio-ct ×7.83 |
| timers | cycles_op | 21325 | 27540 | 2607 | tokio-ct ×8.18 |
| timers | ops_s | 385200 | 1213741 | 1103152 | tokio-mt ×3.15 |
| timers | p50_late_us | 129618 | 12786 | 28283 | tokio-mt ×10.14 |
| timers | p99_late_us | 154564 | 22181 | 32989 | tokio-mt ×6.97 |
| timers | peak_rss_kb | 68308 | 57468 | 58680 | tokio-mt ×1.19 |
| timers | rss_kb | 10764 | 6524 | 7080 | tokio-mt ×1.65 |
| timers | threads | 24.00 | 20.00 | 4.00 | tokio-ct ×6.00 |
| timers | wall_ms | 260 | 82.39 | 90.65 |  |
| blocking | cpu_ms | 31.25 | 469 | 359 | **ours ×11.50** |
| blocking | cpu_ns_op | 3125 | 46875 | 35938 | **ours ×11.50** |
| blocking | cycles_op | 5787 | 118431 | 136026 | **ours ×20.46** |
| blocking | ops_s | 1229891 | 197961 | 172251 | **ours ×6.21** |
| blocking | peak_rss_kb | 5576 | 10308 | 9724 | **ours ×1.74** |
| blocking | rss_kb | 4448 | 6344 | 6344 | **ours ×1.43** |
| blocking | threads | 9.00 | 94.00 | 77.00 | **ours ×8.56** |
| blocking | wall_ms | 8.13 | 50.52 | 58.05 |  |
| cpu | cores | 16.00 | 16.00 | – |  |
| cpu | cpu_ms | 656 | 625 | – | tokio-mt ×1.05 |
| cpu | cpu_ns_op | 10253906 | 9765625 | – | tokio-mt ×1.05 |
| cpu | cycles_op | 29915942 | 29661420 | – | tie |
| cpu | ops_s | 1114 | 1231 | – | tokio-mt ×1.11 |
| cpu | peak_rss_kb | 4304 | 4684 | – | **ours ×1.09** |
| cpu | rss_kb | 4304 | 4684 | – | **ours ×1.09** |
| cpu | speedup | 10.52 | 12.03 | – | tokio-mt ×1.14 |
| cpu | threads | 20.00 | 20.00 | – | tie |
| cpu | wall_ms | 57.44 | 51.98 | – |  |
| idle | idle_cpu_ms | 0.00 | 0.00 | 0.00 | tie |
| idle | idle_mcycles | 0.60 | 1.16 | 0.84 | **ours ×1.40** |
| idle | peak_rss_kb | 4008 | 4688 | 4276 | **ours ×1.07** |
| idle | rss_create_kb | 8.00 | 428 | 48.00 | **ours ×6.00** |
| idle | rss_kb | 4008 | 4672 | 4264 | **ours ×1.06** |
| idle | threads | 6.00 | 19.00 | 3.00 | tokio-ct ×2.00 |

## net

| scenario | metric | net | reqwest | ureq | winner |
|---|---|---:|---:|---:|---|
| seq | cpu_ms | 1938 | 891 | 344 | ureq ×5.64 |
| seq | cpu_ns_op | 193750 | 89062 | 34375 | ureq ×5.64 |
| seq | cycles_op | 588295 | 249762 | 114660 | ureq ×5.13 |
| seq | ops_s | 4737 | 11917 | 17074 | ureq ×3.60 |
| seq | p50_lat_us | 185 | 75.00 | 46.00 | ureq ×4.02 |
| seq | p99_lat_us | 438 | 245 | 138 | ureq ×3.17 |
| seq | peak_rss_kb | 9772 | 7284 | 6124 | ureq ×1.60 |
| seq | rss_kb | 9772 | 7280 | 6124 | ureq ×1.60 |
| seq | threads | 9.00 | 21.00 | 4.00 | ureq ×2.25 |
| seq | wall_ms | 2111 | 839 | 586 |  |
| conc | cpu_ms | 6688 | 1672 | 2828 | reqwest ×4.00 |
| conc | cpu_ns_op | 334911 | 83728 | 141633 | reqwest ×4.00 |
| conc | cycles_op | 963522 | 238578 | 439260 | reqwest ×4.04 |
| conc | ops_s | 9390 | 71933 | 65861 | reqwest ×7.66 |
| conc | peak_rss_kb | 17248 | 13244 | 27684 | reqwest ×1.30 |
| conc | rss_kb | 16320 | 13148 | 23352 | reqwest ×1.24 |
| conc | threads | 76.00 | 21.00 | 4.00 | ureq ×19.00 |
| conc | wall_ms | 2126 | 278 | 303 |  |
| big | cpu_ms | 46.88 | 46.88 | 31.25 | ureq ×1.50 |
| big | cpu_ns_op | 4687500 | 4687500 | 3125000 | ureq ×1.50 |
| big | cycles_op | 18843830 | 13376054 | 10480026 | ureq ×1.80 |
| big | mb_s | 1013 | 1801 | 1925 | ureq ×1.90 |
| big | ops_s | 96.53 | 172 | 183 | ureq ×1.90 |
| big | peak_rss_kb | 9380 | 8216 | 6020 | ureq ×1.56 |
| big | rss_kb | 9380 | 7808 | 6020 | ureq ×1.56 |
| big | threads | 9.00 | 21.00 | 4.00 | ureq ×2.25 |
| big | wall_ms | 104 | 58.24 | 54.51 |  |
| sse | cpu_ms | 31.25 | 0.00 | 0.00 | reqwest ×inf |
| sse | cpu_ns_op | 312 | 0.00 | 0.00 | reqwest ×inf |
| sse | cycles_op | 1211 | 208 | 122 | ureq ×9.92 |
| sse | ops_s | 1700515 | 16618749 | 21707984 | ureq ×12.77 |
| sse | peak_rss_kb | 10220 | 7872 | 6016 | ureq ×1.70 |
| sse | rss_kb | 9748 | 7396 | 6012 | ureq ×1.62 |
| sse | threads | 8.00 | 21.00 | 4.00 | ureq ×2.00 |
| sse | wall_ms | 58.81 | 6.02 | 4.61 |  |

## startup & size

| binary | startup_ms (noop, median of 20) | size_kb |
|---|---:|---:|
| bench-std | 5.59 | 110 |
| bench-rt | 5.77 | 216 |
| bench-tokio | 8.04 | 403 |
| bench-tokio (ct) | 7.28 | 403 |
| bench-net | 7.94 | 286 |
| bench-reqwest | 10.99 | 3286 |
| bench-ureq | 9.13 | 1661 |

