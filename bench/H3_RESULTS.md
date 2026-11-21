# HTTP/3 benchmark results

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

## h3 — 2026-11-21: `native-h3` (own QUIC, Winsock build) next to the HTTP/3 clients

| scenario | metric | net-h3 | native-h3 | native-h2 | winhttp-h3 | msquic-h3 | quinn-h3 | winner |
|---|---|---:|---:|---:|---:|---:|---:|---|
| cold | main_ms | 29.55 | 7.88 | 11.41 | 37.38 | 30.14 | 34.58 | native-h3 ×3.75 |
| cold | process_ms | 40.56 | 17.60 | 21.59 | 48.17 | 38.51 | 45.49 | native-h3 ×2.30 |
| cold | proto | 3.00 | 3.00 | 2.00 | 3.00 | 3.00 | 3.00 | native-h2 ×1.50 |
| cold | zero_rtt | – | – | – | – | – | 0.00 |  |
| seq | cpu_ms | 1109 | 406 | 359 | 1047 | 594 | 562 |  |
| seq | cpu_ns_op | 110938 | 40625 | 35938 | 104688 | 59375 | 56250 | native-h2 ×3.09 |
| seq | cswitch_op | 4.05 | 4.26 | 4.06 | 5.13 | – | – | tie |
| seq | cycles_op | 316473 | 133879 | 104983 | 326824 | 178013 | 153584 | native-h2 ×3.01 |
| seq | ops_s | 5731 | 13471 | 15682 | 5100 | 10414 | 12542 | native-h2 ×2.74 |
| seq | p50_lat_us | 168 | 69.00 | 49.00 | 186 | 83.00 | 61.00 | native-h2 ×3.43 |
| seq | p99_lat_us | 276 | 128 | 173 | 284 | 207 | 312 | native-h3 ×2.16 |
| seq | peak_rss_kb | 14328 | 8784 | 9204 | 13900 | 10244 | 7072 | quinn-h3 ×2.03 |
| seq | private_kb | 3776 | 1392 | 1420 | 3556 | 2420 | 1492 | native-h3 ×2.71 |
| seq | proto | 3.00 | 3.00 | 2.00 | 3.00 | 3.00 | 3.00 | native-h2 ×1.50 |
| seq | rss_kb | 13308 | 7760 | 8180 | 12880 | 10208 | 7072 | quinn-h3 ×1.88 |
| seq | threads | 8.00 | 8.00 | 10.00 | 8.00 | 36.00 | 19.00 | tie |
| seq | wall_ms | 1745 | 742 | 638 | 1961 | 960 | 797 |  |
| seq | zero_rtt | – | – | – | – | – | 0.00 |  |
| conc | cpu_ms | 4328 | 1516 | 875 | 5266 | 1016 | 1344 |  |
| conc | cpu_ns_op | 216753 | 75903 | 43820 | 263703 | 50863 | 67295 | native-h2 ×4.95 |
| conc | cswitch_op | 6.64 | 4.34 | 1.55 | 3.06 | – | – | native-h2 ×4.28 |
| conc | cycles_op | 667819 | 201016 | 128948 | 763485 | 131063 | 194688 | native-h2 ×5.18 |
| conc | ops_s | 16538 | 31019 | 47800 | 17695 | 37154 | 26010 | native-h2 ×2.89 |
| conc | peak_rss_kb | 47288 | 17888 | 20560 | 33404 | 15064 | 8216 | quinn-h3 ×5.76 |
| conc | private_kb | 35360 | 11516 | 13792 | 12548 | 7264 | 2632 | quinn-h3 ×13.43 |
| conc | proto | 3.00 | 3.00 | 2.00 | 3.00 | 3.00 | 3.00 | native-h2 ×1.50 |
| conc | rss_kb | 45024 | 17888 | 20560 | 21896 | 15060 | 8216 | quinn-h3 ×5.48 |
| conc | settled_private_kb | 11940 | 7916 | 3748 | 7564 | – | – | native-h2 ×3.19 |
| conc | threads | 72.00 | 23.00 | 24.00 | 29.00 | 36.00 | 19.00 | quinn-h3 ×3.79 |
| conc | wall_ms | 1207 | 644 | 418 | 1128 | 537 | 768 |  |
| conc | zero_rtt | – | – | – | – | – | 0.00 |  |
| big | cpu_ms | 156 | 234 | 156 | 109 | 172 | 328 |  |
| big | cpu_ns_op | 15625000 | 23437500 | 15625000 | 10937500 | 17187500 | 32812500 | winhttp-h3 ×1.43 |
| big | cswitch_op | 1141 | 658 | 1613 | 905 | – | – | native-h3 ×1.73 |
| big | cycles_op | 45184558 | 55902986 | 41176651 | 29494121 | 58066250 | 89751373 | winhttp-h3 ×1.53 |
| big | mb_s | 340 | 469 | 319 | 466 | 484 | 535 | quinn-h3 ×1.57 |
| big | ops_s | 32.45 | 44.68 | 30.37 | 44.46 | 46.20 | 51.00 | quinn-h3 ×1.57 |
| big | peak_rss_kb | 13340 | 11328 | 10092 | 12964 | 11560 | 9016 | quinn-h3 ×1.48 |
| big | private_kb | 2784 | 3776 | 1400 | 2612 | 3444 | 3428 | native-h2 ×1.99 |
| big | proto | 3.00 | 3.00 | 2.00 | 3.00 | 3.00 | 3.00 | native-h2 ×1.50 |
| big | rss_kb | 12320 | 10144 | 8160 | 11944 | 11232 | 9016 | native-h2 ×1.51 |
| big | threads | 8.00 | 8.00 | 10.00 | 8.00 | 36.00 | 20.00 | tie |
| big | wall_ms | 308 | 224 | 329 | 225 | 216 | 196 |  |
| big | zero_rtt | – | – | – | – | – | 0.00 |  |
| sse | cpu_ms | 15.62 | 15.62 | 15.62 | 15.62 | 0.00 | 0.00 |  |
| sse | cpu_ns_op | 156 | 156 | 156 | 156 | 0.00 | 0.00 | msquic-h3 ×inf |
| sse | cswitch_op | 0.00 | 0.00 | 0.00 | 0.00 | – | – | native-h2 ×3.63 |
| sse | cycles_op | 226 | 308 | 210 | 156 | 243 | 475 | winhttp-h3 ×1.45 |
| sse | ops_s | 9477775 | 9154491 | 5905314 | 13188262 | 9315150 | 12012445 | winhttp-h3 ×1.39 |
| sse | peak_rss_kb | 13384 | 9372 | 10120 | 12844 | 10956 | 9676 | native-h3 ×1.43 |
| sse | private_kb | 2824 | 1976 | 1404 | 2496 | 3088 | 4092 | native-h2 ×2.01 |
| sse | proto | 3.00 | 3.00 | 2.00 | 3.00 | 3.00 | 3.00 | native-h2 ×1.50 |
| sse | rss_kb | 12368 | 8348 | 8168 | 11828 | 10880 | 9676 | native-h2 ×1.51 |
| sse | threads | 7.00 | 7.00 | 9.00 | 8.00 | 36.00 | 20.00 | tie |
| sse | wall_ms | 10.55 | 10.92 | 16.93 | 7.58 | 10.74 | 8.32 |  |
| sse | zero_rtt | – | – | – | – | – | 0.00 |  |
| handshake | cpu_ms | 188 | 141 | 93.75 | 141 | 188 | 156 |  |
| handshake | cpu_ns_op | 937500 | 703125 | 468750 | 703125 | 937500 | 781250 | native-h2 ×2.00 |
| handshake | cswitch_op | 12.39 | 22.55 | 25.78 | 12.38 | – | – | tie |
| handshake | cycles_op | 2495989 | 1701287 | 1668778 | 2484601 | 2473857 | 2301815 | native-h2 ×1.50 |
| handshake | ops_s | 181 | 411 | 361 | 170 | 396 | 954 | quinn-h3 ×5.27 |
| handshake | p50_lat_us | 5284 | 2319 | 2022 | 5354 | 2371 | 961 | quinn-h3 ×5.50 |
| handshake | p99_lat_us | 14172 | 3995 | 20932 | 13317 | 4238 | 3682 | quinn-h3 ×3.85 |
| handshake | peak_rss_kb | 13316 | 8672 | 9052 | 13012 | 25648 | 12692 | native-h3 ×1.54 |
| handshake | private_kb | 2736 | 1268 | 1240 | 2644 | 17844 | 7096 | native-h2 ×2.21 |
| handshake | proto | 3.00 | 3.00 | 2.00 | 3.00 | 3.00 | 3.00 | native-h2 ×1.50 |
| handshake | rss_kb | 12296 | 7648 | 8028 | 11992 | 25648 | 12692 | native-h3 ×1.61 |
| handshake | threads | 8.00 | 9.00 | 11.00 | 8.00 | 36.00 | 20.00 | tie |
| handshake | wall_ms | 1105 | 486 | 554 | 1178 | 505 | 210 |  |
| handshake | zero_rtt | – | – | – | – | – | 200 |  |
| loss_conc | cpu_ms | 4672 | 938 | 859 | 5016 | 984 | 938 |  |
| loss_conc | cpu_ns_op | 233968 | 46950 | 43038 | 251183 | 49298 | 46950 | native-h2 ×5.44 |
| loss_conc | cswitch_op | 6.40 | 3.22 | 1.63 | 2.83 | – | – | native-h2 ×3.93 |
| loss_conc | cycles_op | 662915 | 142732 | 118602 | 757070 | 129395 | 141195 | native-h2 ×5.59 |
| loss_conc | ops_s | 14467 | 27801 | 40325 | 14822 | 35145 | 28737 | native-h2 ×2.79 |
| loss_conc | peak_rss_kb | 54996 | 17724 | 19896 | 46068 | 15184 | 8284 | quinn-h3 ×6.64 |
| loss_conc | private_kb | 33016 | 11352 | 13128 | 13896 | 7388 | 2688 | quinn-h3 ×12.28 |
| loss_conc | proto | 3.00 | 3.00 | 2.00 | 3.00 | 3.00 | 3.00 | native-h2 ×1.50 |
| loss_conc | rss_kb | 42680 | 17724 | 19896 | 23272 | 15184 | 8280 | quinn-h3 ×5.15 |
| loss_conc | settled_private_kb | 13672 | 7544 | 4200 | 8520 | – | – | native-h2 ×3.26 |
| loss_conc | threads | 70.00 | 23.00 | 24.00 | 27.00 | 36.00 | 19.00 | quinn-h3 ×3.68 |
| loss_conc | wall_ms | 1380 | 718 | 495 | 1347 | 568 | 695 |  |
| loss_conc | zero_rtt | – | – | – | – | – | 0.00 |  |
| loss_big | cpu_ms | 1141 | 1297 | 219 | 656 | 1672 | 1875 |  |
| loss_big | cpu_ns_op | 114062500 | 129687500 | 21875000 | 65625000 | 167187500 | 187500000 | native-h2 ×5.21 |
| loss_big | cswitch_op | 9312 | 13143 | 2803 | 5252 | – | – | native-h2 ×3.32 |
| loss_big | cycles_op | 345777095 | 431559082 | 61062148 | 176895904 | 427180787 | 527410442 | native-h2 ×5.66 |
| loss_big | mb_s | 27.79 | 28.20 | 170 | 25.71 | 24.37 | 28.41 | native-h2 ×6.10 |
| loss_big | ops_s | 2.65 | 2.69 | 16.17 | 2.45 | 2.32 | 2.71 | native-h2 ×6.10 |
| loss_big | peak_rss_kb | 13272 | 9916 | 9172 | 12868 | 11388 | 7604 | quinn-h3 ×1.75 |
| loss_big | private_kb | 2704 | 2524 | 1248 | 2504 | 3172 | 1804 | native-h2 ×2.17 |
| loss_big | proto | 3.00 | 3.00 | 2.00 | 3.00 | 3.00 | 3.00 | native-h2 ×1.50 |
| loss_big | rss_kb | 12252 | 8892 | 8028 | 11848 | 10960 | 7400 | quinn-h3 ×1.66 |
| loss_big | threads | 8.00 | 8.00 | 10.00 | 8.00 | 36.00 | 20.00 | tie |
| loss_big | wall_ms | 3773 | 3718 | 619 | 4078 | 4303 | 3691 |  |
| loss_big | zero_rtt | – | – | – | – | – | 0.00 |  |
| rebind_big | cpu_ms | 1109 | 1266 | – | 516 | 1469 | 1547 |  |
| rebind_big | cpu_ns_op | 110937500 | 126562500 | – | 51562500 | 146875000 | 154687500 | winhttp-h3 ×2.15 |
| rebind_big | cswitch_op | 10851 | 13340 | – | 5826 | – | – | winhttp-h3 ×1.86 |
| rebind_big | cycles_op | 326413809 | 376983557 | – | 158792574 | 419683276 | 453339212 | winhttp-h3 ×2.06 |
| rebind_big | mb_s | 38.02 | 52.83 | – | 38.20 | 33.40 | 41.77 | native-h3 ×1.39 |
| rebind_big | ops_s | 3.63 | 5.04 | – | 3.64 | 3.19 | 3.98 | native-h3 ×1.39 |
| rebind_big | peak_rss_kb | 13276 | 10300 | – | 12924 | 11704 | 8424 | quinn-h3 ×1.58 |
| rebind_big | private_kb | 2720 | 2908 | – | 2568 | 3144 | 2216 | quinn-h3 ×1.23 |
| rebind_big | proto | 3.00 | 3.00 | – | 3.00 | 3.00 | 3.00 | tie |
| rebind_big | rss_kb | 12256 | 9276 | – | 11904 | 10936 | 7804 | quinn-h3 ×1.57 |
| rebind_big | threads | 8.00 | 8.00 | – | 8.00 | 36.00 | 20.00 | tie |
| rebind_big | wall_ms | 2758 | 1985 | – | 2745 | 3139 | 2510 |  |
| rebind_big | zero_rtt | – | – | – | – | – | 0.00 |  |

