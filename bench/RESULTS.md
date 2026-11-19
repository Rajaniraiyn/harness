# Runtime, HTTP and WebSocket benchmark results

- date (UTC): 2026-11-18
- commit: 77035b3-dirty
- os/arch: windows/x86_64
- cpu: Intel64 Family 6 Model 186 Stepping 2, GenuineIntel (16 logical)
- runs: 5 (median), scale 1

See [H3_RESULTS.md](H3_RESULTS.md) for protocol comparisons,
[AGENT_RESULTS.md](AGENT_RESULTS.md) for streamed agent turns, and
[SIZE_RESULTS.md](SIZE_RESULTS.md) for the fixed size-reference program.

## rt

| scenario | metric | rt | tokio-mt | tokio-ct | smol | async-executor | async-std | futures-tp | compio | pollster* | win-tp | winner |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| spawn | cpu_ms | 219 | 594 | 219 | 797 | 859 | 938 | 2281 | 1094 | 93.75 | 1078 |  |
| spawn | cpu_ns_op | 1094 | 2969 | 1094 | 3984 | 4297 | 4688 | 11406 | 5469 | 469 | 5391 | tie |
| spawn | cycles_op | 3101 | 8731 | 3374 | 12194 | 12769 | 13315 | 34918 | 15928 | 1318 | 16282 | **ours ×1.09** |
| spawn | ops_s | 987657 | 589139 | 821429 | 374203 | 355573 | 343668 | 155225 | 173005 | 2121244 | 213230 | **ours ×1.20** |
| spawn | p50_join_ns | 800 | 1000 | 1000 | 1500 | 1500 | 1700 | 2300 | 5200 | 300 | 3200 | **ours ×1.25** |
| spawn | p99_join_ns | 1100 | 4600 | 1700 | 17100 | 18100 | 18400 | 78000 | 13500 | 400 | 22200 | **ours ×1.55** |
| spawn | peak_rss_kb | 5748 | 6384 | 5964 | 6444 | 6404 | 6800 | 6116 | 5792 | 5664 | 5952 | tie |
| spawn | rss_kb | 5744 | 6380 | 5960 | 6444 | 6400 | 6796 | 6116 | 5792 | 5664 | 5952 | tie |
| spawn | threads | 6.00 | 20.00 | 3.00 | 20.00 | 20.00 | 20.00 | 19.00 | 4.00 | 4.00 | 8.00 | tokio-ct ×2.00 |
| spawn | wall_ms | 202 | 339 | 243 | 534 | 562 | 582 | 1288 | 1156 | 94.28 | 938 |  |
| fanout | cpu_ms | 1469 | 1922 | 1141 | 4422 | 4047 | 4812 | 5891 | 547 | 203 | 2938 |  |
| fanout | cpu_ns_op | 1469 | 1922 | 1141 | 4422 | 4047 | 4812 | 5891 | 547 | 203 | 2938 | compio ×2.69 |
| fanout | cycles_op | 4030 | 6009 | 3205 | 12498 | 11690 | 13829 | 17355 | 1725 | 559 | 8797 | compio ×2.34 |
| fanout | ops_s | 1078459 | 779223 | 858483 | 604568 | 549671 | 467312 | 375599 | 1580806 | 4737989 | 714349 | compio ×1.47 |
| fanout | peak_rss_kb | 106376 | 278972 | 286440 | 107360 | 108056 | 154384 | 162072 | 129772 | 51100 | 75536 | win-tp ×1.41 |
| fanout | rss_kb | 4820 | 5576 | 13344 | 5608 | 5780 | 5820 | 5028 | 43808 | 4168 | 4928 | tie |
| fanout | threads | 12.00 | 20.00 | 4.00 | 21.00 | 19.00 | 20.00 | 19.00 | 3.00 | 4.00 | 15.00 | compio ×4.00 |
| fanout | wall_ms | 927 | 1283 | 1165 | 1654 | 1819 | 2140 | 2662 | 633 | 211 | 1400 |  |
| pingpong | cpu_ms | 906 | 2016 | 859 | 2438 | 2906 | 3156 | 6859 | 1000 | – | 4281 |  |
| pingpong | cpu_ns_op | 906 | 2016 | 859 | 2438 | 2906 | 3156 | 6859 | 1000 | – | 4281 | tokio-ct ×1.05 |
| pingpong | cycles_op | 2753 | 5969 | 2583 | 7689 | 8606 | 9176 | 19880 | 2990 | – | 12428 | tokio-ct ×1.07 |
| pingpong | ops_s | 1071061 | 781024 | 932332 | 507301 | 488949 | 457504 | 275726 | 927970 | – | 249442 | **ours ×1.15** |
| pingpong | p50_rtt_ns | 700 | 800 | 800 | 1200 | 1200 | 1300 | 1300 | 900 | – | 3100 | **ours ×1.14** |
| pingpong | p99_rtt_ns | 900 | 3700 | 1500 | 14800 | 14600 | 16000 | 53500 | 1000 | – | 21300 | **ours ×1.11** |
| pingpong | peak_rss_kb | 12628 | 13252 | 12824 | 13436 | 13288 | 13812 | 12968 | 12776 | – | 12852 | tie |
| pingpong | rss_kb | 12620 | 13252 | 12820 | 13436 | 13288 | 13808 | 12968 | 12776 | – | 12852 | tie |
| pingpong | threads | 6.00 | 19.00 | 3.00 | 20.00 | 20.00 | 20.00 | 19.00 | 3.00 | – | 7.00 | tokio-ct ×2.00 |
| pingpong | wall_ms | 934 | 1280 | 1073 | 1971 | 2045 | 2186 | 3627 | 1078 | – | 4009 |  |
| timers | cpu_ms | 344 | 484 | 266 | 562 | 578 | 750 | 844 | 250 | – | 891 |  |
| timers | cpu_ns_op | 3438 | 4844 | 2656 | 5625 | 5781 | 7500 | 8438 | 2500 | – | 8906 | compio ×1.38 |
| timers | cycles_op | 10026 | 13342 | 8116 | 17668 | 17744 | 20193 | 25250 | 7060 | – | 25416 | compio ×1.42 |
| timers | ops_s | 727171 | 487879 | 343829 | 424572 | 454073 | 341189 | 270613 | 392303 | – | 256412 | **ours ×1.49** |
| timers | p50_late_us | 4056 | 8269 | 106711 | 15973 | 18930 | 13370 | 21032 | 107560 | – | 6639 | **ours ×1.64** |
| timers | p99_late_us | 10904 | 16639 | 123311 | 35150 | 44488 | 46553 | 31695 | 149411 | – | 18000 | **ours ×1.53** |
| timers | peak_rss_kb | 28272 | 57432 | 58660 | 28272 | 28608 | 36656 | 28280 | 28552 | – | 25436 | win-tp ×1.11 |
| timers | rss_kb | 7084 | 6476 | 7056 | 7352 | 7596 | 7644 | 7440 | 9828 | – | 6744 | tokio-mt ×1.09 |
| timers | threads | 14.00 | 19.00 | 3.00 | 20.00 | 20.00 | 20.00 | 20.00 | 3.00 | – | 18.00 | tokio-ct ×4.67 |
| timers | wall_ms | 138 | 205 | 291 | 236 | 220 | 293 | 370 | 255 | – | 390 |  |
| blocking | cpu_ms | 0.00 | 250 | 266 | 31.25 | 78.12 | 156 | 141 | 93.75 | – | 15.62 |  |
| blocking | cpu_ns_op | 0.00 | 25000 | 26562 | 3125 | 7812 | 15625 | 14062 | 9375 | – | 1562 | **ours ×inf** |
| blocking | cycles_op | 4476 | 76506 | 84723 | 17367 | 22862 | 35480 | 37652 | 34813 | – | 6064 | **ours ×1.35** |
| blocking | ops_s | 1170686 | 73508 | 53126 | 242790 | 154149 | 144297 | 115735 | 91361 | – | 800692 | **ours ×1.46** |
| blocking | peak_rss_kb | 5252 | 16936 | 15024 | 7400 | 6524 | 8028 | 7416 | 8280 | – | 5364 | tie |
| blocking | rss_kb | 4444 | 13152 | 11636 | 7192 | 6228 | 6840 | 5992 | 6292 | – | 4520 | tie |
| blocking | threads | 8.00 | 455 | 366 | 123 | 81.00 | 78.00 | 77.00 | 36.00 | – | 8.00 | tie |
| blocking | wall_ms | 8.54 | 136 | 188 | 41.19 | 64.87 | 69.30 | 86.40 | 109 | – | 12.49 |  |
| cpu | cores | 16.00 | 16.00 | – | 16.00 | 16.00 | 16.00 | 16.00 | – | – | 16.00 |  |
| cpu | cpu_ms | 922 | 953 | – | 953 | 922 | 1016 | 1031 | – | – | 984 |  |
| cpu | cpu_ns_op | 14404297 | 14892578 | – | 14892578 | 14404297 | 15869141 | 16113281 | – | – | 15380859 | tie |
| cpu | cycles_op | 41278325 | 44281512 | – | 45780666 | 43349279 | 46173192 | 46170707 | – | – | 45374576 | **ours ×1.05** |
| cpu | ops_s | 210 | 221 | – | 221 | 217 | 214 | 214 | – | – | 222 | win-tp ×1.05 |
| cpu | peak_rss_kb | 4304 | 4648 | – | 4824 | 4644 | 5216 | 4348 | – | – | 4484 | tie |
| cpu | rss_kb | 4300 | 4648 | – | 4820 | 4644 | 5216 | 4348 | – | – | 4484 | tie |
| cpu | speedup | 3.50 | 3.21 | – | 3.54 | 3.74 | 3.38 | 2.86 | – | – | 3.25 | async-executor ×1.07 |
| cpu | threads | 19.00 | 19.00 | – | 20.00 | 19.00 | 20.00 | 19.00 | – | – | 19.00 | tie |
| cpu | wall_ms | 304 | 289 | – | 290 | 295 | 299 | 299 | – | – | 289 |  |
| idle | idle_cpu_ms | 0.00 | 0.00 | 0.00 | 15.62 | 0.00 | 0.00 | 0.00 | 0.00 | – | 0.00 | tie |
| idle | idle_mcycles | 0.98 | 1.66 | 1.20 | 3.02 | 3.67 | 3.09 | 2.45 | 1.14 | – | 2.41 | **ours ×1.16** |
| idle | peak_rss_kb | 4032 | 4676 | 4288 | 4868 | 4856 | 5252 | 4392 | 4284 | – | 4336 | **ours ×1.06** |
| idle | rss_create_kb | 8.00 | 448 | 48.00 | 224 | 376 | 8.00 | 184 | 32.00 | – | 8.00 | tie |
| idle | rss_kb | 4032 | 4660 | 4272 | 4868 | 4856 | 5252 | 4392 | 4280 | – | 4336 | **ours ×1.06** |
| idle | threads | 5.00 | 19.00 | 3.00 | 22.00 | 22.00 | 21.00 | 21.00 | 5.00 | – | 5.00 | tokio-ct ×1.67 |

