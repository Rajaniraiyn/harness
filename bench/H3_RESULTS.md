# bench results

- date (UTC): 2026-11-18
- commit: 9c999a1-dirty
- os/arch: windows/x86_64
- cpu: Intel64 Family 6 Model 186 Stepping 2, GenuineIntel (16 logical)
- runs: 3 (median), scale 1

## h3

| scenario | metric | net-h3 | net-h2 | net-h1 | winhttp-h3 | winhttp-h2 | winhttp-h1 | msquic-h3 | quinn-h3 | reqwest-h3 | reqwest-h2 | reqwest-h1 | quinn-1rtt* | quinn-migrate* | winner |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| cold | main_ms | 30.19 | 27.95 | 29.79 | 25.67 | 23.47 | 30.68 | 12.12 | 27.50 | 27.34 | 27.07 | 27.15 | – | – | msquic-h3 ×2.49 |
| cold | process_ms | 38.12 | 34.47 | 36.26 | 36.23 | 29.70 | 37.14 | 19.35 | 35.07 | 34.97 | 34.76 | 34.88 | – | – | msquic-h3 ×1.97 |
| cold | proto | 3.00 | 2.00 | 1.00 | 3.00 | 2.00 | 1.00 | 3.00 | 3.00 | 3.00 | 2.00 | 1.00 | – | – | net-h1 ×3.00 |
| cold | zero_rtt | – | – | – | – | – | – | – | 0.00 | – | – | – | – | – |  |
| seq | cpu_ms | 1531 | 1312 | 1031 | 1297 | 1203 | 984 | 766 | 781 | 1328 | 719 | 656 | – | – |  |
| seq | cpu_ns_op | 153125 | 131250 | 103125 | 129688 | 120312 | 98438 | 76562 | 78125 | 132812 | 71875 | 65625 | – | – | reqwest-h1 ×2.33 |
| seq | cycles_op | 445408 | 413472 | 290080 | 411544 | 354368 | 286157 | 231789 | 206996 | 385657 | 202601 | 198495 | – | – | reqwest-h1 ×2.24 |
| seq | ops_s | 4322 | 6850 | 9508 | 3905 | 7086 | 8164 | 8032 | 10234 | 7935 | 12603 | 14575 | – | – | reqwest-h1 ×3.37 |
| seq | p50_lat_us | 224 | 141 | 100 | 252 | 133 | 119 | 122 | 91.00 | 118 | 76.00 | 64.00 | – | – | reqwest-h1 ×3.50 |
| seq | p99_lat_us | 330 | 220 | 166 | 356 | 241 | 199 | 179 | 167 | 216 | 134 | 106 | – | – | reqwest-h1 ×3.11 |
| seq | peak_rss_kb | 12704 | 13292 | 13092 | 12484 | 13092 | 12956 | 10172 | 7068 | 7848 | 7816 | 7712 | – | – | quinn-h3 ×1.80 |
| seq | private_kb | 3164 | 3284 | 3124 | 3116 | 3268 | 3168 | 2248 | 1364 | 1528 | 1576 | 1616 | – | – | quinn-h3 ×2.32 |
| seq | proto | 3.00 | 2.00 | 1.00 | 3.00 | 2.00 | 1.00 | 3.00 | 3.00 | 3.00 | 2.00 | 1.00 | – | – | net-h1 ×3.00 |
| seq | rss_kb | 12704 | 13292 | 13092 | 12480 | 13088 | 12952 | 10132 | 7068 | 7848 | 7816 | 7712 | – | – | quinn-h3 ×1.80 |
| seq | threads | 10.00 | 11.00 | 9.00 | 10.00 | 11.00 | 10.00 | 36.00 | 19.00 | 20.00 | 21.00 | 21.00 | – | – | net-h1 ×1.11 |
| seq | wall_ms | 2314 | 1460 | 1052 | 2561 | 1411 | 1225 | 1245 | 977 | 1260 | 793 | 686 | – | – |  |
| seq | zero_rtt | – | – | – | – | – | – | – | 0.00 | – | – | – | – | – |  |
| conc | cpu_ms | 7219 | 5594 | 5156 | 9375 | 5281 | 5203 | 1703 | 1953 | 2328 | 1688 | 1469 | – | – |  |
| conc | cpu_ns_op | 361516 | 280136 | 258226 | 469501 | 264486 | 260573 | 85293 | 97813 | 116593 | 84510 | 73555 | – | – | reqwest-h1 ×4.91 |
| conc | cycles_op | 1109494 | 820603 | 724181 | 1348143 | 802719 | 769483 | 246005 | 304506 | 305322 | 250595 | 251569 | – | – | msquic-h3 ×4.51 |
| conc | ops_s | 12581 | 26314 | 41058 | 11098 | 26715 | 40238 | 27874 | 21372 | 31671 | 61099 | 57235 | – | – | reqwest-h2 ×4.86 |
| conc | peak_rss_kb | 23908 | 31484 | 29320 | 25372 | 37056 | 29352 | 11952 | 8060 | 9668 | 11568 | 16104 | – | – | quinn-h3 ×2.97 |
| conc | private_kb | 12532 | 18464 | 17676 | 12112 | 19392 | 15632 | 3780 | 2068 | 2848 | 5036 | 10008 | – | – | quinn-h3 ×6.06 |
| conc | proto | 3.00 | 2.00 | 1.00 | 3.00 | 2.00 | 1.00 | 3.00 | 3.00 | 3.00 | 2.00 | 1.00 | – | – | net-h1 ×3.00 |
| conc | rss_kb | 22212 | 28624 | 27800 | 21984 | 29524 | 25504 | 11636 | 7772 | 9172 | 11288 | 16104 | – | – | quinn-h3 ×2.86 |
| conc | threads | 42.00 | 74.00 | 74.00 | 52.00 | 75.00 | 75.00 | 36.00 | 20.00 | 20.00 | 21.00 | 21.00 | – | – | quinn-h3 ×2.10 |
| conc | wall_ms | 1587 | 759 | 486 | 1799 | 747 | 496 | 716 | 934 | 630 | 327 | 349 | – | – |  |
| conc | zero_rtt | – | – | – | – | – | – | – | 0.00 | – | – | – | – | – |  |
| big | cpu_ms | 125 | 219 | 125 | 78.12 | 172 | 125 | 234 | 422 | 422 | 188 | 109 | – | 469 |  |
| big | cpu_ns_op | 12500000 | 21875000 | 12500000 | 7812500 | 17187500 | 12500000 | 23437500 | 42187500 | 42187500 | 18750000 | 10937500 | – | 46875000 | winhttp-h3 ×1.60 |
| big | cycles_op | 41659874 | 61755476 | 34907450 | 30466751 | 51681046 | 35068811 | 62956052 | 124702658 | 133854291 | 52002145 | 31187264 | – | 137061643 | winhttp-h3 ×1.37 |
| big | mb_s | 376 | 471 | 508 | 514 | 570 | 627 | 533 | 434 | 403 | 765 | 648 | – | 411 | reqwest-h2 ×2.03 |
| big | migrations | – | – | – | – | – | – | – | – | – | – | – | – | 50.00 |  |
| big | ops_s | 35.89 | 44.94 | 48.43 | 49.04 | 54.39 | 59.80 | 50.87 | 41.42 | 38.39 | 72.98 | 61.83 | – | 39.22 | reqwest-h2 ×2.03 |
| big | peak_rss_kb | 13536 | 14356 | 13712 | 11988 | 13004 | 12388 | 11520 | 7904 | 9280 | 9672 | 8916 | – | 8380 | quinn-h3 ×1.71 |
| big | private_kb | 2616 | 2768 | 2652 | 2620 | 2832 | 2596 | 2980 | 1740 | 1780 | 1680 | 1516 | – | 1840 | reqwest-h1 ×1.73 |
| big | proto | 3.00 | 2.00 | 1.00 | 3.00 | 2.00 | 1.00 | 3.00 | 3.00 | 3.00 | 2.00 | 1.00 | – | 3.00 | net-h1 ×3.00 |
| big | rss_kb | 12156 | 12776 | 12620 | 11988 | 12660 | 12388 | 10832 | 7448 | 8100 | 7916 | 7612 | – | 7548 | quinn-h3 ×1.63 |
| big | threads | 10.00 | 11.00 | 9.00 | 10.00 | 12.00 | 10.00 | 36.00 | 20.00 | 20.00 | 21.00 | 21.00 | – | 20.00 | net-h1 ×1.11 |
| big | wall_ms | 279 | 223 | 206 | 204 | 184 | 167 | 197 | 241 | 260 | 137 | 162 | – | 255 |  |
| big | zero_rtt | – | – | – | – | – | – | – | 0.00 | – | – | – | – | 0.00 |  |
| sse | cpu_ms | 0.00 | 0.00 | 0.00 | 0.00 | 0.00 | 15.62 | 0.00 | 31.25 | 46.88 | 0.00 | 0.00 | – | – |  |
| sse | cpu_ns_op | 0.00 | 0.00 | 0.00 | 0.00 | 0.00 | 156 | 0.00 | 312 | 469 | 0.00 | 0.00 | – | – | tie |
| sse | cycles_op | 182 | 297 | 194 | 171 | 234 | 186 | 332 | 479 | 439 | 240 | 197 | – | – | winhttp-h3 ×1.06 |
| sse | ops_s | 14475341 | 11748810 | 15997184 | 14474922 | 16593930 | 15018623 | 10110201 | 11068191 | 11396141 | 18495912 | 6804249 | – | – | reqwest-h2 ×1.28 |
| sse | peak_rss_kb | 13012 | 13944 | 13508 | 11920 | 14580 | 12408 | 11092 | 8868 | 9684 | 9824 | 8728 | – | – | reqwest-h1 ×1.49 |
| sse | private_kb | 2472 | 2620 | 2512 | 2548 | 2704 | 2604 | 2732 | 1876 | 1856 | 1660 | 2364 | – | – | reqwest-h2 ×1.49 |
| sse | proto | 3.00 | 2.00 | 1.00 | 3.00 | 2.00 | 1.00 | 3.00 | 3.00 | 3.00 | 2.00 | 1.00 | – | – | net-h1 ×3.00 |
| sse | rss_kb | 12012 | 12628 | 12484 | 11916 | 12532 | 12400 | 10580 | 7580 | 8180 | 7900 | 8472 | – | – | quinn-h3 ×1.58 |
| sse | threads | 10.00 | 11.00 | 9.00 | 9.00 | 11.00 | 10.00 | 36.00 | 20.00 | 20.00 | 21.00 | 21.00 | – | – | net-h1 ×1.11 |
| sse | wall_ms | 6.91 | 8.51 | 6.25 | 6.91 | 6.03 | 6.66 | 9.89 | 9.03 | 8.77 | 5.41 | 14.70 | – | – |  |
| sse | zero_rtt | – | – | – | – | – | – | – | 0.00 | – | – | – | – | – |  |
| handshake | cpu_ms | 156 | 281 | 250 | 125 | 266 | 219 | 141 | 172 | – | 188 | 234 | 172 | – |  |
| handshake | cpu_ns_op | 781250 | 1406250 | 1250000 | 625000 | 1328125 | 1093750 | 703125 | 859375 | – | 937500 | 1171875 | 859375 | – | winhttp-h3 ×1.25 |
| handshake | cycles_op | 2470558 | 3750868 | 3620202 | 2399430 | 3505390 | 3068354 | 2498600 | 2279865 | – | 2395342 | 2732588 | 2231154 | – | quinn-h3 ×1.08 |
| handshake | ops_s | 175 | 281 | 206 | 168 | 370 | 381 | 389 | 993 | – | 710 | 678 | 972 | – | quinn-h3 ×5.67 |
| handshake | p50_lat_us | 5496 | 2791 | 2627 | 5398 | 2680 | 2601 | 2558 | 1002 | – | 965 | 945 | 1020 | – | reqwest-h1 ×5.82 |
| handshake | p99_lat_us | 10959 | 17717 | 29027 | 12935 | 3119 | 3159 | 3267 | 1166 | – | 17832 | 13586 | 1239 | – | quinn-h3 ×9.40 |
| handshake | peak_rss_kb | 12356 | 13124 | 12860 | 12124 | 12800 | 12712 | 25676 | 11524 | – | 7784 | 7724 | 11500 | – | reqwest-h1 ×1.60 |
| handshake | private_kb | 2808 | 3108 | 2884 | 2748 | 2964 | 2912 | 17808 | 5808 | – | 1524 | 1608 | 5784 | – | reqwest-h2 ×1.84 |
| handshake | proto | 3.00 | 2.00 | 1.00 | 3.00 | 2.00 | 1.00 | 3.00 | 3.00 | – | 2.00 | 1.00 | 3.00 | – | net-h1 ×3.00 |
| handshake | rss_kb | 12356 | 13124 | 12860 | 12120 | 12800 | 12712 | 25676 | 11520 | – | 7784 | 7724 | 11500 | – | reqwest-h1 ×1.60 |
| handshake | threads | 10.00 | 11.00 | 9.00 | 10.00 | 11.00 | 10.00 | 36.00 | 20.00 | – | 21.00 | 21.00 | 20.00 | – | net-h1 ×1.11 |
| handshake | wall_ms | 1141 | 712 | 971 | 1192 | 541 | 525 | 514 | 201 | – | 282 | 295 | 206 | – |  |
| handshake | zero_rtt | – | – | – | – | – | – | – | 200 | – | – | – | 0.00 | – |  |
| loss_conc | cpu_ms | 7906 | 3906 | – | 9453 | 5000 | – | 1484 | 2203 | 2281 | 1656 | – | – | – |  |
| loss_conc | cpu_ns_op | 395946 | 195626 | – | 473414 | 250401 | – | 74338 | 110333 | 114245 | 82945 | – | – | – | msquic-h3 ×5.33 |
| loss_conc | cycles_op | 1166387 | 635076 | – | 1346242 | 734264 | – | 230425 | 324532 | 349914 | 258117 | – | – | – | msquic-h3 ×5.06 |
| loss_conc | ops_s | 9781 | 33617 | – | 10350 | 28774 | – | 30568 | 19437 | 27317 | 54289 | – | – | – | reqwest-h2 ×5.55 |
| loss_conc | peak_rss_kb | 23908 | 31344 | – | 25904 | 38580 | – | 12464 | 8092 | 9632 | 11496 | – | – | – | quinn-h3 ×2.95 |
| loss_conc | private_kb | 12536 | 18152 | – | 12940 | 20160 | – | 4284 | 2080 | 2856 | 4724 | – | – | – | quinn-h3 ×6.03 |
| loss_conc | proto | 3.00 | 2.00 | – | 3.00 | 2.00 | – | 3.00 | 3.00 | 3.00 | 2.00 | – | – | – | net-h2 ×1.50 |
| loss_conc | rss_kb | 22204 | 28308 | – | 22572 | 30264 | – | 12140 | 7796 | 9180 | 10976 | – | – | – | quinn-h3 ×2.85 |
| loss_conc | threads | 40.00 | 76.00 | – | 43.00 | 75.00 | – | 36.00 | 20.00 | 20.00 | 21.00 | – | – | – | quinn-h3 ×2.00 |
| loss_conc | wall_ms | 2042 | 594 | – | 1929 | 694 | – | 653 | 1027 | 731 | 368 | – | – | – |  |
| loss_conc | zero_rtt | – | – | – | – | – | – | – | 0.00 | – | – | – | – | – |  |
| loss_big | cpu_ms | 266 | 234 | – | 297 | 234 | – | 719 | 844 | 844 | 141 | – | – | – |  |
| loss_big | cpu_ns_op | 26562500 | 23437500 | – | 29687500 | 23437500 | – | 71875000 | 84375000 | 84375000 | 14062500 | – | – | – | reqwest-h2 ×1.89 |
| loss_big | cycles_op | 83991130 | 59773473 | – | 79948612 | 65361862 | – | 218072506 | 243445616 | 232368206 | 48112748 | – | – | – | reqwest-h2 ×1.75 |
| loss_big | mb_s | 85.12 | 471 | – | 85.35 | 502 | – | 61.54 | 94.90 | 68.74 | 653 | – | – | – | reqwest-h2 ×7.67 |
| loss_big | ops_s | 8.12 | 44.93 | – | 8.14 | 47.86 | – | 5.87 | 9.05 | 6.56 | 62.22 | – | – | – | reqwest-h2 ×7.67 |
| loss_big | peak_rss_kb | 13756 | 14376 | – | 11952 | 13068 | – | 11632 | 7432 | 8280 | 8088 | – | – | – | quinn-h3 ×1.85 |
| loss_big | private_kb | 2652 | 2832 | – | 2584 | 2744 | – | 3184 | 1608 | 1660 | 1604 | – | – | – | reqwest-h2 ×1.65 |
| loss_big | proto | 3.00 | 2.00 | – | 3.00 | 2.00 | – | 3.00 | 3.00 | 3.00 | 2.00 | – | – | – | net-h2 ×1.50 |
| loss_big | rss_kb | 12192 | 12840 | – | 11952 | 12572 | – | 11036 | 7324 | 7984 | 7840 | – | – | – | quinn-h3 ×1.66 |
| loss_big | threads | 10.00 | 11.00 | – | 10.00 | 12.00 | – | 36.00 | 20.00 | 20.00 | 21.00 | – | – | – | tie |
| loss_big | wall_ms | 1232 | 223 | – | 1229 | 209 | – | 1704 | 1105 | 1526 | 161 | – | – | – |  |
| loss_big | zero_rtt | – | – | – | – | – | – | – | 0.00 | – | – | – | – | – |  |
| rebind_big | cpu_ms | 359 | – | – | 391 | – | – | 984 | 953 | 1000 | – | – | – | 953 |  |
| rebind_big | cpu_ns_op | 35937500 | – | – | 39062500 | – | – | 98437500 | 95312500 | 100000000 | – | – | – | 95312500 | **ours ×1.09** |
| rebind_big | cycles_op | 103701053 | – | – | 107341860 | – | – | 263993386 | 275497401 | 293565886 | – | – | – | 274680417 | **ours ×1.04** |
| rebind_big | mb_s | 144 | – | – | 132 | – | – | 138 | 157 | 146 | – | – | – | 155 | quinn-h3 ×1.09 |
| rebind_big | migrations | – | – | – | – | – | – | – | – | – | – | – | – | 50.00 |  |
| rebind_big | ops_s | 13.70 | – | – | 12.63 | – | – | 13.20 | 14.98 | 13.97 | – | – | – | 14.73 | quinn-h3 ×1.09 |
| rebind_big | peak_rss_kb | 13532 | – | – | 12020 | – | – | 11148 | 7364 | 8008 | – | – | – | 7392 | quinn-h3 ×1.84 |
| rebind_big | private_kb | 2704 | – | – | 2652 | – | – | 2984 | 1644 | 1668 | – | – | – | 1616 | quinn-h3 ×1.64 |
| rebind_big | proto | 3.00 | – | – | 3.00 | – | – | 3.00 | 3.00 | 3.00 | – | – | – | 3.00 | tie |
| rebind_big | rss_kb | 12244 | – | – | 12020 | – | – | 10836 | 7352 | 7988 | – | – | – | 7324 | quinn-h3 ×1.67 |
| rebind_big | threads | 10.00 | – | – | 10.00 | – | – | 36.00 | 20.00 | 20.00 | – | – | – | 20.00 | tie |
| rebind_big | wall_ms | 730 | – | – | 792 | – | – | 758 | 668 | 716 | – | – | – | 679 |  |
| rebind_big | zero_rtt | – | – | – | – | – | – | – | 0.00 | – | – | – | – | 0.00 |  |