Same machine, 5 runs (median); `native-h2` cannot follow a rebinding (TCP cut
after 1 MiB: expected failure). The table above is the 2026-11-18 run
(WinHTTP's HTTP/3 then served the Winsock build too).

## h3 — 2026-11-21 (later): `native-h3` after the hardening / interop / performance round

| scenario | metric | native-h3 | native-h3 @55d6114 | msquic-h3 | quinn-h3 | winner |
|---|---|---:|---:|---:|---:|---|
| cold | main_ms | 14.30 | 10.15 | 21.41 | 52.34 | **ours ×1.50** |
| seq | cswitch_op | 4.10 | 4.13 | 6.10 | 3.97 | quinn-h3 ×1.03 |
| seq | cycles_op | 150558 | 226609 | 224740 | 172671 | **ours ×1.15** |
| seq | ops_s | 9492 | 5549 | 7636 | 9995 | quinn-h3 ×1.05 |
| seq | p50_lat_us | 81.00 | 135 | 107 | 71.00 | quinn-h3 ×1.14 |
| seq | p99_lat_us | 399 | 563 | 468 | 396 | tie |
| seq | private_kb | 1308 | 1276 | 2352 | 1508 | **ours ×1.15** |
| seq | threads | 8.00 | 8.00 | 36.00 | 20.00 | **ours ×2.50** |
| conc | cswitch_op | 1.76 | 4.31 | 3.19 | 2.28 | **ours ×1.30** |
| conc | cycles_op | 101324 | 177412 | 146592 | 168098 | **ours ×1.45** |
| conc | ops_s | 34804 | 33739 | 35019 | 29935 | tie |
| conc | private_kb | 11100 | 11620 | 7304 | 2768 | quinn-h3 ×4.01 |
| conc | settled_private_kb | 3448 | 3464 | 3964 | 1960 | quinn-h3 ×1.76 |
| conc | threads | 22.00 | 24.00 | 36.00 | 20.00 | quinn-h3 ×1.10 |
| big | cswitch_op | 958 | 684 | 791 | 1194 | msquic-h3 ×1.21 |
| big | cycles_op | 49672116 | 54541889 | 60403269 | 109784616 | **ours ×1.22** |
| big | mb_s | 356 | 403 | 391 | 346 | msquic-h3 ×1.10 |
| big | ops_s | 33.97 | 38.40 | 37.33 | 33.04 | msquic-h3 ×1.10 |
| big | private_kb | 2692 | 3564 | 3632 | 5592 | **ours ×1.35** |
| big | threads | 8.00 | 8.00 | 36.00 | 20.00 | **ours ×2.50** |
| sse | cswitch_op | 0.00 | 0.00 | 0.00 | 0.01 | msquic-h3 ×1.35 |
| sse | cycles_op | 300 | 385 | 354 | 537 | **ours ×1.18** |
| sse | ops_s | 9498300 | 6217011 | 6143601 | 8410287 | **ours ×1.13** |
| sse | private_kb | 1360 | 1924 | 2564 | 3584 | **ours ×1.89** |
| sse | threads | 7.00 | 7.00 | 36.00 | 20.00 | **ours ×2.86** |
| handshake | cswitch_op | 21.98 | 22.36 | 33.51 | 17.82 | quinn-h3 ×1.23 |
| handshake | cycles_op | 1719851 | 1697997 | 2457221 | 2332821 | **ours ×1.36** |
| handshake | ops_s | 412 | 409 | 386 | 910 | quinn-h3 ×2.21 |
| handshake | p50_lat_us | 2343 | 2333 | 2386 | 985 | quinn-h3 ×2.38 |
| handshake | p99_lat_us | 3612 | 4086 | 6830 | 4143 | **ours ×1.15** |
| handshake | private_kb | 1320 | 1280 | 17568 | 7848 | **ours ×5.95** |
| handshake | threads | 9.00 | 9.00 | 36.00 | 19.00 | **ours ×2.11** |
| loss_conc | cswitch_op | 1.38 | – | 2.61 | 1.75 | **ours ×1.27** |
| loss_conc | cycles_op | 85410 | – | 112572 | 129754 | **ours ×1.32** |
| loss_conc | ops_s | 28225 | – | 37702 | 26868 | msquic-h3 ×1.34 |
| loss_conc | private_kb | 11200 | – | 8412 | 2816 | quinn-h3 ×3.98 |
| loss_conc | settled_private_kb | 6268 | – | 4704 | 2004 | quinn-h3 ×3.13 |
| loss_conc | threads | 22.00 | – | 36.00 | 20.00 | quinn-h3 ×1.10 |
| loss_big | cswitch_op | 13276 | 13425 | 10761 | 6782 | quinn-h3 ×1.96 |
| loss_big | cycles_op | 387460193 | 370044724 | 413063430 | 433391660 | **ours ×1.07** |
| loss_big | mb_s | 29.70 | 33.38 | 26.84 | 35.77 | quinn-h3 ×1.20 |
| loss_big | ops_s | 2.83 | 3.18 | 2.56 | 3.41 | quinn-h3 ×1.20 |
| loss_big | private_kb | 3156 | 2632 | 3164 | 1868 | quinn-h3 ×1.69 |
| loss_big | threads | 8.00 | 8.00 | 36.00 | 19.00 | **ours ×2.38** |
| rebind_big | cswitch_op | 13323 | 13652 | 13579 | 9902 | quinn-h3 ×1.35 |
| rebind_big | cycles_op | 352057692 | 375785753 | 397224551 | 430188475 | **ours ×1.13** |
| rebind_big | mb_s | 50.23 | 46.00 | 32.47 | 43.48 | **ours ×1.16** |
| rebind_big | ops_s | 4.79 | 4.39 | 3.10 | 4.15 | **ours ×1.16** |
| rebind_big | private_kb | 2552 | 2668 | 3332 | 2236 | quinn-h3 ×1.14 |
| rebind_big | threads | 8.00 | 8.00 | 36.00 | 20.00 | **ours ×2.50** |

Commit 6d3f821 against the previous native build (55d6114, `@55d6114`),
paired and interleaved, 7 runs (median), MsQuic and quinn in the same run.
This run's machine was slower than the table above (MsQuic seq 225k vs 178k
cycles/op): compare within the table. `@55d6114` has no `loss_conc` row:
it wedged (120 s child timeout; reproduced alone in 2 of 16 runs, the new
build in 0 of 34). Per-change pairs (5 runs each, previous commit as base):
delayed ACK for a stream-ending packet: seq 129k -> 106k cycles/op; one
flusher sending outside the lock: 64-way 177k -> 97k, 2% loss 64-way 142k ->
92k; URO: 10 MB cycles/op -14%, 536 -> 642 MB/s. `big` is noisy in this
run (± on mb_s); its context switches/op rose (684 -> 958) while
cycles/op fell 9%.