## net

| scenario | metric | net | reqwest | reqwest-native | hyper | cyper | ureq | isahc | attohttpc | minreq | nyquest | nyquest-winhttp | winhttp-raw | sspi* | sspi-fresh* | curl-cli* | curl-norevoke* | bun* | winner |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| cold | cpu_ms | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 15.62 | 15.62 | – |  |
| cold | cpu_ns_op | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 15625000 | 15625000 | – |  |
| cold | main_ms | 28.20 | 7.66 | 7.54 | 7.14 | 5.60 | 5.11 | 4.68 | 4.91 | 4.51 | 70.51 | 29.08 | 28.31 | – | – | 53.03 | 54.09 | 31.68 | minreq ×6.25 |
| cold | ops_s | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 19.13 | 19.21 | – |  |
| cold | p50_connect_us | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 1511 | 1509 | – |  |
| cold | p50_lat_us | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 1929 | 1924 | – |  |
| cold | p99_connect_us | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 1511 | 1509 | – |  |
| cold | p99_lat_us | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 1929 | 1924 | – |  |
| cold | peak_rss_kb | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 6860 | 6852 | – |  |
| cold | process_ms | 49.02 | 29.80 | 30.24 | 28.90 | 26.46 | 26.27 | 32.34 | 28.93 | 20.76 | 92.20 | 46.11 | 47.42 | – | – | 69.12 | 68.52 | 60.03 | minreq ×2.36 |
| cold | wall_ms | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 52.67 | 53.75 | – |  |
| seq | cpu_ms | 5625 | 4000 | 3844 | 2953 | 1875 | 1656 | 4172 | 141 | 156 | 17812 | 5125 | 4328 | – | – | 4234 | 4078 | 3515 |  |
| seq | cpu_ns_op | 562500 | 400000 | 384375 | 295312 | 187500 | 165625 | 417188 | 703125 | 781250 | 1781250 | 512500 | 432812 | – | – | 423438 | 407812 | 351500 | ureq ×3.40 |
| seq | cycles_op | 1625223 | 1128717 | 1098612 | 918061 | 545266 | 467897 | 1162489 | 2726420 | 2473600 | 5186125 | 1567192 | 1317482 | – | – | – | – | – | ureq ×3.47 |
| seq | ops_s | 1581 | 2154 | 2365 | 2707 | 3572 | 4066 | 2122 | 715 | 689 | 511 | 1478 | 1763 | – | – | 1951 | 1998 | 2280 | ureq ×2.57 |
| seq | p50_connect_us | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 2099 | 2171 | – |  |
| seq | p50_lat_us | 595 | 356 | 359 | 294 | 265 | 242 | 454 | 1394 | 1436 | 1860 | 629 | 538 | – | – | 292 | 283 | 403 | ureq ×2.46 |
| seq | p99_connect_us | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 2099 | 2171 | – |  |
| seq | p99_lat_us | 1516 | 1512 | 1247 | 768 | 513 | 417 | 863 | 2282 | 2527 | 4490 | 1593 | 1320 | – | – | 547 | 516 | 1012 | ureq ×3.64 |
| seq | peak_rss_kb | 9384 | 7256 | 6632 | 6204 | 6044 | 6088 | 6916 | 5436 | 4648 | 17532 | 9012 | 8968 | – | – | 6948 | 6952 | 34804 | minreq ×2.02 |
| seq | rss_kb | 9384 | 7256 | 6632 | 6204 | 6040 | 6088 | 6916 | 5436 | 4648 | 17532 | 9012 | 8968 | – | – | – | – | 31012 | minreq ×2.02 |
| seq | threads | 9.00 | 21.00 | 21.00 | 21.00 | 4.00 | 4.00 | 6.00 | 5.00 | 4.00 | 10.00 | 10.00 | 10.00 | – | – | – | – | – | cyper ×2.25 |
| seq | wall_ms | 6326 | 4642 | 4228 | 3694 | 2800 | 2459 | 4713 | 280 | 290 | 19584 | 6766 | 5672 | – | – | 5126 | 5004 | 4386 |  |
| conc | cpu_ms | 9188 | 3547 | 3578 | 2734 | 2281 | 3703 | 5688 | 172 | 203 | 35234 | 9688 | 9250 | – | – | 3516 | 3547 | 2734 |  |
| conc | cpu_ns_op | 460111 | 177628 | 179193 | 136938 | 114245 | 185453 | 284831 | 895182 | 1057943 | 1764542 | 485151 | 463241 | – | – | 175781 | 177344 | 136919 | cyper ×4.03 |
| conc | cycles_op | 1355591 | 515406 | 516559 | 394496 | 338952 | 517207 | 810852 | 3057245 | 2915749 | 5146821 | 1400611 | 1333139 | – | – | – | – | – | cyper ×4.00 |
| conc | ops_s | 5248 | 10532 | 12342 | 15687 | 7541 | 12557 | 4354 | 1682 | 1595 | 1606 | 5787 | 5589 | – | – | 5063 | 5066 | 9071 | hyper ×2.99 |
| conc | p50_connect_us | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 54863 | 31906 | – |  |
| conc | p50_lat_us | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 5296 | 5359 | – |  |
| conc | p99_connect_us | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 68927 | 51084 | – |  |
| conc | p99_lat_us | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 14048 | 12647 | – |  |
| conc | peak_rss_kb | 16612 | 12424 | 11800 | 11056 | 10068 | 27928 | 11560 | 8912 | 7752 | 27308 | 17416 | 16604 | – | – | 7000 | 7020 | 42656 | minreq ×2.14 |
| conc | rss_kb | 15268 | 12200 | 11388 | 10948 | 9772 | 22212 | 8436 | 6340 | 5540 | 22704 | 12564 | 12412 | – | – | – | – | 36420 | minreq ×2.76 |
| conc | threads | 30.00 | 20.00 | 21.00 | 21.00 | 4.00 | 4.00 | 6.00 | 5.00 | 4.00 | 25.00 | 21.00 | 22.00 | – | – | – | – | – | cyper ×7.50 |
| conc | wall_ms | 3805 | 1896 | 1618 | 1273 | 2648 | 1590 | 4586 | 114 | 120 | 12435 | 3450 | 3572 | – | – | 3950 | 3948 | 2201 |  |
| big | cpu_ms | 109 | 78.12 | 93.75 | 109 | 109 | 62.50 | 156 | 46.88 | 93.75 | 1125 | 922 | 141 | – | – | 109 | 62.50 | 125 |  |
| big | cpu_ns_op | 10937500 | 7812500 | 9375000 | 10937500 | 10937500 | 6250000 | 15625000 | 4687500 | 9375000 | 112500000 | 92187500 | 14062500 | – | – | 10937500 | 6250000 | 12500000 | attohttpc ×2.33 |
| big | cycles_op | 21535687 | 21327778 | 21410213 | 19662185 | 23805481 | 21929324 | 33164119 | 17593876 | 19024456 | 345046059 | 261041886 | 31554195 | – | – | – | – | – | attohttpc ×1.22 |
| big | mb_s | 1102 | 944 | 1190 | 1238 | 940 | 683 | 943 | 473 | 558 | 84.15 | 89.59 | 653 | – | – | 665 | 931 | 731 | hyper ×1.12 |
| big | ops_s | 105 | 89.95 | 113 | 118 | 89.59 | 65.12 | 89.85 | 45.13 | 53.24 | 8.03 | 8.54 | 62.22 | – | – | 63.52 | 88.90 | 69.55 | hyper ×1.12 |
| big | peak_rss_kb | 9996 | 8220 | 7600 | 6856 | 5900 | 5996 | 6900 | 5432 | 4644 | 17116 | 8684 | 8504 | – | – | 6868 | 6864 | 46504 | minreq ×2.15 |
| big | rss_kb | 9824 | 8208 | 7600 | 6380 | 5892 | 5996 | 6892 | 5432 | 4644 | 17116 | 8684 | 8504 | – | – | – | – | 45976 | minreq ×2.12 |
| big | threads | 9.00 | 21.00 | 21.00 | 21.00 | 4.00 | 4.00 | 6.00 | 5.00 | 4.00 | 10.00 | 9.00 | 9.00 | – | – | – | – | – | cyper ×2.25 |
| big | wall_ms | 95.34 | 111 | 88.15 | 84.76 | 112 | 154 | 111 | 222 | 188 | 1246 | 1170 | 161 | – | – | 157 | 112 | 144 |  |
| sse | cpu_ms | 31.25 | 15.62 | 15.62 | 15.62 | 15.62 | 15.62 | 15.62 | 15.62 | 15.62 | 78.12 | 46.88 | 31.25 | – | – | – | – | – |  |
| sse | cpu_ns_op | 312 | 156 | 156 | 156 | 156 | 156 | 156 | 156 | 156 | 781 | 469 | 312 | – | – | – | – | – | reqwest ×2.00 |
| sse | cycles_op | 787 | 696 | 685 | 685 | 651 | 542 | 832 | 563 | 573 | 2586 | 1608 | 695 | – | – | – | – | – | ureq ×1.45 |
| sse | ops_s | 3617212 | 4739089 | 4712358 | 4652461 | 4162019 | 4861992 | 4995729 | 4305742 | 4224757 | 1138911 | 1548992 | 3750839 | – | – | – | – | – | isahc ×1.38 |
| sse | peak_rss_kb | 10260 | 7876 | 7304 | 6864 | 5796 | 5988 | 6828 | 5472 | 4648 | 17036 | 8572 | 8444 | – | – | – | – | – | minreq ×2.21 |
| sse | rss_kb | 9484 | 7388 | 7300 | 6828 | 5796 | 5988 | 6744 | 5472 | 4648 | 17036 | 8572 | 8440 | – | – | – | – | – | minreq ×2.04 |
| sse | threads | 8.00 | 21.00 | 21.00 | 21.00 | 4.00 | 4.00 | 6.00 | 5.00 | 4.00 | 10.00 | 9.00 | 9.00 | – | – | – | – | – | cyper ×2.00 |
| sse | wall_ms | 27.65 | 21.10 | 21.22 | 21.49 | 24.03 | 20.57 | 20.02 | 23.22 | 23.67 | 87.80 | 64.56 | 26.66 | – | – | – | – | – |  |
| tls_cold | cpu_ms | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 46.88 | 62.50 | – |  |
| tls_cold | cpu_ns_op | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 46875000 | 62500000 | – |  |
| tls_cold | main_ms | 154 | 131 | 116 | 127 | 110 | 12.16 | 38.43 | 114 | – | 269 | 147 | 143 | 38.24 | 37.59 | 111 | 108 | 57.20 | ureq ×12.68 |
| tls_cold | ops_s | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 9.10 | 9.40 | – |  |
| tls_cold | p50_connect_us | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 2319 | 2162 | – |  |
| tls_cold | p50_lat_us | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 34990 | 35249 | – |  |
| tls_cold | p50_tls_us | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 30887 | 31674 | – |  |
| tls_cold | p99_connect_us | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 2319 | 2162 | – |  |
| tls_cold | p99_lat_us | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 34990 | 35249 | – |  |
| tls_cold | p99_tls_us | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 30887 | 31674 | – |  |
| tls_cold | peak_rss_kb | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 8728 | 8724 | – |  |
| tls_cold | process_ms | 193 | 170 | 154 | 165 | 147 | 46.81 | 79.86 | 159 | – | 316 | 178 | 184 | 69.26 | 65.57 | 141 | 132 | 103 | ureq ×4.13 |
| tls_cold | wall_ms | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 111 | 107 | – |  |
| tls_seq | cpu_ms | 6359 | 3781 | 3750 | 3266 | 2141 | 1688 | 4844 | – | – | 22078 | 5547 | 3844 | 375 | 344 | 1547 | 1422 | 1047 |  |
| tls_seq | cpu_ns_op | 635938 | 378125 | 375000 | 326562 | 214062 | 168750 | 484375 | – | – | 2207812 | 554688 | 384375 | 37500 | 34375 | 154688 | 142188 | 104700 | ureq ×3.77 |
| tls_seq | cycles_op | 1864630 | 1103726 | 1147424 | 945197 | 604305 | 509774 | 1413943 | – | – | 6406989 | 1627588 | 1172498 | 102274 | 95937 | – | – | – | ureq ×3.66 |
| tls_seq | ops_s | 1320 | 2239 | 2165 | 2531 | 3203 | 3480 | 1768 | – | – | 411 | 1334 | 1911 | 17077 | 16661 | 5167 | 6048 | 7666 | ureq ×2.64 |
| tls_seq | p50_connect_us | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 728 | 1088 | – |  |
| tls_seq | p50_lat_us | 719 | 401 | 421 | 346 | 296 | 275 | 552 | – | – | 2449 | 666 | 548 | 51.00 | 52.00 | 108 | 84.00 | 117 | ureq ×2.61 |
| tls_seq | p50_tls_us | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 9632 | 13493 | – |  |
| tls_seq | p99_connect_us | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 728 | 1088 | – |  |
| tls_seq | p99_lat_us | 1853 | 910 | 1041 | 1270 | 588 | 536 | 1005 | – | – | 4702 | 2098 | 1852 | 182 | 144 | 287 | 275 | 353 | ureq ×3.46 |
| tls_seq | p99_tls_us | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 9632 | 13493 | – |  |
| tls_seq | peak_rss_kb | 13188 | 8056 | 10964 | 6968 | 10272 | 6908 | 8676 | – | – | 23168 | 13044 | 12844 | 6444 | 6448 | 8796 | 8804 | 42660 | ureq ×1.91 |
| tls_seq | rss_kb | 13188 | 8056 | 10964 | 6968 | 10272 | 6908 | 8676 | – | – | 23168 | 13044 | 12840 | 6444 | 6448 | – | – | 34068 | ureq ×1.91 |
| tls_seq | threads | 9.00 | 21.00 | 22.00 | 20.00 | 5.00 | 4.00 | 6.00 | – | – | 11.00 | 10.00 | 10.00 | 4.00 | 4.00 | – | – | – | ureq ×2.25 |
| tls_seq | wall_ms | 7578 | 4465 | 4620 | 3951 | 3122 | 2874 | 5657 | – | – | 24306 | 7496 | 5232 | 586 | 600 | 1935 | 1654 | 1304 |  |
| tls_conc | cpu_ms | 4609 | 1859 | 2328 | 1734 | 875 | 2938 | 2266 | 734 | – | 21203 | 4875 | 4672 | – | – | 1156 | 1156 | 843 |  |
| tls_conc | cpu_ns_op | 230838 | 93118 | 116593 | 86858 | 43820 | 147110 | 113463 | 3824870 | – | 1061855 | 244141 | 233968 | – | – | 57812 | 57812 | 42218 | cyper ×5.27 |
| tls_conc | cycles_op | 673198 | 270445 | 336944 | 225994 | 128470 | 436010 | 318816 | 10230786 | – | 3109026 | 716208 | 690115 | – | – | – | – | – | cyper ×5.24 |
| tls_conc | ops_s | 44343 | 58433 | 49052 | 62421 | 18191 | 65374 | 12812 | 1185 | – | 11623 | 44157 | 45475 | – | – | 14631 | 14585 | 30916 | ureq ×1.47 |
| tls_conc | p50_connect_us | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 73404 | 70312 | – |  |
| tls_conc | p50_lat_us | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 1511 | 1492 | – |  |
| tls_conc | p50_tls_us | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 104418 | 104216 | – |  |
| tls_conc | p99_connect_us | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 125259 | 127053 | – |  |
| tls_conc | p99_lat_us | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 3113 | 3062 | – |  |
| tls_conc | p99_tls_us | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 130569 | 130965 | – |  |
| tls_conc | peak_rss_kb | 27584 | 16616 | 24232 | 14304 | 16088 | 47376 | 15892 | 18312 | – | 36252 | 29924 | 29068 | – | – | 11820 | 11796 | 46232 | hyper ×1.93 |
| tls_conc | rss_kb | 26104 | 16348 | 24232 | 14300 | 15164 | 41012 | 13056 | 14108 | – | 31864 | 25264 | 25720 | – | – | – | – | 44780 | isahc ×2.00 |
| tls_conc | threads | 75.00 | 21.00 | 22.00 | 21.00 | 5.00 | 4.00 | 6.00 | 6.00 | – | 29.00 | 75.00 | 75.00 | – | – | – | – | – | ureq ×18.75 |
| tls_conc | wall_ms | 450 | 342 | 407 | 320 | 1098 | 305 | 1559 | 162 | – | 1718 | 452 | 439 | – | – | 1367 | 1371 | 646 |  |
| tls_big | cpu_ms | 125 | 78.12 | 172 | 62.50 | 78.12 | 15.62 | 78.12 | 62.50 | – | 406 | 219 | 93.75 | 31.25 | 15.62 | 46.88 | 31.25 | 93.00 |  |
| tls_big | cpu_ns_op | 12500000 | 7812500 | 17187500 | 6250000 | 7812500 | 1562500 | 7812500 | 6250000 | – | 40625000 | 21875000 | 9375000 | 3125000 | 1562500 | 4687500 | 3125000 | 9300000 | ureq ×8.00 |
| tls_big | cycles_op | 35722390 | 25869062 | 52622965 | 23062560 | 20015670 | 9985019 | 20873448 | 16494871 | – | 109873355 | 68908104 | 30328347 | 7533896 | 7537720 | – | – | – | ureq ×3.58 |
| tls_big | enc_mb_s | – | – | – | – | – | – | – | – | – | – | – | – | 7325 | 7442 | – | – | – |  |
| tls_big | mb_s | 389 | 662 | 657 | 833 | 753 | 2018 | 1119 | 935 | – | 288 | 399 | 608 | 2104 | 2123 | 1183 | 1314 | 362 | ureq ×5.19 |
| tls_big | ops_s | 37.10 | 63.15 | 62.68 | 79.44 | 71.83 | 192 | 107 | 89.15 | – | 27.43 | 38.04 | 57.96 | 201 | 202 | 113 | 125 | 34.44 | ureq ×5.18 |
| tls_big | peak_rss_kb | 13788 | 9392 | 10848 | 8184 | 10344 | 6976 | 8656 | 9896 | – | 22748 | 12524 | 12420 | 6392 | 6384 | 8736 | 8728 | 49304 | ureq ×1.98 |
| tls_big | rss_kb | 12536 | 8332 | 10848 | 7612 | 10344 | 6976 | 8636 | 9832 | – | 22748 | 12524 | 12420 | 6392 | 6384 | – | – | 49112 | ureq ×1.80 |
| tls_big | threads | 9.00 | 21.00 | 22.00 | 21.00 | 5.00 | 4.00 | 6.00 | 6.00 | – | 11.00 | 10.00 | 9.00 | 4.00 | 4.00 | – | – | – | ureq ×2.25 |
| tls_big | wall_ms | 270 | 158 | 160 | 126 | 139 | 52.00 | 93.71 | 112 | – | 365 | 263 | 173 | 49.85 | 49.42 | 88.54 | 79.74 | 290 |  |
| tls_handshake | cpu_ms | 203 | 141 | 281 | 141 | 219 | 93.75 | 109 | 203 | – | 156 | 219 | 250 | 31.25 | 78.12 | 172 | 125 | 124 |  |
| tls_handshake | cpu_ns_op | 1015625 | 703125 | 1406250 | 703125 | 1093750 | 468750 | 546875 | 1015625 | – | 781250 | 1093750 | 1250000 | 156250 | 390625 | 859375 | 625000 | 620000 | ureq ×2.17 |
| tls_handshake | cycles_op | 3149784 | 2099707 | 4110426 | 2020614 | 3348151 | 1346364 | 2035511 | 2934005 | – | 2616820 | 3047497 | 3007326 | 1123789 | 1215356 | – | – | – | ureq ×2.34 |
| tls_handshake | ops_s | 335 | 773 | 252 | 923 | 322 | 1327 | 309 | 350 | – | 405 | 381 | 386 | 505 | 437 | 265 | 347 | 1080 | ureq ×3.96 |
| tls_handshake | p50_connect_us | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 193 | 186 | – |  |
| tls_handshake | p50_hs_us | – | – | – | – | – | – | – | – | – | – | – | – | 1687 | 1963 | – | – | – |  |
| tls_handshake | p50_lat_us | 2611 | 836 | 2995 | 807 | 3097 | 736 | 2283 | 2836 | – | 2432 | 2584 | 2565 | 1957 | 2227 | 2253 | 2233 | 914 | ureq ×3.55 |
| tls_handshake | p50_tls_us | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 1626 | 1616 | – |  |
| tls_handshake | p99_connect_us | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 23728 | 12892 | – |  |
| tls_handshake | p99_hs_us | – | – | – | – | – | – | – | – | – | – | – | – | 1904 | 2290 | – | – | – |  |
| tls_handshake | p99_lat_us | 17923 | 17066 | 26012 | 2143 | 3532 | 1059 | 24926 | 3194 | – | 2919 | 2992 | 3020 | 2201 | 2585 | 29723 | 17213 | 1116 | ureq ×16.92 |
| tls_handshake | p99_tls_us | – | – | – | – | – | – | – | – | – | – | – | – | – | – | 6035 | 3530 | – |  |
| tls_handshake | peak_rss_kb | 12864 | 7964 | 11032 | 6852 | 10136 | 6844 | 8600 | 9796 | – | 22764 | 12748 | 12604 | 6392 | 6408 | 8896 | 8856 | 26148 | ureq ×1.88 |
| tls_handshake | rss_kb | 12864 | 7964 | 11032 | 6852 | 10136 | 6588 | 8592 | 9796 | – | 22760 | 12748 | 12604 | 6364 | 6372 | – | – | 26140 | ureq ×1.95 |
| tls_handshake | threads | 9.00 | 21.00 | 22.00 | 21.00 | 5.00 | 4.00 | 6.00 | 6.00 | – | 11.00 | 10.00 | 10.00 | 4.00 | 4.00 | – | – | – | ureq ×2.25 |
| tls_handshake | wall_ms | 597 | 259 | 792 | 217 | 621 | 151 | 648 | 572 | – | 493 | 525 | 518 | 396 | 458 | 754 | 576 | 185 |  |
| tls_sse | cpu_ms | 0.00 | 0.00 | 0.00 | 0.00 | 0.00 | 0.00 | 0.00 | 15.62 | – | 15.62 | 15.62 | 0.00 | – | – | – | – | – |  |
| tls_sse | cpu_ns_op | 0.00 | 0.00 | 0.00 | 0.00 | 0.00 | 0.00 | 0.00 | 156 | – | 156 | 156 | 0.00 | – | – | – | – | – | tie |
| tls_sse | cycles_op | 197 | 185 | 244 | 183 | 141 | 125 | 172 | 158 | – | 442 | 293 | 167 | – | – | – | – | – | ureq ×1.58 |
| tls_sse | ops_s | 14685366 | 5369041 | 19665683 | 18526753 | 20726677 | 22715915 | 25879247 | 13356306 | – | 6774792 | 9693304 | 16577150 | – | – | – | – | – | isahc ×1.76 |
| tls_sse | peak_rss_kb | 14064 | 8756 | 10832 | 7892 | 10164 | 6968 | 8604 | 9848 | – | 22676 | 12544 | 12396 | – | – | – | – | – | ureq ×2.02 |
| tls_sse | rss_kb | 12536 | 7932 | 10832 | 7892 | 10164 | 6968 | 8500 | 9780 | – | 22676 | 12544 | 12396 | – | – | – | – | – | ureq ×1.80 |
| tls_sse | threads | 9.00 | 21.00 | 22.00 | 21.00 | 5.00 | 4.00 | 6.00 | 6.00 | – | 10.00 | 10.00 | 10.00 | – | – | – | – | – | ureq ×2.25 |
| tls_sse | wall_ms | 6.81 | 18.63 | 5.08 | 5.40 | 4.82 | 4.40 | 3.86 | 7.49 | – | 14.76 | 10.32 | 6.03 | – | – | – | – | – |  |

