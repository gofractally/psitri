| figure | A median | D median | A best | D best | A spread | slower, median of rounds | slower, best against best |
|---|---|---|---|---|---|---|---|
| get_cache: off, ns/op | 192.4 | 193.4 | 187.8 | 190.9 | 4.3% | +0.6% | +1.7% |
| get_cache: on, no draw wins, ns/op | 191.1 | 193.9 | 189.5 | 189.1 | 3.8% | +1.3% | -0.2% |
| get_cache: on, initial difficulty, ns/op | 194.9 | 192.7 | 191.0 | 190.5 | 2.7% | +0.7% | -0.3% |
| get_cache: on, every draw wins, ns/op | 196.4 | 200.2 | 192.5 | 194.7 | 4.0% | +1.8% | +1.1% |
| readers get_root, 1 thr, ops/s per thread | 5,267,649 | 4,903,202 | 5,542,185 | 5,277,502 | 12.4% | +8.3% | +5.0% |
| readers get_root, 2 thr, ops/s per thread | 2,020,900 | 2,046,376 | 2,051,412 | 2,065,717 | 3.9% | -1.4% | -0.7% |
| readers get_root, 4 thr, ops/s per thread | 1,007,736 | 1,012,950 | 1,017,383 | 1,015,728 | 1.5% | -0.6% | +0.2% |
| readers get_root, 8 thr, ops/s per thread | 268,756 | 267,555 | 270,308 | 269,202 | 2.9% | +0.4% | +0.4% |
| readers shared, 1 thr, ops/s per thread | 11,591,634 | 10,784,359 | 11,666,425 | 10,867,037 | 1.9% | +7.3% | +7.4% |
| readers shared, 2 thr, ops/s per thread | 11,410,247 | 10,610,510 | 11,601,255 | 10,857,726 | 2.7% | +7.3% | +6.8% |
| readers shared, 4 thr, ops/s per thread | 11,251,345 | 10,518,018 | 11,359,713 | 10,594,692 | 2.7% | +6.5% | +7.2% |
| readers shared, 8 thr, ops/s per thread | 11,154,945 | 10,409,215 | 11,299,962 | 10,572,558 | 6.7% | +7.2% | +6.9% |
| readers cursor, 1 thr, ops/s per thread | 1,841,786 | 1,831,925 | 1,881,564 | 1,843,329 | 3.1% | +0.8% | +2.1% |
| readers cursor, 2 thr, ops/s per thread | 1,671,610 | 1,690,910 | 1,717,412 | 1,725,260 | 6.8% | -3.1% | -0.5% |
| readers cursor, 4 thr, ops/s per thread | 1,390,569 | 1,388,389 | 1,441,351 | 1,402,296 | 4.5% | +0.6% | +2.8% |
| readers cursor, 8 thr, ops/s per thread | 637,077 | 640,743 | 647,470 | 648,505 | 9.7% | +0.0% | -0.2% |
| scan: write psitri::big::Transaction, ns/key | 561.1 | 563.0 | 557.9 | 559.1 | 19.2% | +0.0% | +0.2% |
| scan: scan psitri::big::Cursor, ns/key | 35.8 | 37.3 | 35.2 | 37.1 | 2.5% | +4.8% | +5.4% |
| scan: scan MergedCursor over it, ns/key | 43.1 | 42.2 | 41.8 | 41.7 | 5.1% | -2.1% | -0.2% |
| scan: get psitri::big::Tree, ns/key | 301.1 | 295.2 | 295.7 | 293.9 | 3.0% | -1.7% | -0.6% |
| scan: scan sal_art_ref::Cursor, ns/key | 21.3 | 21.4 | 21.1 | 21.2 | 2.8% | +0.5% | +0.5% |
| scan: get sal_art_ref::Tree, ns/key | 284.0 | 290.7 | 270.7 | 281.1 | 6.0% | +2.3% | +3.8% |
| write: sal_art_ref inserts, ops/s | 1,785,929 | 1,783,521 | 1,796,581 | 1,804,907 | 1.9% | +0.2% | -0.5% |
| write: sal_art_ref gets in a transaction, ops/s | 8,206,548 | 8,108,938 | 8,318,037 | 8,387,142 | 4.0% | +0.0% | -0.8% |
| writers insert, 1 thr, ops/s per thread | 1,859,008 | 1,888,579 | 1,884,862 | 1,908,857 | 5.0% | -1.6% | -1.3% |
| writers update, 1 thr, ops/s per thread | 2,038,452 | 2,021,484 | 2,055,624 | 2,034,235 | 3.0% | +0.4% | +1.1% |
| writers get, 1 thr, ops/s per thread | 10,782,384 | 10,711,220 | 10,928,136 | 10,770,909 | 2.0% | +0.8% | +1.5% |
| writers insert, 2 thr, ops/s per thread | 1,575,162 | 1,587,581 | 1,605,207 | 1,605,700 | 4.9% | -0.8% | -0.0% |
| writers update, 2 thr, ops/s per thread | 1,628,484 | 1,638,083 | 1,651,285 | 1,647,211 | 4.1% | -0.3% | +0.2% |
| writers get, 2 thr, ops/s per thread | 10,504,162 | 10,243,146 | 10,599,512 | 10,295,606 | 1.4% | +2.8% | +3.0% |
| writers insert, 4 thr, ops/s per thread | 1,224,101 | 1,238,980 | 1,274,843 | 1,284,786 | 23.7% | -2.7% | -0.8% |
| writers update, 4 thr, ops/s per thread | 1,016,924 | 1,009,354 | 1,029,421 | 1,038,683 | 25.0% | +0.8% | -0.9% |
| writers get, 4 thr, ops/s per thread | 9,676,606 | 9,498,516 | 9,707,553 | 9,641,881 | 1.0% | +2.1% | +0.7% |
| writers insert, 8 thr, ops/s per thread | 572,832 | 542,350 | 585,073 | 578,836 | 9.1% | +1.6% | +1.1% |
| writers update, 8 thr, ops/s per thread | 475,658 | 455,700 | 485,453 | 485,832 | 8.4% | +2.9% | -0.1% |
| writers get, 8 thr, ops/s per thread | 9,312,294 | 9,078,067 | 9,404,466 | 9,232,101 | 4.1% | +2.0% | +1.9% |

36 figures. Median over the figures: +0.68% (median of rounds), +0.44% (best against best). Largest: +8.3% and +7.4%; smallest: -3.1% and -1.3%.