## HTTP/2 vs HTTP/3 by stack (2026-11-21)

The 2x2 matrix {WinHTTP, Winsock} x {HTTP/2, HTTP/3}, HTTP/1.1 as reference,
one server (`bench-h3-server`: hyper h1 / h2 on TCP, quinn + h3 on UDP, same
port), one machine, one binary per stack: `bench-net-proto` from `netvar/`
at net opt-level 3, WinHTTP build and `winsock-transport` build, at commit
0e151bf (integ + the two net fixes below). 9 runs per cell, every column run
next to an A/A twin (`BENCH_BASE` = a copy of the same binaries), columns
interleaved and alternated per run, three chunks (`cold,seq,conc,burst` /
`up1m,up10m,big,sse` / `handshake,loss_conc,loss_big`) under the bench lock.
Medians; "x" ratios are medians of per-run paired ratios (same run index).

    BENCH_PREBUILT=1 BENCH_RUNS=9 BENCH_BASE=<copy> BENCH_RAW=raw.tsv \
    BENCH_H3_NET_BIN=bench-net-proto-winhttp \
    BENCH_ONLY=h3,<scenarios>,net-h3,net-h2,net-h1,native-h3,native-h2,native-h1 \
    target/release/bench

New in this round: `burst` (40 rounds of 64 concurrent GETs, 50 ms idle
between), `up1m` / `up10m` (sequential POSTs of 1 MiB / 10 MiB to `/upload`,
which answers the byte count), connections counted at the server per run
(`tcp_conns` / `quic_conns`), `peak_commit_kb` (peak private commit).

**Noise floor** (A/A twin, cycles/op, `resolves` = 2 SE of the median
ratio): handshake ±1-7%, big / loss_big / up1m ±3-10%, seq / burst / sse
±6-19%, conc ±5-23% (one cell ±26%); every A/A median ratio is within
0.89-1.11. Differences below are called only where they exceed both the
paired `resolves` and the A/A floor of the cells involved; `~` = not
resolved.

### Matrix

