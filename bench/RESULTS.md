# bench results

- date (UTC): 2026-11-18
- commit: 42b9569-dirty
- os/arch: windows/x86_64
- cpu: Intel64 Family 6 Model 186 Stepping 2, GenuineIntel (16 logical)
- runs: 5 (median), scale 1

## rt

| scenario | metric | rt | tokio-mt | tokio-ct | winner |
|---|---|---:|---:|---:|---|
| spawn | cpu_ms | 31.25 | 125 | 46.88 | **ours ×1.50** |
| spawn | cpu_ns_op | 156 | 625 | 234 | **ours ×1.50** |
| spawn | cycles_op | 617 | 1977 | 652 | **ours ×1.06** |
| spawn | ops_s | 5008402 | 2902749 | 4436193 | **ours ×1.13** |
| spawn | p50_join_ns | 200 | 300 | 200 | tie |
| spawn | p99_join_ns | 200 | 600 | 300 | **ours ×1.50** |
| spawn | peak_rss_kb | 5736 | 6392 | 5972 | **ours ×1.04** |
| spawn | rss_kb | 5736 | 6392 | 5972 | **ours ×1.04** |
| spawn | threads | 6.00 | 20.00 | 4.00 | tokio-ct ×1.50 |
| spawn | wall_ms | 39.93 | 68.90 | 45.08 |  |
| fanout | cpu_ms | 562 | 672 | 250 | tokio-ct ×2.25 |
| fanout | cpu_ns_op | 562 | 672 | 250 | tokio-ct ×2.25 |
| fanout | cycles_op | 1697 | 2129 | 719 | tokio-ct ×2.36 |
| fanout | ops_s | 4367327 | 3414041 | 3996849 | **ours ×1.09** |
| fanout | peak_rss_kb | 106492 | 278956 | 286416 | **ours ×2.62** |
| fanout | rss_kb | 4836 | 5564 | 13556 | **ours ×1.15** |
| fanout | threads | 12.00 | 19.00 | 4.00 | tokio-ct ×3.00 |
| fanout | wall_ms | 229 | 293 | 250 |  |
| pingpong | cpu_ms | 297 | 781 | 266 | tokio-ct ×1.12 |
| pingpong | cpu_ns_op | 297 | 781 | 266 | tokio-ct ×1.12 |
| pingpong | cycles_op | 904 | 2258 | 784 | tokio-ct ×1.15 |
| pingpong | ops_s | 3447875 | 2535303 | 3680134 | tokio-ct ×1.07 |
| pingpong | p50_rtt_ns | 200 | 300 | 200 | tie |
| pingpong | p99_rtt_ns | 300 | 800 | 400 | **ours ×1.33** |
| pingpong | peak_rss_kb | 12632 | 13288 | 12816 | tie |
| pingpong | rss_kb | 12632 | 13288 | 12072 | tokio-ct ×1.05 |
| pingpong | threads | 7.00 | 20.00 | 4.00 | tokio-ct ×1.75 |
| pingpong | wall_ms | 290 | 394 | 272 |  |
| timers | cpu_ms | 625 | 938 | 93.75 | tokio-ct ×6.67 |
| timers | cpu_ns_op | 6250 | 9375 | 938 | tokio-ct ×6.67 |
| timers | cycles_op | 21014 | 29615 | 2749 | tokio-ct ×7.64 |
| timers | ops_s | 959645 | 1150703 | 1050599 | tokio-mt ×1.20 |
| timers | p50_late_us | 741 | 13189 | 30963 | **ours ×17.80** |
| timers | p99_late_us | 3113 | 23743 | 34295 | **ours ×7.63** |
| timers | peak_rss_kb | 27564 | 57484 | 58676 | **ours ×2.09** |
| timers | rss_kb | 7036 | 6528 | 7076 | tokio-mt ×1.08 |
| timers | threads | 21.00 | 20.00 | 4.00 | tokio-ct ×5.25 |
| timers | wall_ms | 104 | 86.90 | 95.18 |  |
| blocking | cpu_ms | 0.00 | 422 | 531 | **ours ×inf** |
| blocking | cpu_ns_op | 0.00 | 42188 | 53125 | **ours ×inf** |
| blocking | cycles_op | 8635 | 131543 | 142111 | **ours ×15.23** |
| blocking | ops_s | 1244710 | 173655 | 173626 | **ours ×7.17** |
| blocking | peak_rss_kb | 5320 | 10412 | 9748 | **ours ×1.83** |
| blocking | rss_kb | 4484 | 6248 | 6196 | **ours ×1.38** |
| blocking | threads | 14.00 | 100 | 78.00 | **ours ×5.57** |
| blocking | wall_ms | 8.03 | 57.59 | 57.60 |  |
| cpu | cores | 16.00 | 16.00 | – |  |
| cpu | cpu_ms | 750 | 672 | – | tokio-mt ×1.12 |
| cpu | cpu_ns_op | 11718750 | 10498047 | – | tokio-mt ×1.12 |
| cpu | cycles_op | 31964014 | 32060239 | – | tie |
| cpu | ops_s | 1171 | 1157 | – | tie |
| cpu | peak_rss_kb | 4312 | 4692 | – | **ours ×1.09** |
| cpu | rss_kb | 4312 | 4692 | – | **ours ×1.09** |
| cpu | speedup | 11.92 | 12.42 | – | tokio-mt ×1.04 |
| cpu | threads | 20.00 | 20.00 | – | tie |
| cpu | wall_ms | 54.66 | 55.34 | – |  |
| idle | idle_cpu_ms | 0.00 | 0.00 | 0.00 | tie |
| idle | idle_mcycles | 1.41 | 0.99 | 0.44 | tokio-ct ×3.24 |
| idle | peak_rss_kb | 4044 | 4692 | 4284 | **ours ×1.06** |
| idle | rss_create_kb | 8.00 | 456 | 52.00 | **ours ×6.50** |
| idle | rss_kb | 4044 | 4688 | 4272 | **ours ×1.06** |
| idle | threads | 6.00 | 19.00 | 3.00 | tokio-ct ×2.00 |