## ws

| scenario | metric | net | tokio-tungstenite | tungstenite | async-tungstenite | winner |
|---|---|---:|---:|---:|---:|---|
| ws | cpu_ms | 531 | 547 | 281 | 312 |  |
| ws | cpu_ns_op | 26562 | 27344 | 14062 | 15625 | tungstenite ×1.89 |
| ws | cycles_op | 78243 | 78275 | 36363 | 43945 | tungstenite ×2.15 |
| ws | ops_s | 30091 | 36878 | 44481 | 41646 | tungstenite ×1.48 |
| ws | p50_rtt_us | 32.00 | 25.00 | 22.00 | 23.00 | tungstenite ×1.45 |
| ws | p99_rtt_us | 48.00 | 47.00 | 36.00 | 39.00 | tungstenite ×1.33 |
| ws | peak_rss_kb | 9156 | 5868 | 5176 | 5524 | tungstenite ×1.77 |
| ws | rss_kb | 9156 | 5868 | 5176 | 5520 | tungstenite ×1.77 |
| ws | threads | 9.00 | 21.00 | 3.00 | 6.00 | tungstenite ×3.00 |
| ws | wall_ms | 665 | 542 | 450 | 480 |  |
| tls_ws | cpu_ms | 641 | 750 | 234 | 328 |  |
| tls_ws | cpu_ns_op | 32031 | 37500 | 11719 | 16406 | tungstenite ×2.73 |
| tls_ws | cycles_op | 94484 | 97815 | 38053 | 46864 | tungstenite ×2.48 |
| tls_ws | ops_s | 25872 | 27286 | 40105 | 37715 | tungstenite ×1.55 |
| tls_ws | p50_rtt_us | 37.00 | 36.00 | 23.00 | 25.00 | tungstenite ×1.61 |
| tls_ws | p99_rtt_us | 57.00 | 47.00 | 43.00 | 37.00 | async-tungstenite ×1.54 |
| tls_ws | peak_rss_kb | 12748 | 6712 | 5992 | 6332 | tungstenite ×2.13 |
| tls_ws | rss_kb | 12748 | 6712 | 5992 | 6332 | tungstenite ×2.13 |
| tls_ws | threads | 9.00 | 21.00 | 4.00 | 6.00 | tungstenite ×2.25 |
| tls_ws | wall_ms | 773 | 733 | 499 | 530 |  |

