| figure | B median | D median | B best | D best | B spread | slower, median of rounds | slower, best against best |
|---|---|---|---|---|---|---|---|
| get_cache: off, ns/op | 194.9 | 193.4 | 190.8 | 190.9 | 3.6% | -0.4% | +0.1% |
| get_cache: on, no draw wins, ns/op | 194.6 | 193.9 | 190.7 | 189.1 | 3.5% | -0.4% | -0.8% |
| get_cache: on, initial difficulty, ns/op | 194.2 | 192.7 | 193.3 | 190.5 | 1.8% | -0.4% | -1.4% |
| get_cache: on, every draw wins, ns/op | 199.5 | 200.2 | 195.3 | 194.7 | 3.3% | +0.4% | -0.3% |
| readers get_root, 1 thr, ops/s per thread | 4,685,241 | 4,903,202 | 5,152,269 | 5,277,502 | 18.1% | -5.8% | -2.4% |
| readers get_root, 2 thr, ops/s per thread | 2,039,394 | 2,046,376 | 2,133,498 | 2,065,717 | 5.6% | -0.3% | +3.3% |
| readers get_root, 4 thr, ops/s per thread | 1,004,072 | 1,012,950 | 1,039,378 | 1,015,728 | 4.1% | -0.8% | +2.3% |
| readers get_root, 8 thr, ops/s per thread | 269,629 | 267,555 | 289,403 | 269,202 | 8.7% | +0.3% | +7.5% |
| readers shared, 1 thr, ops/s per thread | 10,842,460 | 10,784,359 | 11,071,225 | 10,867,037 | 2.8% | +0.8% | +1.9% |
| readers shared, 2 thr, ops/s per thread | 10,689,472 | 10,610,510 | 10,788,999 | 10,857,726 | 2.0% | +0.5% | -0.6% |
| readers shared, 4 thr, ops/s per thread | 10,565,633 | 10,518,018 | 10,584,781 | 10,594,692 | 1.1% | +0.6% | -0.1% |
| readers shared, 8 thr, ops/s per thread | 10,479,152 | 10,409,215 | 10,659,477 | 10,572,558 | 2.1% | +0.4% | +0.8% |
| readers cursor, 1 thr, ops/s per thread | 1,829,911 | 1,831,925 | 1,838,190 | 1,843,329 | 3.3% | -0.3% | -0.3% |
| readers cursor, 2 thr, ops/s per thread | 1,709,766 | 1,690,910 | 1,759,075 | 1,725,260 | 7.2% | +0.9% | +2.0% |
| readers cursor, 4 thr, ops/s per thread | 1,384,189 | 1,388,389 | 1,480,580 | 1,402,296 | 9.3% | +1.0% | +5.6% |
| readers cursor, 8 thr, ops/s per thread | 647,356 | 640,743 | 659,802 | 648,505 | 2.7% | +1.8% | +1.7% |
| scan: write psitri::big::Transaction, ns/key | 562.8 | 563.0 | 551.1 | 559.1 | 2.3% | +0.0% | +1.5% |
| scan: scan psitri::big::Cursor, ns/key | 37.8 | 37.3 | 37.6 | 37.1 | 2.9% | -1.6% | -1.3% |
| scan: scan MergedCursor over it, ns/key | 42.4 | 42.2 | 41.8 | 41.7 | 4.0% | +0.0% | -0.2% |
| scan: get psitri::big::Tree, ns/key | 298.2 | 295.2 | 292.2 | 293.9 | 3.7% | -0.2% | +0.6% |
| scan: scan sal_art_ref::Cursor, ns/key | 21.1 | 21.4 | 21.0 | 21.2 | 3.3% | +0.9% | +1.0% |
| scan: get sal_art_ref::Tree, ns/key | 286.5 | 290.7 | 274.7 | 281.1 | 6.4% | +0.7% | +2.3% |
| write: sal_art_ref inserts, ops/s | 1,797,285 | 1,783,521 | 1,810,209 | 1,804,907 | 1.1% | +1.1% | +0.3% |
| write: sal_art_ref gets in a transaction, ops/s | 8,150,311 | 8,108,938 | 8,345,930 | 8,387,142 | 9.4% | +0.0% | -0.5% |
| writers insert, 1 thr, ops/s per thread | 1,882,707 | 1,888,579 | 1,901,419 | 1,908,857 | 2.9% | -0.5% | -0.4% |
| writers update, 1 thr, ops/s per thread | 2,037,804 | 2,021,484 | 2,076,305 | 2,034,235 | 2.8% | +1.0% | +2.1% |
| writers get, 1 thr, ops/s per thread | 10,730,731 | 10,711,220 | 10,824,682 | 10,770,909 | 2.2% | +0.8% | +0.5% |
| writers insert, 2 thr, ops/s per thread | 1,588,729 | 1,587,581 | 1,612,742 | 1,605,700 | 3.9% | -0.1% | +0.4% |
| writers update, 2 thr, ops/s per thread | 1,636,068 | 1,638,083 | 1,642,724 | 1,647,211 | 4.1% | +0.1% | -0.3% |
| writers get, 2 thr, ops/s per thread | 10,315,055 | 10,243,146 | 10,457,320 | 10,295,606 | 3.5% | +0.6% | +1.6% |
| writers insert, 4 thr, ops/s per thread | 1,218,135 | 1,238,980 | 1,281,196 | 1,284,786 | 5.8% | -2.3% | -0.3% |
| writers update, 4 thr, ops/s per thread | 1,020,251 | 1,009,354 | 1,029,165 | 1,038,683 | 2.7% | +0.5% | -0.9% |
| writers get, 4 thr, ops/s per thread | 9,519,282 | 9,498,516 | 9,549,466 | 9,641,881 | 1.6% | +0.4% | -1.0% |
| writers insert, 8 thr, ops/s per thread | 541,606 | 542,350 | 575,128 | 578,836 | 7.0% | +1.5% | -0.6% |
| writers update, 8 thr, ops/s per thread | 452,558 | 455,700 | 483,074 | 485,832 | 77.5% | -0.7% | -0.6% |
| writers get, 8 thr, ops/s per thread | 9,103,955 | 9,078,067 | 9,245,205 | 9,232,101 | 3.7% | +0.3% | +0.1% |

36 figures. Median over the figures: +0.29% (median of rounds), +0.10% (best against best). Largest: +1.8% and +7.5%; smallest: -5.8% and -2.4%.
