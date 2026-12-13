| figure | A median | B median | A best | B best | A spread | slower, median of rounds | slower, best against best |
|---|---|---|---|---|---|---|---|
| get_cache: off, ns/op | 192.4 | 194.9 | 187.8 | 190.8 | 4.3% | +0.9% | +1.6% |
| get_cache: on, no draw wins, ns/op | 191.1 | 194.6 | 189.5 | 190.7 | 3.8% | +1.9% | +0.6% |
| get_cache: on, initial difficulty, ns/op | 194.9 | 194.2 | 191.0 | 193.3 | 2.7% | +0.3% | +1.2% |
| get_cache: on, every draw wins, ns/op | 196.4 | 199.5 | 192.5 | 195.3 | 4.0% | +1.3% | +1.5% |
| readers get_root, 1 thr, ops/s per thread | 5,267,649 | 4,685,241 | 5,542,185 | 5,152,269 | 12.4% | +12.1% | +7.6% |
| readers get_root, 2 thr, ops/s per thread | 2,020,900 | 2,039,394 | 2,051,412 | 2,133,498 | 3.9% | -1.3% | -3.8% |
| readers get_root, 4 thr, ops/s per thread | 1,007,736 | 1,004,072 | 1,017,383 | 1,039,378 | 1.5% | +0.3% | -2.1% |
| readers get_root, 8 thr, ops/s per thread | 268,756 | 269,629 | 270,308 | 289,403 | 2.9% | -1.0% | -6.6% |
| readers shared, 1 thr, ops/s per thread | 11,591,634 | 10,842,460 | 11,666,425 | 11,071,225 | 1.9% | +6.7% | +5.4% |
| readers shared, 2 thr, ops/s per thread | 11,410,247 | 10,689,472 | 11,601,255 | 10,788,999 | 2.7% | +7.3% | +7.5% |
| readers shared, 4 thr, ops/s per thread | 11,251,345 | 10,565,633 | 11,359,713 | 10,584,781 | 2.7% | +6.6% | +7.3% |
| readers shared, 8 thr, ops/s per thread | 11,154,945 | 10,479,152 | 11,299,962 | 10,659,477 | 6.7% | +5.3% | +6.0% |
| readers cursor, 1 thr, ops/s per thread | 1,841,786 | 1,829,911 | 1,881,564 | 1,838,190 | 3.1% | +1.5% | +2.4% |
| readers cursor, 2 thr, ops/s per thread | 1,671,610 | 1,709,766 | 1,717,412 | 1,759,075 | 6.8% | -3.3% | -2.4% |
| readers cursor, 4 thr, ops/s per thread | 1,390,569 | 1,384,189 | 1,441,351 | 1,480,580 | 4.5% | +0.1% | -2.6% |
| readers cursor, 8 thr, ops/s per thread | 637,077 | 647,356 | 647,470 | 659,802 | 9.7% | -1.4% | -1.9% |
| scan: write psitri::big::Transaction, ns/key | 561.1 | 562.8 | 557.9 | 551.1 | 19.2% | +0.2% | -1.2% |
| scan: scan psitri::big::Cursor, ns/key | 35.8 | 37.8 | 35.2 | 37.6 | 2.5% | +6.6% | +6.8% |
| scan: scan MergedCursor over it, ns/key | 43.1 | 42.4 | 41.8 | 41.8 | 5.1% | -1.9% | +0.0% |
| scan: get psitri::big::Tree, ns/key | 301.1 | 298.2 | 295.7 | 292.2 | 3.0% | -0.5% | -1.2% |
| scan: scan sal_art_ref::Cursor, ns/key | 21.3 | 21.1 | 21.1 | 21.0 | 2.8% | +0.0% | -0.5% |
| scan: get sal_art_ref::Tree, ns/key | 284.0 | 286.5 | 270.7 | 274.7 | 6.0% | +1.0% | +1.5% |
| write: sal_art_ref inserts, ops/s | 1,785,929 | 1,797,285 | 1,796,581 | 1,810,209 | 1.9% | -1.0% | -0.8% |
| write: sal_art_ref gets in a transaction, ops/s | 8,206,548 | 8,150,311 | 8,318,037 | 8,345,930 | 4.0% | +0.5% | -0.3% |
| writers insert, 1 thr, ops/s per thread | 1,859,008 | 1,882,707 | 1,884,862 | 1,901,419 | 5.0% | -1.3% | -0.9% |
| writers update, 1 thr, ops/s per thread | 2,038,452 | 2,037,804 | 2,055,624 | 2,076,305 | 3.0% | -0.1% | -1.0% |
| writers get, 1 thr, ops/s per thread | 10,782,384 | 10,730,731 | 10,928,136 | 10,824,682 | 2.0% | +1.0% | +1.0% |
| writers insert, 2 thr, ops/s per thread | 1,575,162 | 1,588,729 | 1,605,207 | 1,612,742 | 4.9% | +0.2% | -0.5% |
| writers update, 2 thr, ops/s per thread | 1,628,484 | 1,636,068 | 1,651,285 | 1,642,724 | 4.1% | -0.5% | +0.5% |
| writers get, 2 thr, ops/s per thread | 10,504,162 | 10,315,055 | 10,599,512 | 10,457,320 | 1.4% | +1.6% | +1.4% |
| writers insert, 4 thr, ops/s per thread | 1,224,101 | 1,218,135 | 1,274,843 | 1,281,196 | 23.7% | -0.5% | -0.5% |
| writers update, 4 thr, ops/s per thread | 1,016,924 | 1,020,251 | 1,029,421 | 1,029,165 | 25.0% | -0.4% | +0.0% |
| writers get, 4 thr, ops/s per thread | 9,676,606 | 9,519,282 | 9,707,553 | 9,549,466 | 1.0% | +1.7% | +1.7% |
| writers insert, 8 thr, ops/s per thread | 572,832 | 541,606 | 585,073 | 575,128 | 9.1% | +1.0% | +1.7% |
| writers update, 8 thr, ops/s per thread | 475,658 | 452,558 | 485,453 | 483,074 | 8.4% | +5.3% | +0.5% |
| writers get, 8 thr, ops/s per thread | 9,312,294 | 9,103,955 | 9,404,466 | 9,245,205 | 4.1% | +2.3% | +1.7% |

36 figures. Median over the figures: +0.38% (median of rounds), +0.51% (best against best). Largest: +12.1% and +7.6%; smallest: -3.3% and -6.6%.