## startup & size

| system | binary | startup_ms (noop, median of 20) | size_kb |
|---|---|---:|---:|
| std (empty) | bench-std.exe | 4.42 | 110 |
| rt | bench-rt.exe | 3.87 | 249 |
| tokio-mt | bench-tokio.exe | 5.04 | 404 |
| tokio-ct | bench-tokio.exe | 4.25 | 404 |
| smol | bench-smol.exe | 5.17 | 318 |
| async-executor | bench-smol.exe | 4.97 | 318 |
| async-std | bench-async-std.exe | 5.09 | 385 |
| futures-tp | bench-futures.exe | 4.87 | 276 |
| compio | bench-compio.exe | 5.61 | 302 |
| pollster* | bench-pollster.exe | 4.01 | 188 |
| win-tp | bench-wtp.exe | 4.55 | 281 |
| net | bench-net.exe | 4.76 | 444 |
| reqwest | bench-reqwest.exe | 6.18 | 3297 |
| reqwest-native | bench-reqwest-native.exe | 5.76 | 1071 |
| hyper | bench-hyper.exe | 5.51 | 2757 |
| cyper | bench-cyper.exe | 5.31 | 962 |
| ureq | bench-ureq.exe | 5.08 | 1663 |
| isahc | bench-isahc.exe | 6.67 | 1256 |
| attohttpc | bench-attohttpc.exe | 4.93 | 642 |
| minreq | bench-minreq.exe | 4.10 | 269 |
| nyquest | bench-nyquest.exe | 9.59 | 292 |
| nyquest-winhttp | bench-nyquest-winhttp.exe | 6.89 | 244 |
| winhttp-raw | bench-winhttp.exe | 6.72 | 213 |
| sspi* | bench-sspi.exe | 4.88 | 203 |
| sspi-fresh* | bench-sspi.exe | 4.76 | 203 |
| curl-cli* | curl.exe | 21.33 | 810 |
| curl-norevoke* | curl.exe | 20.43 | 810 |
| bun* | bun.exe | 14.83 | 112579 |
| tokio-tungstenite | bench-tokio-tungstenite.exe | 6.32 | 2337 |
| tungstenite | bench-tungstenite.exe | 4.57 | 2188 |
| async-tungstenite | bench-async-tungstenite.exe | 5.50 | 2297 |

