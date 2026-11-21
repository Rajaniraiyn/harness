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