## net

| scenario | metric | net | reqwest | reqwest-native | ureq | winhttp-raw | winner |
|---|---|---:|---:|---:|---:|---:|---|
| cold | main_ms | 10.23 | 2.15 | 2.05 | 1.49 | 10.09 | ureq ×6.89 |
| cold | process_ms | 17.87 | 11.39 | 10.04 | 8.88 | 17.68 | ureq ×2.01 |
| seq | cpu_ms | 828 | 594 | 609 | 250 | 750 | ureq ×3.31 |
| seq | cpu_ns_op | 82812 | 59375 | 60938 | 25000 | 75000 | ureq ×3.31 |
| seq | cycles_op | 255464 | 172316 | 175971 | 72137 | 231273 | ureq ×3.54 |
| seq | ops_s | 11523 | 18514 | 18593 | 26038 | 10870 | ureq ×2.26 |
| seq | p50_lat_us | 83.00 | 52.00 | 52.00 | 37.00 | 87.00 | ureq ×2.24 |
| seq | p99_lat_us | 174 | 90.00 | 96.00 | 64.00 | 156 | ureq ×2.72 |
| seq | peak_rss_kb | 9436 | 7208 | 6632 | 6124 | 8932 | ureq ×1.54 |
| seq | rss_kb | 9436 | 7208 | 6632 | 6120 | 8932 | ureq ×1.54 |
| seq | threads | 8.00 | 21.00 | 21.00 | 4.00 | 9.00 | ureq ×2.00 |
| seq | wall_ms | 868 | 540 | 538 | 384 | 920 |  |
| conc | cpu_ms | 4469 | 1875 | 1734 | 3000 | 4516 | reqwest-native ×2.58 |
| conc | cpu_ns_op | 223796 | 93900 | 86858 | 150240 | 226143 | reqwest-native ×2.58 |
| conc | cycles_op | 655253 | 270826 | 262289 | 455047 | 651088 | reqwest-native ×2.50 |
| conc | ops_s | 51264 | 63985 | 69027 | 64631 | 51200 | reqwest-native ×1.35 |
| conc | peak_rss_kb | 19108 | 13296 | 12648 | 27596 | 18840 | reqwest-native ×1.51 |
| conc | rss_kb | 17680 | 13104 | 12620 | 23272 | 15420 | reqwest-native ×1.40 |
| conc | threads | 34.00 | 21.00 | 21.00 | 4.00 | 25.00 | ureq ×8.50 |
| conc | wall_ms | 390 | 312 | 289 | 309 | 390 |  |
| big | cpu_ms | 62.50 | 78.12 | 62.50 | 31.25 | 62.50 | ureq ×2.00 |
| big | cpu_ns_op | 6250000 | 7812500 | 6250000 | 3125000 | 6250000 | ureq ×2.00 |
| big | cycles_op | 16474562 | 14628955 | 15381945 | 11665202 | 22817477 | ureq ×1.41 |
| big | mb_s | 1202 | 1666 | 1401 | 1277 | 679 | reqwest ×1.39 |
| big | ops_s | 115 | 159 | 134 | 122 | 64.76 | reqwest ×1.39 |
| big | peak_rss_kb | 9980 | 8204 | 7592 | 6016 | 8500 | ureq ×1.66 |
| big | rss_kb | 9868 | 7812 | 7204 | 6016 | 8500 | ureq ×1.64 |
| big | threads | 9.00 | 21.00 | 21.00 | 4.00 | 8.00 | ureq ×2.25 |
| big | wall_ms | 87.28 | 62.97 | 74.89 | 82.12 | 154 |  |
| sse | cpu_ms | 15.62 | 15.62 | 15.62 | 0.00 | 0.00 | ureq ×inf |
| sse | cpu_ns_op | 156 | 156 | 156 | 0.00 | 0.00 | ureq ×inf |
| sse | cycles_op | 366 | 210 | 193 | 153 | 211 | ureq ×2.38 |
| sse | ops_s | 8066988 | 16076912 | 17570987 | 17518350 | 13038660 | reqwest-native ×2.18 |
| sse | peak_rss_kb | 10268 | 7904 | 7264 | 6016 | 8444 | ureq ×1.71 |
| sse | rss_kb | 9288 | 7904 | 6808 | 6016 | 8444 | ureq ×1.54 |
| sse | threads | 8.00 | 21.00 | 21.00 | 4.00 | 8.00 | ureq ×2.00 |
| sse | wall_ms | 12.40 | 6.22 | 5.69 | 5.71 | 7.67 |  |
| ws | cpu_ms | 875 | – | – | – | – |  |
| ws | cpu_ns_op | 43750 | – | – | – | – |  |
| ws | cycles_op | 128607 | – | – | – | – |  |
| ws | ops_s | 12951 | – | – | – | – |  |
| ws | p50_rtt_us | 50.00 | – | – | – | – |  |
| ws | p99_rtt_us | 174 | – | – | – | – |  |
| ws | peak_rss_kb | 9160 | – | – | – | – |  |
| ws | rss_kb | 9160 | – | – | – | – |  |
| ws | threads | 9.00 | – | – | – | – |  |
| ws | wall_ms | 1544 | – | – | – | – |  |
| tls_cold | main_ms | 35.95 | 37.29 | 24.83 | 2.80 | 36.23 | ureq ×12.82 |
| tls_cold | process_ms | 51.66 | 56.95 | 42.75 | 12.12 | 49.40 | ureq ×4.26 |
| tls_seq | cpu_ms | 1250 | 859 | 828 | 328 | 1078 | ureq ×3.81 |
| tls_seq | cpu_ns_op | 125000 | 85938 | 82812 | 32812 | 107812 | ureq ×3.81 |
| tls_seq | cycles_op | 403121 | 261310 | 256345 | 103732 | 322191 | ureq ×3.89 |
| tls_seq | ops_s | 5577 | 11185 | 12039 | 18220 | 6530 | ureq ×3.27 |
| tls_seq | p50_lat_us | 127 | 76.00 | 74.00 | 50.00 | 117 | ureq ×2.54 |
| tls_seq | p99_lat_us | 407 | 197 | 185 | 122 | 285 | ureq ×3.34 |
| tls_seq | peak_rss_kb | 13380 | 8004 | 10984 | 6912 | 13068 | ureq ×1.94 |
| tls_seq | rss_kb | 13380 | 8000 | 10984 | 6912 | 13068 | ureq ×1.94 |
| tls_seq | threads | 9.00 | 21.00 | 22.00 | 4.00 | 10.00 | ureq ×2.25 |
| tls_seq | wall_ms | 1793 | 894 | 831 | 549 | 1531 |  |
| tls_conc | cpu_ms | 5219 | 2078 | 2562 | 3156 | 4906 | reqwest ×2.51 |
| tls_conc | cpu_ns_op | 261356 | 104073 | 128330 | 158065 | 245706 | reqwest ×2.51 |
| tls_conc | cycles_op | 748879 | 285783 | 345889 | 458405 | 756724 | reqwest ×2.62 |
| tls_conc | ops_s | 43374 | 59484 | 51164 | 61225 | 41338 | ureq ×1.41 |
| tls_conc | peak_rss_kb | 29180 | 16504 | 24376 | 45300 | 29856 | reqwest ×1.77 |
| tls_conc | rss_kb | 27744 | 16504 | 24376 | 40976 | 25376 | reqwest ×1.68 |
| tls_conc | threads | 75.00 | 21.00 | 22.00 | 4.00 | 77.00 | ureq ×18.75 |
| tls_conc | wall_ms | 460 | 336 | 390 | 326 | 483 |  |
| tls_big | cpu_ms | 250 | 203 | 531 | 78.12 | 328 | ureq ×3.20 |
| tls_big | cpu_ns_op | 25000000 | 20312500 | 53125000 | 7812500 | 32812500 | ureq ×3.20 |
| tls_big | cycles_op | 71962956 | 62634664 | 147206504 | 26393864 | 89033926 | ureq ×2.73 |
| tls_big | mb_s | 234 | 377 | 191 | 543 | 163 | ureq ×2.32 |
| tls_big | ops_s | 22.30 | 35.92 | 18.19 | 51.75 | 15.50 | ureq ×2.32 |
| tls_big | peak_rss_kb | 13660 | 9888 | 10856 | 6972 | 12512 | ureq ×1.96 |
| tls_big | rss_kb | 12652 | 9500 | 10856 | 6972 | 12512 | ureq ×1.81 |
| tls_big | threads | 9.00 | 21.00 | 22.00 | 4.00 | 10.00 | ureq ×2.25 |
| tls_big | wall_ms | 448 | 278 | 550 | 193 | 645 |  |
| tls_handshake | cpu_ms | 2531 | 1625 | 3203 | 1297 | 2516 | ureq ×1.95 |
| tls_handshake | cpu_ns_op | 2531250 | 1625000 | 3203125 | 1296875 | 2515625 | ureq ×1.95 |
| tls_handshake | cycles_op | 7141316 | 5383053 | 9131125 | 3846563 | 6761711 | ureq ×1.86 |
| tls_handshake | ops_s | 135 | 374 | 123 | 446 | 164 | ureq ×3.30 |
| tls_handshake | p50_lat_us | 6902 | 2426 | 7415 | 2178 | 5882 | ureq ×3.17 |
| tls_handshake | p99_lat_us | 25216 | 13461 | 25393 | 3229 | 9830 | ureq ×7.81 |
| tls_handshake | peak_rss_kb | 13552 | 7984 | 11404 | 6944 | 13284 | ureq ×1.95 |
| tls_handshake | rss_kb | 13552 | 7984 | 11404 | 6940 | 13284 | ureq ×1.95 |
| tls_handshake | threads | 10.00 | 21.00 | 22.00 | 4.00 | 10.00 | ureq ×2.50 |
| tls_handshake | wall_ms | 7393 | 2675 | 8123 | 2243 | 6113 |  |
| tls_sse | cpu_ms | 15.62 | 15.62 | 15.62 | 0.00 | 15.62 | ureq ×inf |
| tls_sse | cpu_ns_op | 156 | 156 | 156 | 0.00 | 156 | ureq ×inf |
| tls_sse | cycles_op | 610 | 437 | 610 | 237 | 436 | ureq ×2.58 |
| tls_sse | ops_s | 2780883 | 7684505 | 7111111 | 4120602 | 6468473 | reqwest ×2.76 |
| tls_sse | peak_rss_kb | 14096 | 8604 | 10832 | 6972 | 12408 | ureq ×2.02 |
| tls_sse | rss_kb | 12584 | 7924 | 10832 | 6972 | 12408 | ureq ×1.80 |
| tls_sse | threads | 9.00 | 21.00 | 22.00 | 4.00 | 9.00 | ureq ×2.25 |
| tls_sse | wall_ms | 35.96 | 13.01 | 14.06 | 24.27 | 15.46 |  |
| tls_ws | cpu_ms | 2094 | – | – | – | – |  |
| tls_ws | cpu_ns_op | 104688 | – | – | – | – |  |
| tls_ws | cycles_op | 303815 | – | – | – | – |  |
| tls_ws | ops_s | 7041 | – | – | – | – |  |
| tls_ws | p50_rtt_us | 132 | – | – | – | – |  |
| tls_ws | p99_rtt_us | 244 | – | – | – | – |  |
| tls_ws | peak_rss_kb | 12800 | – | – | – | – |  |
| tls_ws | rss_kb | 12800 | – | – | – | – |  |
| tls_ws | threads | 10.00 | – | – | – | – |  |
| tls_ws | wall_ms | 2841 | – | – | – | – |  |