WinHTTP = `net` default build (WinHTTP for h1 / h2 / h3); Winsock = `net`
with `winsock-transport` (own h1 / h2 over SChannel, own QUIC + HTTP/3).
Winsock h3 uploads, h1 / h2 handshake tails and the h2 cold start changed
since: see [the follow-up round](#winsock-follow-up-round-2026-11-21-later-targets-1-3-and-6).

| scenario | metric | WinHTTP h1 | WinHTTP h2 | WinHTTP h3 | Winsock h1 | Winsock h2 | Winsock h3 |
|---|---|---:|---:|---:|---:|---:|---:|
| cold (1 GET incl. handshake) | ms from `main` | 24.0 | 25.0 | 29.7 | 8.7 | 8.1 | **7.0** |
| seq (10k keep-alive GETs) | cycles/op | 332k | 434k | 374k | 163k | 149k | **122k** |
| | p50 / p99 µs | 113 / 357 | 153 / 464 | 209 / 402 | 79 / 322 | 95 / 454 | **73** / 388 |
| | req/s | 7.5k | 5.9k | 4.6k | **10.2k** | 8.3k | 9.4k |
| | cswitch/op | 2.0 | 5.0 | 4.1 | 4.0 | 4.0 | 4.1 |
| | private KB | 3,904 | 4,224 | 3,744 | 1,444 | 1,396 | **1,324** |
| conc (64-way, cold pool) | cycles/op | 349k | 346k | 532k | 123k | 101k | **80k** |
| | req/s | 23.6k | 35.0k | 19.4k | 20.6k | **35.6k** | 27.1k |
| | cswitch/op | 2.0 | 2.0 | 5.6 | 1.65 | **1.13** | 1.35 |
| | peak commit / settled KB | 44,944 / 26,604 | 96,784 / 30,384 | 62,308 / 28,416 | **10,296** / 5,320 | 13,528 / **4,140** | 11,764 / 6,196 |
| | connections | 64 TCP | 60 TCP | 58 QUIC | 64 TCP | 31 TCP | **1 QUIC** |
| burst (40 x 64-way, 50 ms gaps) | cycles/op | 715k | 648k | 883k | 332k | **167k** | 200k |
| | round p50 / p99 ms | 6.8 / 18.6 | 8.2 / 16.6 | 10.6 / 15.9 | 5.8 / 12.8 | **3.2 / 11.4** | 4.4 / 12.6 |
| | cswitch/op | 1.45 | 1.52 | 5.67 | 2.95 | **1.95** | 3.09 |
| | peak commit / settled KB | 10,496 / 6,468 | 13,080 / 4,048 | 8,456 / 3,940 | 5,328 / 2,776 | 3,504 / **1,404** | **3,464** / 1,440 |
| | connections | 64 TCP | 1 TCP | 1 QUIC | 53 TCP | 1 TCP | 1 QUIC |
| big (10 x 10 MiB down) | cycles/op | 42.5M | 66.6M | 43.2M | **17.6M** | 44.9M | 44.8M |
| | MB/s | 495 | 351 | 416 | **719** | 196 | 531 |
| | cswitch/op | 572 | 1,528 | 1,020 | **433** | 1,901 | 806 |
| | peak commit KB | 4,632 | 5,136 | 4,328 | **2,692** | 4,084 | 4,844 |
| up1m (50 x 1 MiB POST) | cycles/op | **1.36M** | 2.52M | 2.80M | 1.41M | 1.44M | 14.2M |
| | MB/s | 991 | 1,026 | 5.8 | 646 | **1,526** | 247 |
| | p50 / p99 µs | 799 / 1,629 | 1,000 / 1,365 | 48,718 / 586,541 | **586** / 15,423 | 655 / **933** | 3,984 / 6,618 |
| | cswitch/op | **2.0** | 25 | 16 | 4.7 | 12 | 171 |
| up10m (10 x 10 MiB POST) | cycles/op | **16.6M** | 20.9M | 22.3M | 22.5M | 19.1M | 125M |
| | MB/s | 549 | **791** | 4.6 | 449 | 457 | 230 |
| | p50 / p99 ms | 18.9 / 28.8 | 10.6 / **21.6** | 2,175 / 3,426 | 20.7 / 36.3 | **8.2** / 49.5 | 41.8 / 53.1 |
| | peak commit KB | 35,288 | 15,624 | 14,248 | **12,928** | 12,876 | 33,972 |
| sse (100k events, 2.9 MB) | cycles/event | 220 | 254 | 231 | **164** | 179 | 259 |
| | Mevents/s | **22.7** | 14.7 | 12.8 | 17.2 | 21.1 | 10.5 |
| | private KB | 2,968 | 3,260 | 2,992 | **1,284** | 1,508 | 1,384 |
| handshake (200 GETs, new conn each) | cycles/op | 3.18M | 3.60M | 2.33M | **1.36M** | 1.71M | 1.71M |
| | p50 / p99 µs | 2,607 / 3,257 | 2,693 / 3,671 | 5,315 / 10,365 | **2,002** / 21,003 | 2,037 / 22,824 | 2,350 / **3,227** |
| | handshakes/s | 377 | 362 | 187 | 397 | 347 | **415** |
| | cswitch/op | **11.0** | 20.0 | 12.9 | 25.8 | 30.7 | 22.4 |
| loss_conc (64-way, 2% UDP loss) | cycles/op | | 331k | 493k | | 99k | **73k** |
| | req/s | | **43.1k** | 13.7k | | 35.0k | 22.5k |
| | connections | | 64 TCP | 64 QUIC | | 60 TCP | 1 QUIC |
| loss_big (10 MiB, 2% UDP loss) | MB/s | | 164 | 29.8 | | 173 | 35.5 |
| | cycles/op | | 97M | 303M | | 55.6M | 337M |

`loss_*`: the relay drops UDP only; its TCP path is lossless (§7 of
`docs/DECISIONS.md`), so the h2 cells there are a no-loss reference, not an
h2-vs-h3-under-loss result.

### Paired ratios (cycles/op unless noted; range = per-run min..max)

| scenario | Winsock / WinHTTP, h2 | Winsock / WinHTTP, h3 | WinHTTP h3 / h2 | Winsock h3 / h2 |
|---|---:|---:|---:|---:|
| cold (ms) | 0.32 (0.26..0.45) ±9% | 0.24 (0.15..0.31) ±6% | 1.20 ±10% | 0.85 ±13% ~ |
| seq | 0.28 ±14% | 0.34 ±42% | 0.84 ±22% ~ | 1.02 ±16% ~ |
| seq p50 latency | 0.45 ±34% | 0.36 ±39% | 1.36 ±18% | 1.19 ±6% |
| conc | 0.30 ±5% | 0.16 ±12% | 1.53 ±11% | 0.86 ±16% ~ |
| burst | 0.26 ±4% | 0.23 ±4% | 1.40 ±10% | 1.13 ±9% |
| burst round p50 | 0.40 ±7% | 0.43 ±11% | 1.32 ±15% | 1.27 ±14% |
| big | 0.65 ±14% | 1.10 ±6% ~ | 0.63 ±4% | 1.01 ±13% ~ |
| up1m | 0.58 ±4% | 5.1 ±15% | 1.11 ±21% ~ | 9.4 ±4% |
| up10m | 0.80 ±24% ~ | 6.4 ±32% | 0.94 ±36% ~ | 7.2 ±15% |
| sse | 0.73 ±5% | 1.12 ±3% | 0.89 ±3% | 1.43 ±19% |
| handshake | 0.47 ±3% | 0.72 ±4% | 0.64 ±1% | 0.99 ±4% ~ |
| handshake p50 | 0.76 ±1% | 0.44 ±1% | 1.96 ±1% | 1.15 ±2% |
| loss_conc | 0.27 ±16% | 0.15 ±10% | 1.46 ±4% | 0.74 ±13% |

### Where each wins, and why

- **Winsock beats WinHTTP on every request / response, concurrency,
  handshake and memory cell, on both protocols**: 0.16-0.47x the cycles,
  0.24-0.32x the cold first-request time, a third to a seventh of the
  private memory, settled memory after a 64-way burst 4-6 MB vs 27-30 MB.
  Exceptions: h3 uploads (5-6x WinHTTP h3's cycles, though WinHTTP h3 moves
  40x fewer bytes per second), h3 SSE (1.12x), and 10 MB transfers where
  h1 / h2 / h3 downloads and h1 / h2 uploads are within noise or mixed
  (Winsock h1 is the fastest download of all: 719 MB/s at 17.6M cycles;
  Winsock h2 the fastest 1 MiB upload: 1,526 MB/s).
- **WinHTTP's HTTP/3 is worse than its HTTP/2 almost everywhere**: 1.5x the
  cycles and 2.8x the context switches at 64-way (58 QUIC connections: it
  does not multiplex), 1.4x / 3.7x in bursts, handshake p50 2x, and its
  uploads are broken for practical purposes: 5.8 MB/s at 1 MiB, 4.6 MB/s
  at 10 MiB, p99 0.6 s / 3.4 s, with low CPU (the stack waits, not works).
  It is cheaper only on handshakes (0.64x cycles: no TCP) and 10 MB
  downloads (0.63x). WinHTTP's h2 did not multiplex a cold 64-way start
  either (60 TCP connections); with a warm connection (`burst`) it did (1).
- **Winsock h3 vs h2** is a wash on CPU for request / response
  (seq 1.02, conc 0.86, handshake 0.99, all inside noise), wins cold
  64-way on connections (1 QUIC vs 31 TCP: the h2 path dials one
  connection per waiting request until the first one's ALPN is known) and
  memory under loss, wins first-request time a little (7.0 vs 8.1 ms, not
  resolved), and loses where packets dominate: SSE 1.43x cycles/event and
  half the event rate, warm bursts 1.13x cycles and 1.27x round latency
  (cswitch 3.1 vs 2.0), and uploads by far: 9.4x the cycles at 1 MiB, 7.2x
  at 10 MiB, 171 / 391 context switches per POST: every ~1.2 KB packet is
  its own AEAD, its own `WSASendTo` and, under the window, its own wake
  (there is no UDP send offload yet). 10 MiB h3 uploads also peak at 34 MB
  commit (the body is copied into the request's frame buffer, then into
  the stream's send ring).
- **TCP handshake tail on Winsock**: h1 / h2 handshake p99 21-23 ms vs
  3.2-3.7 ms for Winsock h3 and for WinHTTP: something on the Winsock TCP
  connect path (not seen with QUIC's connected UDP socket) has a ~20 ms
  outlier in the slowest 1-2% of connects.

### Bugs found (fixed on this branch, separate commits)

- `013d582` QUIC: the stream send buffer was a `Vec` and every ACK drained
  the acknowledged prefix from its front, moving everything still queued:
  a 10 MiB POST over own h3 ran at 4 MB/s and 7.6 G cycles; now a
  `VecDeque` (240 MB/s, 172 M cycles in the same probe).
- `59d557d` h2 / h3 body flow control: the driver registered in the body's
  `Flow` once, as an `AtomicWaker`, whose first wake consumes the
  registration; the second pause / resume of a fast consumer then woke
  nobody and an h2 body sat on an exhausted stream window until the 30 s
  stall probe (SSE over Winsock h2: 30 s in 9 of 14 runs before, 13-18 ms
  in 8 of 8 after). h3 had the same hole (data waited in QUIC's window for
  the next packet or timer).

### Binary size

| build | harness.exe (release, stable) |
|---|---:|
| default (WinHTTP: h1 / h2 / h3 all in `winhttp.dll`) | 524,800 B |
| `--features winsock` (own h1 / h2 / h3) | 915,968 B (+391,168) |

What each protocol costs inside the Winsock build (cargo-bloat, symbols of
an unstripped build of the same code; inlined code counts toward its
caller, so these are lower bounds, and there is no cfg to compile HTTP/3
out): own QUIC + HTTP/3 122.1 KB of functions (h3 layer 61.0 KB,
connection 45.8 KB, TLS glue 5.7 KB, BCrypt packet protection 3.9 KB,
QPACK 3.1 KB, packet codec 2.2 KB), matching the +125 KB measured when it
landed (a241b52); HTTP/2 + HPACK 44.6 KB; HTTP/1.1 framing 4.5 KB; the
TCP SChannel record glue 6.5 KB; all of net 376 KB. The two fixes above
cost +1,024 B. In the default build the protocols cost 0 bytes: HTTP/3 is
an `ENABLE_HTTP_PROTOCOL` flag.

### Implications

- **Default stack**: the matrix strengthens the case for Winsock
  (`docs/DECISIONS.md` §3); it costs 391 KB and needs the §3 gates, not
  more performance work. HTTP/3 uploads are the one place it is worse
  than WinHTTP h2, and that is our missing send offload (below).
- **Protocol preference**: on WinHTTP, never prefer h3 (no multiplexing,
  2x handshake latency, uploads at 5 MB/s): keep it to h2, and do not race
  h3 there. On Winsock, h3 is not a CPU win for request / response and is
  a loss for streams and uploads until the send path is batched, so the
  default stays h2 with h3 opt-in / Alt-Svc: racing h3 against TCP
  (happy-eyeballs) is safe to keep, since a raced h3 connection that wins
  costs no more for the agent's typical turn (one ~100 KB POST, then SSE)
  than a few hundred µs of CPU, and it brings the cold 64-way coalescing
  (1 connection) and the loss / NAT-rebinding behaviour measured above.
  Preferring h3 outright should wait for the send path; TCP-under-loss is
  still unmeasured here.

### Follow-up targets, with expected gains

1. **QUIC send batching + UDP send offload (USO, `UDP_SEND_MSG_SIZE`)**:
   coalesce the datagrams one flush builds into one `WSASendMsg` (one
   syscall, one wake per window instead of per packet). up10m h3 is ~12
   cycles/byte vs ~1.9 for h2: expect 125M -> ~35-45M cycles, 230 ->
   600+ MB/s, cswitch 391 -> under 100 per POST; SSE / burst h3 gain a
   little (their ACK traffic batches too).
2. **h3 request body without the two copies** (`open` copies the body
   into the frame `Vec`, `write` copies that into the send ring): keep the
   body as `Bytes` and frame around it. up10m peak commit 34 -> ~13 MB (h2's),
   a few % cycles.
3. **h2 dial coalescing on Winsock**: a cold 64-way start opens 31-64 TCP +
   TLS connections (60 under the loss relay), h3 opens 1; wait for the
   in-flight dial to an origin whose ALPN may be h2. Expect conc h2 cycles
   101k -> ~75k (h3's 80k is the reference), settled memory -2 MB, 30-60
   fewer handshakes per cold burst.
4. **Winsock h2 downloads**: 196 MB/s and 1,901 cswitch/op vs h1's 719 MB/s
   and 433: the 1 MiB stream window re-granted at 1/4 against the 256 KiB
   consumer pause makes many pause / resume rounds. A larger stream window
   (4-8 MiB, connection 16 MiB) re-granted at 1/2: expect big h2 -> 600+
   MB/s, 45M -> ~20M cycles.
5. **h3 streaming receive cost** (SSE 259 vs 179 cycles/event, burst round
   p50 4.4 vs 3.2 ms): per-datagram decrypt and ACK frequency while a
   stream arrives; target -20-30% to reach h2.
6. **Winsock TCP connect tail** (handshake p99 21-23 ms vs 3.2 ms for h3):
   find the ~20 ms outlier (connect path, credential / session cache);
   target p99 ~4 ms.

## WinHTTP HTTP/3 dial coalescing (2026-11-21)

The matrix above reads WinHTTP's 58 QUIC connections at a cold 64-way
start as "does not multiplex". It does, onto a connection that exists:
with one request first (`bench-whprobe ... conc 640 64 h3,warm`), the same
64 share 1 connection. The 58 are a cold-start race: each request that
starts before any connection exists dials its own. `net` (default build)
now holds HTTP/3 requests to a cold origin until the first one (the pilot)
has written its head, then sends them onto its connection
(`crates/net/src/platform/windows/dial.rs`). Once the origin is warm,
requests go at once with no per-request bookkeeping, until one opens a
connection itself (`CONNECTED_TO_SERVER`), which makes the origin cold again.

HTTP/2 is not gated. A first version gated it too (one TCP connection
instead of 54-60), and 64-way h2 lost 39% of its req/s at 0.95-1.66x the
cycles/op (35.0k -> 21.3k). WinHTTP serves 64 streams on one TCP
connection slower than it serves 64 connections. That version also
gated every `burst` round behind a pilot, although the connection was
warm (round p50 h2 3.5 -> 6.5 ms, h3 7.6 -> 13.0 ms). The warm state
removes that.

Paired against db3e1b6, 5 runs, `cold,seq,conc,burst,up1m,big,handshake`,
`net-h3` / `net-h2` (`bench-net-proto`) with `BENCH_BASE` twins, then an
A/A run (the candidate against a copy of itself) for the noise floor.
The machine was slower in this pair than in the matrix (cold ~54 ms for
every WinHTTP cell, ~30 ms earlier), so compare ratios. Ratio = median
of per-run candidate / base ratios.

| scenario | metric | net-h3 base | net-h3 now | ratio (min..max) | A/A ratio (min..max) |
|---|---|---:|---:|---:|---:|
| conc | QUIC connections | 64 | **1** | 0.02 | 1.00 |
| conc | req/s | 17.4k | **19.8k** | 1.29 (0.73..1.59) | 0.90 (0.89..1.00) |
| conc | cycles/op | 583k | 540k | 0.97 (0.77..1.59) | 1.01 (0.85..1.09) |
| conc | cswitch/op | 5.49 | 5.78 | 1.06 (0.96..1.10) | 1.00 (0.93..1.05) |
| conc | peak commit KB | 59,320 | 57,600 | 0.94 (0.66..1.15) | 1.00 (0.81..1.08) |
| conc | settled private KB | 7,524 | 7,344 | 0.98 (0.72..5.19) | 1.07 (0.31..2.31) |
| burst | round p50 / p99 µs | 6,088 / 10,735 | 6,439 / 10,893 | 1.02 / 1.02 | 1.02 / 1.01 |
| burst | cycles/op | 877k | 838k | 0.95 (0.82..1.16) | 1.04 (0.94..1.35) |
| seq | cycles/op | 369k | 346k | 0.95 (0.84..1.15) | 1.16 (0.76..1.37) |
| seq | p50 / p99 µs | 191 / 552 | 188 / 505 | 0.98 / 1.00 | 1.28 / 1.02 |
| handshake | p50 µs | 10,283 | 10,659 | 1.02 (0.98..1.06) | 0.96 (0.92..1.00) |
| handshake | cycles/op | 4.41M | 4.70M | 1.00 (0.92..1.18) | 0.93 (0.85..0.96) |
| big | MB/s | 299 | 318 | 1.06 (0.71..1.16) | 0.92 (0.82..1.69) |
| up1m | MB/s | 94 | 62 | 1.15 (0.44..1.78) | 0.99 (0.83..1.16) |
| cold | ms from `main` | 54.4 | 49.5 | 0.97 (0.71..3.29) | 1.00 (0.84..1.51) |

`net-h2` (ungated, its code path unchanged but for one `req.h3` test):
every ratio is inside its A/A range. The largest is seq cycles/op at 1.06
(0.96..1.08), against an A/A range of 0.94..1.11. `up1m` h2, which read
356 vs 781 MB/s under the first gate, reads 364 vs 207 MB/s now, and its
own A/A ratio is 0.46. 1 MiB uploads swing ±80% between runs on this
machine. That is noise, not a regression.

`settled_private_kb` after a 64-way start is bimodal, with or without the
gate: ~7 MB, or 35-50 MB when the 2 s settle ends before the segment heap
decommits (base 49,956 in one run, the gated build 34-42 MB in three of
five in the first pair). It does not follow the connection count.

Size: harness.exe default build 500,224 B without the gate. The first
version cost 9,216 B (cargo-bloat: the gate inlined into `transfer::start`
+1.8 KB, the callback +1.5 KB, the session's drop of held requests
+1.3 KB, `open_dial` +1.2 KB, `Dials::ended` +1.0 KB, the restart loop
+0.7 KB). That version held each waiting request as its `Prepared`
request and started it again on release. The current one costs 4,608 B
(504,832 B; +4.7 KB of functions). A waiting request is now opened like
any other (handle, callback, context) and only its `WinHttpSendRequest`
waits: the dial holds `Arc<Transfer>`s, and release is
`Transfer::send`. The pilot / warm role is two bits of the transfer's
flags. Origins are a 64-bit FNV key instead of owned host strings, in
one list for dialing, warm and serial origins. Paired against the first
version (5 runs + A/A, every scenario above, net-h3 / net-h2): no regression
outside its A/A range (the machine was loaded: conc h3 7.9k req/s against
19.8k above, so this pair resolves only large changes). A waiting request's connect deadline starts when
it is sent, as before. The Winsock build compiles none of it.

What is left between WinHTTP h3 and ours (native-h3, same pair) is per-request cost
inside WinHTTP and msquic.sys, not connections: 64-way 540k vs 90k
cycles/op on one connection each (plus ~150k vs ~10k/op in the System
process: `kcycles_op`), sequential 346k vs 124k, handshake p50 10.7 vs
4.0 ms, cold 49.5 vs 13.5 ms. The earlier 5 MB/s h3 upload was the
benchmark server's 64 KiB UDP receive buffer (330de93), not WinHTTP.

### Winsock follow-up round (2026-11-21, later): targets 1-3 and 6

Paired runs, `bench-net-proto-winsock` from the round's commits against the
same binary from main before it, 7 runs (`BENCH_BASE` twin), Winsock columns
only, same server binary for both sides. Ratio = cand / base of medians;
± = the paired `resolves` (2 SE). These replace the Winsock cells of the
matrix above for the rows they name.

| scenario | metric | Winsock before | after | ratio |
|---|---|---:|---:|---:|
| up10m h3 | cycles/op | 122M | **39.6M** | 0.325 ±4% |
| | peak commit KB | 35,216 | **13,160** | 0.374 ±3% |
| | private KB | 13,408 | 11,692 | 0.87 ±7% |
| | cswitch/op | 573 | 453 | 0.79 ±24% ~ |
| up1m h3 | cycles/op | 13.8M | **4.90M** | 0.356 ±32% |
| | MB/s | 171 | 217 | 1.26 ±24% |
| | p50 µs | 5,595 | 4,663 | 0.83 ±17% |
| | peak commit KB | 15,024 | 13,152 | 0.875 ±8% |
| handshake h1 | p99 µs | 25,872 | **5,655** | 0.22 ±36% |
| handshake h2 | p99 µs | 27,249 | **6,630** | 0.24 ±5% |
| conc h2 | TCP connections | 14 (31 in the matrix) | **1** | 0.07 |
| | private KB | 11,776 | 10,952 | 0.93 ±5% |
| | cycles/op | 95.5k | 90.9k | 0.95 ±11% ~ |
| seq, burst, big, sse, cold (h1 / h2 / h3) | all | | | `~` |

h3 upload throughput in that run was still capped by the server: its UDP
sockets had the 64 KiB default receive buffer (fixed in `e56f5b4`). With
8 MiB buffers and 16 / 32 MiB quinn windows the same client uploads 10 MiB
at 280 MB/s (5 runs, ±32%) and single probes reach 620-720 MB/s at
31-40M cycles; WinHTTP-matrix figures for h3 uploads predate both fixes.

What changed, one commit each:

- **Send queue holds the caller's `Bytes`** (`quic/conn.rs` `TxQueue`): a
  request body is queued as the caller's buffer behind its HEADERS frame,
  copied only into packets; acknowledged prefixes drop or trim front
  buffers. The two copies (frame `Vec`, then a doubling `VecDeque<u8>`)
  were the 34 MB peak.
- **UDP send offload** (`quic/udp.rs`, `h3.rs` `send_all`): where
  `UDP_SEND_MSG_SIZE` is readable on the socket, each run of equal-size
  datagrams of a flush (and one shorter one closing it), up to 65,000
  bytes, is one `WSASendMsg` with the segment size as control data; else,
  or if a send refuses it, one send per datagram. A WPR profile of the
  upload afterwards: AEAD ~2% of samples, the send syscall (which on
  loopback includes the receiver's path) most of the rest; the client
  mostly waits. A cap of 16 segments per send left the loss count
  unchanged (34-82 vs 33-56 loss events per 10 x 10 MiB) and was not kept:
  the losses were the server's 64 KiB receive buffer, not burst size.
- **h2 dial coalescing** (`native/pool.rs`): until an origin is known to
  answer HTTP/1.1, its first h2-offering dial holds the claim and the
  requests behind it wait for its ALPN answer; HTTP/1.1 marks the origin
  so every request (now and later) dials its own.
- **TCP connect tail** (`native/tcp.rs`): the connect's
  `getsockopt(SO_ERROR)` blocked 11-25 ms in 1-8% of fresh loopback
  connects (400-connect probe: readiness after 2-20 µs, `select` and
  `WSAPoll` writable at once, then `SO_ERROR` 15 ms; raw .NET
  connects to the same server: p99 0.14 ms). The connect now waits on both
  directions: writable alone is success; a failure's error notification
  marks both, so only then is `SO_ERROR` read. Probe p99 20.2 -> 0.24 ms,
  connects over 5 ms 32 -> 1 of 400; the first send after it is fast.
- **HyStart++** (`quic/hystart.rs`, RFC 9406): slow start ends on a growing
  round trip (CSS for 5 rounds, then congestion avoidance) instead of only
  on loss. Loopback up1m / up10m / big / conc / loss_* within noise
  (A/A twin floors: conc ±4%, up1m ±14%, up10m ±11-26%, big ±15%,
  loss_big ±7%); over the new `delay` front (20 ms RTT, 100 MB/s, 10 ms
  tail-drop queue) delay_up10m 31 -> 33 MB/s and delay_big 23 MB/s both
  ways, not resolved: that relay releases ACKs in batches (its threads wake
  per datagram), so a window's worth arrives at once and overflows the
  queue whatever slow start does. Kept on its unit tests and no regression.

Size (harness.exe, release, stable, against main 5fe8fd7+): default
509,440 B, unchanged; `--features winsock` 874,496 -> 877,056 B (+2,560:
send offload, the send queue, HyStart++, the connect change).

Not done this round, with what was measured:

- **h2 download window (target 4)**: unpinned probes of `big` over h2 run
  at 880-905 MB/s, 26-27M cycles, 512-614 cswitch/op, while the bench (its
  children on the fastest core class) measures 180-200 MB/s and ~1,850
  cswitch: the gap is the consumer / driver hand-off under core
  restriction, not the window (unchanged here).
- **h3 SSE (target 5)**: 272 vs 191 cycles/event (h2) in this run; the
  profile at the default scale held too few samples. Open.
- **100-continue**: still one wait per intranet origin at the 100 ms floor
  (`EXPECT_FLOOR`, loopback counts as intranet); the floor guards
  http.sys resetting a body that races its challenge. Open.
- **LiteSpeed**: the live interop's 1 MiB POST to `www.litespeedtech.com`
  over h3 times out with and without send offload (GET is fine). Fixed in
  round 3 below (path reordering, not offload).

## Winsock round 3 (2026-11-21, late): h2 hand-off, h3 receive, QUIC ACKs, LiteSpeed

`bench-net-proto-winsock` from `ws3` against the same binary from main
(8bd824e's `native/` = 16bdfa7's), 7 paired runs per chunk
(`cold,seq,conc,burst` / `up1m,up10m,big,sse` / `handshake,loss_conc,loss_big`),
native h1 / h2 / h3 columns, plus an A/A twin of the second chunk and of
`burst`. A/A floors this round (2 SE of the median ratio, cycles/op):
`big` ±4-15%, `burst` ±6-17%, `up1m` ±11-18%, `up10m` ±13-35%, `sse`
±9-14% (one A/A sse cell read 0.79). Every cell not named below is `~`.

| scenario | metric | before | after | ratio |
|---|---|---:|---:|---:|
| up10m h3 | cswitch/op | 172-232 | **69** | 0.40 ±15% |
| | cycles/op | 84.3M | 67.4M | 0.80 ±13% (runs disagree) |
| up1m h3 | cswitch/op | 26-38 | **11** | 0.43 ±3% |
| sse h3 (`BENCH_SCALE=10`, 9 runs) | cycles/event | 288 | 255 | 0.89 ±10% (runs disagree) |
| sse h2 (same) | cycles/event | 198 | 180 | 0.91 ±7% (runs disagree) |
| LiteSpeed 1 MiB POST over h3 (live) | | timed out (20 s) | **~2 s** | |

(The `up*` rows: the first pair is the full candidate against main, the
"after" figure is the final ACK threshold cap against the first cut, 9
runs; the machine was in its slower state for that run, see below.)

What changed, one commit each:

- **One consumer wake per receive batch** (`reactor.rs` `push_quiet` /
  `wake`, `h2.rs` `Reader::fed`, `h3.rs` `request_items`): h2 woke the
  body's consumer for every 16 KiB DATA frame of a 128 KiB TLS read, h3
  for every DATA piece of a stream read; now once per batch and stream.
  No resolved change on any row (big h2 0.98 ±14%, burst h2 0.92-0.94
  ±5-14%, sse h2 0.91 ±7%): kept as the cheaper hand-off by construction.
- **h3 frame headers parsed in place** (`h3.rs` `Frames`): a header that
  started inside a read made the reader copy the rest of the read and then
  copy the DATA payload out again; DATA is now always a slice of the
  stream's bytes, only a split header (<= 16 B) buffers. sse h3 0.89 ±10%,
  not resolved.
- **Adaptive reordering threshold + undo of a spurious window cut**
  (`quic/conn.rs` `spurious`, `lost_recent`, `undo`): the LiteSpeed POST
  (target 4). Traced with frame / loss logging: its path (RTT ~230 ms)
  reorders 3-7 packets per window; 23 of the 28 packets the fixed
  threshold of 3 declared lost in one POST were acknowledged later, and
  each halved the window (it stayed at 3-15 KB, ~35 KB/s). An ACK covering
  a packet declared lost now raises the 1-RTT packet threshold to the
  reordering it proves (<= 32) and, once every loss of the recovery
  episode is shown late, restores the window from before it. The 1 MiB
  POST finishes in ~2 s; `www.litespeedtech.com` is back in the live
  upload list, which passes for all seven servers. Loopback and loss
  rows `~` (loss_big h3 MB/s read 0.71 ±27% with the runs disagreeing:
  a download, where the client's own loss detection only covers its few
  control packets).
- **ACK_FREQUENCY to servers that take it** (`quic/conn.rs`
  `AckFrequency`, `params.rs` `min_ack_delay`; draft-ietf-quic-ack-frequency,
  quinn advertises it): an ACK every quarter of the congestion window
  (steps of 2^n, at most every 256 packets), the server's own
  `max_ack_delay`, reordering threshold 1. A cap of 32 packets left up10m
  at 162-172 cswitch per POST; 256 takes it to 69 (target < 100) and up1m
  to 11. Of the public servers in the interop list none was checked for
  `min_ack_delay`; without it nothing is sent.

**h2 `big` "pinned vs unpinned" (target 1) is not a hand-off problem.**
Per-run values show two states of the machine, not of the client: in
every chunk the first 3-4 runs of `big` reach 1,050-1,250 MB/s at
550-660 cswitch/op (h2) and the later ones 150-320 MB/s at 1,200-1,900,
for base and candidate alike and for every client: native h1 1,100-1,860
-> 410-630, native h3 570-710 -> 250-480, and reqwest's h2 (hyper + rustls)
490-690 -> 170-260 in a separate 9-run check. The bench pins its children
to P-cores in both states; the earlier unpinned probes were short runs on
an idle machine. h2 drops furthest in the slow state (its h2 server side
costs most), but so does reqwest's. Not fixed in the client; the slow
state (a laptop under sustained load) is what the `±` of `big` / `up*`
cells reflects.

**h3 SSE (target 2)** stays open: 255 vs 180 cycles/event (h2) at
`BENCH_SCALE=10`. A WPR profile of it could not be taken this round
(`wpr -start CPU` failed with 0xc00ce508 on the elevated runner).

Size (harness.exe, release, stable, against origin/main d6b137d): default
508,416 B, unchanged; `--features winsock` 880,128 -> 883,712 B (+3,584
for the four commits together).

## WinHTTP: per-process options, and a fair TLS comparison (2026-11-21)

**The comparison was unfair to WinHTTP.** Every `bench-net-proto` run uses
`accept_invalid_certs`. The Winsock stack then skips verification
(`Verify::Skip`, no `CertGetCertificateChain`). WinHTTP only ignored the
errors, so it still built the chain of the bench server's self-signed
certificate. The first build in a process loads the chain engine.
`REQUEST_TIMES` (bench-whprobe, first request of a process, h1) puts ~10 ms
between TLS leg 2's end and the connection being acquired. With
`WINHTTP_OPTION_DISABLE_CERT_CHAIN_BUILDING` on the session, that gap is gone.
`net` now sets it, in that mode only (b666b8f). The production build never
skips verification (`accepts_invalid_certs` is `cfg(test / net_test_tls)`), and
with a real certificate WinHTTP must build the chain, as our `Verify::Os` does.

Paired: the candidate against the same tree without the option, `netvar`
builds, 7 runs, then an A/A (the candidate against a copy of itself). The
`native-*` binary is identical in both arms, so its column is a second A/A.

| scenario | metric | net-h1 | net-h2 | net-h3 | native-h1 | native-h2 | native-h3 |
|---|---|---:|---:|---:|---:|---:|---:|
| cold | ms from `main`, before | 24.2 | 26.6 | 33.2 | | | |
| | now | 17.0 (x0.68) | 16.4 (x0.64) | 21.8 (x0.70) | 10.3 | 11.3 | **7.1** |
| handshake | cycles/op, before | 3.31M | 3.97M | 2.77M | | | |
| | now | 2.10M (x0.60) | 2.33M (x0.59) | 1.39M (x0.41) | **1.42M** | 1.65M | 1.92M |
| | + System process (msquic.sys) cycles/op, now | 1.0M | 0.8M | 7.4M | 1.1M | 0.7M | 0.7M |
| | p50 µs, before | 2,638 | 2,714 | 7,453 | | | |
| | now | 2,227 (x0.85) | 2,287 (x0.84) | 8,301 (x0.99) | **2,031** | 2,041 | 2,413 |
| | peak commit KB | 3,184 (x0.73) | 3,564 (x0.77) | 2,972 (x0.71) | 2,648 | 2,732 | 2,748 |
| conc | cycles/op, now | 382k (x0.93) | 365k (x1.01) | 519k (x0.96) | 144k | 93k | **86k** |
| | req/s | 18.9k | 32.4k | 22.2k | 21.6k | **33.9k** | 24.3k |
| | threads | 33 (48 before) | 38 (54 before) | 35 | **20** | 24 | 22 |
| | peak commit MB | 37.0 | 84.6 | 60.3 | **10.8** | 11.7 | 12.1 |

A/A ratios for the rows that moved: cold 0.89-1.17 (per run 0.53..2.64), handshake
cycles 0.97-1.01, handshake p50 0.98-1.01, peak commit 0.99-1.02. The `native-*` arms
stay at 0.97-1.06, except in conc (0.86-1.10). In conc the before and now columns
overlap (the 64 connections already exist after the first few handshakes).
Before this change, a 64-way h1 / h2 start also held 15-16 more threads: the chain
builds.

So the fair gap is smaller, but it is still there. A WinHTTP process's first request
takes 16-22 ms against 7-11 ms for ours. h1 / h2 handshakes cost 1.4-1.5x ours in
cycles, and their p50 is 10-12% above ours. h3 handshakes cost ~8.8M cycles in total
(1.4M in the process + 7.4M in the System process) against 2.6M, at 3.4x the p50.
Steady-state per-request cost is unchanged: 64-way 2.6-6x ours.

### Where WinHTTP's time goes (`REQUEST_TIMES`, `bench-whprobe`)

The probe now prints `WINHTTP_OPTION_REQUEST_TIMES`. `cTimes` must be 36 on
input (0 fails with 87). It prints the per-phase first / p50 / p99, the
median offset of every entry from `SendRequestStart`, the msquic
`QUIC_STATISTICS` handshake timing, and `QUIC_STREAM_STATS`. All numbers
below are with the chain build off.

- **Cold first request** (fresh process, NO_PROXY): `ProxyDetection` takes
  0.8-4.7 ms on the first request even without a proxy; later requests skip it.
  TCP connect takes 0.2 ms. TLS leg 1 takes 1.0 ms and leg 2 takes 2-3 ms; both
  drop to ~1.0 / 0.35 ms on later connections in the same process. h3:
  `ConnectionEstablishment` takes 13 ms for the first connection in a process,
  and p50 7.2 ms for later ones (`?close`, a new connection per request).
- **64 h2 streams on one connection are slower than 64 connections**
  because WinHTTP serializes request heads per connection. At 64-way on one
  connection, `SendRequestStart` -> `SendRequestHeadersCompressionStart` waits
  p50 664 µs (sequential: 2 µs). The send phase is p50 703 / p99 1,449 µs,
  against 23 / 50 µs sequential. `StreamWait` stays 0: this is not a stream
  limit (the server allows 1024). Receives do not queue (48 µs). HPACK
  encoding and the write path take one request at a time.
- **h3 handshake.** Over TCP, connect + TLS on a warm process take p50 1.8 ms.
  Over QUIC, the whole handshake sits inside `ConnectionEstablishment`: p50
  7.2 ms. msquic's `QUIC_STATISTICS` puts ~4.3 ms between the connection's
  start and the server's first flight (`InitialFlightEnd`, in 100 ns units)
  on a 0.25 ms RTT loopback. The client spends that time before or while
  sending its ClientHello in kernel mode. The remaining ~3 ms is http.sys /
  webio setup around it. TLS resumption works (`ResumptionSucceeded` = 1 from
  the second connection on), but it saves nothing measurable.

### Per-process options tried (none kept)

All paired against the chain-build build above, 5 runs, each with an A/A.
"Within A/A" means inside the A/A min..max. Options were set on the session
before its first `WinHttpConnect`: `DISABLE_GLOBAL_POOLING`,
`USE_SESSION_SCH_CRED` and `USE_LOOKASIDE` fail with an error once a connect
handle exists.

- **One batch:** resolve timeout 0 (as .NET does), `USE_SESSION_SCH_CRED`
  (196), `DISABLE_GLOBAL_POOLING` (195), `HTTP2_RECEIVE_WINDOW` (183;
  8 MiB / 4 MiB update), `USE_LOOKASIDE` (203). Mixed. conc h2 rose to
  x1.22 req/s, x0.83 cycles, but with settled memory x1.27 and peak commit
  x1.10. burst h1 got worse: cycles x1.19, settled x1.20, p99 x1.9. conc h3
  req/s fell to x0.75. Everything else stayed within A/A. Rejected.
- **`HTTP2_RECEIVE_WINDOW` alone** (h2): `big` MB/s x0.94 (A/A 0.83).
  conc req/s x1.28 (0.79..1.42), but peak commit x1.18 (1.01..1.34) every
  run. No download gain; a memory cost. Rejected.
- **`WORKER_THREAD_COUNT` = 4** (NULL handle, before `WinHttpOpen`): threads
  stay at 32-40 at 64-way, and every metric stays within A/A. The modern
  thread pool ignores it.
- **`HeapSetInformation(NULL, HeapOptimizeResources)`** right after a
  burst: it succeeds and costs 0.3-1.4 ms. Private bytes right after: conc
  h2 ~72 -> 65 MB. Settled private 2 s later: no lower (h3 x1.18, h1 / h2
  within A/A). What the segment heap keeps after a WinHTTP burst is not its
  cache. Rejected.
- **Legacy NT heap** (manifest without `heapType`), against the segment
  heap:

  | | 64-way peak commit | 64-way settled | seq private | burst settled | burst peak |
  |---|---:|---:|---:|---:|---:|
  | h1 | 41.0 -> 13.5 MB | 28.1 -> 10.0 MB | x0.70 | x1.54 | x1.18 |
  | h2 | 87.8 -> 22.8 MB | 28.3 -> 12.1 MB | x0.70 | x1.81 | x1.12 |
  | h3 | 56.3 -> 11.0 MB | 34.8 -> 7.7 MB | x0.78 | x1.70 | x1.15 |

  conc h1 cycles x1.12; everything else within A/A. It is the trade-off
  `harness.manifest` documents. The segment heap's 64-way settle now reads
  28-35 MB at 2 s (the manifest comment says ~9 MB within 0.5 s). Kept as
  is: the agent soak decided this, and it was not re-run here.
- **Raw option ids.** `bench-whprobe <base> ids` queries ids 1..300 on a
  session, a connect handle, a request and a responded request, and sets a
  DWORD 0 on the ids the SDK (10.0.26100) does not name. `FEATURE_SUPPORTED`
  (an 8-byte buffer, NULL handle) reports features 1..97 (the SDK names
  them up to 91). These unnamed ids accept a DWORD:
  - 109, 198 (request);
  - 119, 213 (session);
  - 121, 149, 174-176 (every handle);
  - 132 (session or request; default 0xFFFFFFFF).

  Raw synchronous h3, 7 rounds: none moves cycles/op beyond A/A (seq A/A
  0.96, conc 1.17). Exceptions: 109 (request) costs x1.18, and 132 = 0
  forces HTTP/1.1 with a new connection per request (x45). Querying id 187
  crashes the process. Also within A/A: `HTTP3_KEEPALIVE`,
  `HTTP3_INITIAL_RTT`, `DISABLE_STREAM_QUEUE`, `FIRST_AVAILABLE_CONNECTION`,
  `DISABLE_GLOBAL_POOLING`, and a connect handle per request vs one shared.

Machine-wide only, documented here, not set: the MsQuic registry
(`HKLM\SYSTEM\CurrentControlSet\Services\MsQuic\Parameters`, present with an
empty `Apps` subkey on this machine; MsQuic reads `QUIC_SETTINGS` defaults such as
`MaxAckDelayMs`, `InitialRttMs`, `StreamRecvWindowDefault`,
`ConnFlowControlWindow`, `PacingEnabled`, `MaxWorkerQueueDelayMs` from it).
No per-process or per-socket QUIC knob reaches msquic.sys through WinHTTP
beyond `HTTP3_KEEPALIVE`, `HTTP3_HANDSHAKE_TIMEOUT` and `HTTP3_INITIAL_RTT`.
http.sys's `Http3*` values under `Services\HTTP\Parameters` are server-side.
.NET does not use this path: `SocketsHttpHandler` loads the user-mode
`msquic.dll` it ships (2.5.12 in Microsoft.NETCore.App 10.0.15; the in-box
driver is msquic.sys 2.5.9).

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

See the [shared benchmark legend](RESULTS.md#legend) for metric definitions.
The startup table is from this run's checkout.

## HTTP/3 setup

One origin (`bench-h3-server`: quinn + h3 on UDP, hyper h1 / h2 on TCP, rustls,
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
reference, not a HoL comparison (why it stays so for now: `docs/DECISIONS.md` §7). `rebind_big` = through a relay that moves its upstream UDP
socket to a new source port every `BENCH_REBIND_EVERY` (400) client datagrams (NAT rebinding
as the server sees it) and cuts TCP connections after 1 MiB (what a rebinding does to TCP):
h2 columns are expected to fail there.