Total bench time was 29.2 min during concurrent builds. The SSPI startup
rows are from a rerun after fixing the `noop` failure. Totals in `cpu_ms`
can cover different operation counts, so those rows have no winner. An
`attohttpc tls_seq` run hit `WSAETIMEDOUT` during connection churn.

## Legend

Each run uses a fresh process. Tables show medians. `ops_s`/`mb_s`/`speedup` higher is
better, everything else lower. **winner** compares ours (first column) against the best
other non-control column: `ours ×k` = ours better by k, `<name> ×k` = that system better
by k. `*` = control (a floor or non-Rust reference, never the winner). `–` = not run
(unsupported by that system, or failed). `cpu_ns_op` = process CPU (all threads,
user+kernel) per op; `p50/p99_*` are per-op latencies (`rtt_ns` = two wakes, `join_ns` =
spawn→complete→join, `late_us` = timer lateness past its deadline).

rt: `smol` = smol `Executor` on one std thread per core, parked in the async-io reactor;
`async-executor` = the same executor with workers parked on the thread (timers on
async-io's fallback thread); `async-std` is deprecated (2025-03) but builds; `futures-tp` =
futures-executor `ThreadPool` + futures-timer + `blocking`; `compio` = one thread-per-core
IOCP runtime on the driving thread; `win-tp` = async-task runnables submitted to the
Windows Thread Pool (`windows-threading`) + async-io timers; `pollster`* = `block_on` with
no scheduler ("spawn" = box + inline poll; only `spawn` / `fanout`).

net: `net` = hybrid (OS HTTP — WinHTTP async — on rt); `reqwest` = hyper + rustls on tokio;
`reqwest-native` = hyper + native-tls (SChannel); `hyper` = hyper-util pooled client +
hyper-rustls, no reqwest layer; `cyper` = hyper on compio + native-tls, one thread; `ureq`
= blocking, rustls; `isahc` = static libcurl (SChannel), blocking API; `attohttpc`
(native-tls) and `minreq` (plain HTTP only: no way to skip verification) never reuse
connections, so their `seq` / `conc` run the `handshake` count (200) of new connections;
`nyquest` = WinRT `Windows.Web.Http.HttpClient` (its preset backend), `nyquest-winhttp` =
its WinHTTP backend, both blocking; `winhttp-raw` = synchronous WinHTTP, no runtime.
Blocking clients run `conc` as 64 threads. Controls: `sspi`* = raw SChannel via SSPI over
std sockets + minimal HTTP/1.1 (`sspi-fresh` = new credential handle per connection, so no
session resumption; `hs_us` = TCP + handshake; `enc_mb_s` = EncryptMessage on 16 KiB
records in memory); `curl-cli`* = in-box `System32\curl.exe` (SChannel, own sockets), one
process per run with URL-globbed transfers (`-Z` for `conc`), process CPU / peak RSS,
`connect_us` = TCP, `tls_us` = TLS handshake; `curl-norevoke`* adds `--ssl-no-revoke`;
`bun`* = Bun `fetch` (its `main_ms` counts from process start). `tls_*` rows hit a local
rustls server with a self-signed cert and every client skips verification, so
certificate-chain validation cost is excluded. `cold` = a fresh process doing one GET:
`main_ms` from `main` to body done (runtime + client + session + connect [+ handshake]),
`process_ms` from spawn to exit (adds image / DLL loading and teardown). `tls_handshake` =
a new connection per GET (`Connection: close`); session resumption is allowed where the
client does it. SSE: every baseline parses fields (data/event/id, multi-line join) with the
shared `bench::SseParser`, and a warm-up GET precedes the measured stream for every system.

ws: echo round trips of 32 B binary messages; `tokio-tungstenite` (tokio + tokio-rustls),
`tungstenite` (blocking, rustls `StreamOwned`), `async-tungstenite` (smol + futures-rustls).