## startup & size

| system | binary | startup_ms (noop, median of 20) | size_kb |
|---|---|---:|---:|
| std (empty) | bench-std.exe | 4.12 | 110 |
| rt | bench-rt.exe | 3.90 | 250 |
| tokio-mt | bench-tokio.exe | 5.22 | 404 |
| tokio-ct | bench-tokio.exe | 4.20 | 404 |
| smol | bench-smol.exe | 5.14 | 318 |
| async-executor | bench-smol.exe | 4.94 | 318 |
| async-std | bench-async-std.exe | 5.12 | 386 |
| futures-tp | bench-futures.exe | 5.61 | 276 |
| compio | bench-compio.exe | 4.23 | 302 |
| pollster* | bench-pollster.exe | 3.95 | 188 |
| win-tp | bench-wtp.exe | 4.11 | 282 |
| net | bench-net.exe | 5.38 | 471 |
| reqwest | bench-reqwest.exe | 6.07 | 3297 |
| reqwest-native | bench-reqwest-native.exe | 5.75 | 1071 |
| hyper | bench-hyper.exe | 5.58 | 2757 |
| cyper | bench-cyper.exe | 5.58 | 963 |
| ureq | bench-ureq.exe | 5.15 | 1663 |
| isahc | bench-isahc.exe | 7.40 | 1256 |
| attohttpc | bench-attohttpc.exe | 5.12 | 642 |
| minreq | bench-minreq.exe | 4.50 | 270 |
| nyquest | bench-nyquest.exe | 9.23 | 292 |
| nyquest-winhttp | bench-nyquest-winhttp.exe | 6.86 | 244 |
| winhttp-raw | bench-winhttp.exe | 6.78 | 215 |
| sspi* | bench-sspi.exe | 4.70 | 203 |
| sspi-fresh* | bench-sspi.exe | 4.39 | 203 |
| curl-cli* | curl.exe | 22.79 | 810 |
| curl-norevoke* | curl.exe | 22.98 | 810 |
| bun* | bun.exe | 14.46 | 112579 |
| tokio-tungstenite | bench-tokio-tungstenite.exe | 5.65 | 2337 |
| tungstenite | bench-tungstenite.exe | 4.93 | 2188 |
| async-tungstenite | bench-async-tungstenite.exe | 4.84 | 2297 |
| net-h3 | bench-net-proto-head.exe | 4.61 | 393 |
| net-h2 | bench-net-proto-head.exe | 4.39 | 393 |
| net-h1 | bench-net-proto-head.exe | 4.74 | 393 |
| winhttp-h3 | bench-winhttp-proto.exe | 7.28 | 214 |
| winhttp-h2 | bench-winhttp-proto.exe | 7.00 | 214 |
| winhttp-h1 | bench-winhttp-proto.exe | 6.77 | 214 |
| msquic-h3 | bench-msquic.exe | 14.65 | 631 |
| quinn-h3 | bench-quinn.exe | 6.93 | 2816 |
| reqwest-h3 | bench-reqwest-h3.exe | 6.75 | 3986 |
| reqwest-h2 | bench-reqwest-h3.exe | 7.23 | 3986 |
| reqwest-h1 | bench-reqwest-h3.exe | 7.14 | 3986 |
| quinn-1rtt* | bench-quinn.exe | 6.47 | 2816 |
| quinn-migrate* | bench-quinn.exe | 6.49 | 2816 |