## startup & size

| binary | startup_ms (noop, median of 20) | size_kb |
|---|---:|---:|
| bench-std | 8.81 | 110 |
| bench-rt | 10.78 | 249 |
| bench-tokio | 12.89 | 404 |
| bench-tokio (ct) | 11.47 | 404 |
| bench-net | 11.80 | 436 |
| bench-reqwest | 16.21 | 3297 |
| bench-reqwest-native | 15.68 | 1071 |
| bench-ureq | 14.18 | 1668 |
| bench-winhttp | 17.12 | 213 |

Legend: medians over runs, each run a fresh process. `ops_s`/`mb_s`/`speedup` higher is
better, everything else lower. **winner** compares ours (first column) against the best
other column: `ours ×k` = ours better by k, `<name> ×k` = that system better by k.
`cpu_ns_op` = process CPU (all threads, user+kernel) per op; `p50/p99_*` are per-op
latencies (`rtt_ns` = two wakes, `join_ns` = spawn→complete→join, `late_us` = timer
lateness past its deadline). ureq gets 64 idle connections per host to match the 64 clients.

net stacks: `net` = hybrid (OS HTTP — WinHTTP async — on rt); `reqwest` = fully Rust (hyper
+ rustls, tokio); `reqwest-native` = partly Rust (hyper over native-tls, i.e. SChannel on
Windows, tokio); `ureq` = fully Rust, blocking (rustls); `winhttp-raw` = fully OS
(synchronous WinHTTP, no runtime; `conc` = 64 threads). `tls_*` rows hit a local rustls
server with a self-signed cert and every client skips verification, so certificate-chain
validation cost is excluded. `cold` = a fresh process doing one GET: `main_ms` from `main`
to body done (runtime + client + session + connect [+ handshake]), `process_ms` from spawn
to exit (adds image / DLL loading and teardown). `tls_handshake` = a new connection per GET
(`Connection: close`); session resumption is allowed where the client does it. SSE: every
baseline parses fields (data/event/id, multi-line join) with the shared `bench::SseParser`,
and a warm-up GET precedes the measured stream for every system (cold cost has its own rows).