Total bench time: 4.2 min.

Legend: medians over runs, each run a fresh process. `ops_s`/`mb_s`/`speedup` higher is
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
`tungstenite` (blocking, rustls `StreamOwned`), `async-tungstenite` (smol + futures-rustls);
`winhttp-raw`* = synchronous `WinHttpWebSocketSend` / `Receive` on one thread, no runtime
(the floor under `net`'s WinHTTP backend).

h3: one origin (`bench-h3-server`: quinn + h3 on UDP, hyper h1 / h2 on TCP, rustls,
self-signed cert, same port) and one client per column with the protocol forced: `net-*`
= `net` (WinHTTP) with `HttpVersionPref::Http1` / default `Auto` (ALPN h2) / `h3_hint(origin)`;
`winhttp-*` = raw synchronous WinHTTP with `ENABLE_HTTP_PROTOCOL` = 0 / HTTP2 / HTTP2|HTTP3;
`msquic-h3` = MsQuic (SChannel + BCrypt, built from source) + `h3` crate via `h3-msquic-async`;
`quinn-h3` = quinn + h3 + rustls, 0-RTT on reconnect; `reqwest-*` = reqwest 0.13 `http1_only` /
default / `http3_prior_knowledge` (`reqwest_unstable`); `quinn-1rtt`* = no 0-RTT (handshake
only); `quinn-migrate`* = `Endpoint::rebind` to a new UDP socket every 2 MiB of body (active
client migration; `big` / `rebind_big` only, `migrations` = count). `proto` = protocol of the
last response (1 / 2 / 3: verifies nothing fell back). `handshake` = `?close` on every GET
(h1 `Connection: close`, h2 / h3 server GOAWAY), so each GET is a new connection (session
resumption / 0-RTT where the client does it; `zero_rtt` = connections that sent early data).
`loss_*` = through a UDP relay dropping `BENCH_LOSS_PCT` (2) % of datagrams each way; its TCP
relay is lossless (userspace cannot drop TCP segments), so h2 rows there are a no-loss
reference, not a HoL comparison. `rebind_big` = through a relay that moves its upstream UDP
socket to a new source port every `BENCH_REBIND_EVERY` (400) client datagrams (NAT rebinding
as the server sees it) and cuts TCP connections after 1 MiB (what a rebinding does to TCP):
h2 columns are expected to fail there.
