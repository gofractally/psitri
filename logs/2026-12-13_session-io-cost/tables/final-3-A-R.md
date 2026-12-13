| figure | A median | R median | A best | R best | A spread | slower, median of rounds | slower, best against best |
|---|---|---|---|---|---|---|---|
| get_cache: off, ns/op | 196.5 | 198.9 | 192.9 | 193.4 | 4.2% | +1.3% | +0.3% |
| get_cache: on, no draw wins, ns/op | 196.6 | 199.2 | 192.1 | 194.7 | 4.0% | +1.1% | +1.4% |
| get_cache: on, initial difficulty, ns/op | 197.2 | 199.6 | 191.4 | 195.3 | 4.8% | +2.0% | +2.0% |
| get_cache: on, every draw wins, ns/op | 199.9 | 204.6 | 198.9 | 197.3 | 2.9% | +2.0% | -0.8% |
| readers get_root, 1 thr, ops/s per thread | 5,183,457 | 5,403,589 | 5,569,278 | 5,839,475 | 12.2% | -2.7% | -4.6% |
| readers get_root, 2 thr, ops/s per thread | 1,996,653 | 2,005,472 | 2,199,818 | 2,098,560 | 10.6% | -0.4% | +4.8% |
| readers get_root, 4 thr, ops/s per thread | 1,011,886 | 1,018,916 | 1,150,095 | 1,030,529 | 14.1% | -0.1% | +11.6% |
| readers get_root, 8 thr, ops/s per thread | 269,472 | 269,614 | 426,889 | 270,647 | 59.7% | +0.6% | +57.7% |
| readers shared, 1 thr, ops/s per thread | 11,488,307 | 11,363,232 | 11,734,160 | 11,822,893 | 3.1% | +0.8% | -0.8% |
| readers shared, 2 thr, ops/s per thread | 11,358,289 | 11,151,574 | 11,435,557 | 11,519,471 | 1.8% | +1.9% | -0.7% |
| readers shared, 4 thr, ops/s per thread | 11,159,904 | 11,006,691 | 11,318,816 | 11,180,736 | 3.0% | +1.5% | +1.2% |
| readers shared, 8 thr, ops/s per thread | 11,176,685 | 10,978,101 | 11,267,779 | 11,058,292 | 2.9% | +1.7% | +1.9% |
| readers cursor, 1 thr, ops/s per thread | 1,825,632 | 1,845,159 | 1,857,403 | 1,863,255 | 3.8% | -0.1% | -0.3% |
| readers cursor, 2 thr, ops/s per thread | 1,685,805 | 1,701,124 | 1,802,404 | 1,736,264 | 10.1% | +0.2% | +3.8% |
| readers cursor, 4 thr, ops/s per thread | 1,388,601 | 1,389,176 | 1,450,060 | 1,520,446 | 7.4% | -0.1% | -4.6% |
| readers cursor, 8 thr, ops/s per thread | 639,704 | 642,780 | 671,203 | 650,172 | 12.2% | +0.0% | +3.2% |
| scan: write psitri::big::Transaction, ns/key | 557.0 | 562.9 | 552.8 | 554.5 | 2.9% | +1.3% | +0.3% |
| scan: scan psitri::big::Cursor, ns/key | 35.9 | 36.5 | 35.1 | 35.9 | 7.0% | +1.7% | +2.3% |
| scan: scan MergedCursor over it, ns/key | 42.9 | 41.4 | 41.4 | 41.0 | 6.3% | -3.7% | -1.0% |
| scan: get psitri::big::Tree, ns/key | 299.5 | 303.0 | 291.0 | 287.2 | 10.1% | +0.7% | -1.3% |
| scan: scan sal_art_ref::Cursor, ns/key | 21.2 | 21.3 | 19.6 | 20.9 | 10.4% | -0.5% | +6.6% |
| scan: get sal_art_ref::Tree, ns/key | 286.2 | 287.7 | 273.0 | 261.5 | 6.6% | +0.6% | -4.2% |
| write: sal_art_ref inserts, ops/s | 1,787,747 | 1,789,685 | 1,796,800 | 1,820,605 | 0.8% | -0.1% | -1.3% |
| write: sal_art_ref gets in a transaction, ops/s | 8,135,858 | 8,178,089 | 8,315,544 | 8,543,701 | 4.5% | -1.0% | -2.7% |
| writers insert, 1 thr, ops/s per thread | 1,864,558 | 1,872,591 | 1,901,474 | 1,892,265 | 4.1% | -0.8% | +0.5% |
| writers update, 1 thr, ops/s per thread | 2,030,187 | 2,018,043 | 2,042,874 | 2,042,030 | 1.6% | +0.7% | +0.0% |
| writers get, 1 thr, ops/s per thread | 10,819,059 | 10,856,742 | 11,012,672 | 11,111,830 | 3.6% | +0.1% | -0.9% |
| writers insert, 2 thr, ops/s per thread | 1,580,286 | 1,594,525 | 1,616,426 | 1,621,476 | 4.2% | -0.2% | -0.3% |
| writers update, 2 thr, ops/s per thread | 1,637,202 | 1,631,213 | 1,650,387 | 1,647,851 | 4.2% | +0.7% | +0.2% |
| writers get, 2 thr, ops/s per thread | 10,428,299 | 10,537,788 | 10,498,001 | 10,715,373 | 1.2% | -0.9% | -2.0% |
| writers insert, 4 thr, ops/s per thread | 1,260,949 | 1,244,176 | 1,291,446 | 1,281,786 | 7.4% | +2.0% | +0.8% |
| writers update, 4 thr, ops/s per thread | 1,020,531 | 1,016,105 | 1,038,668 | 1,043,687 | 12.3% | -0.0% | -0.5% |
| writers get, 4 thr, ops/s per thread | 9,681,299 | 9,666,933 | 9,721,732 | 9,719,822 | 2.2% | +0.0% | +0.0% |
| writers insert, 8 thr, ops/s per thread | 573,150 | 571,533 | 581,403 | 581,840 | 7.0% | -0.1% | -0.1% |
| writers update, 8 thr, ops/s per thread | 478,984 | 468,669 | 485,726 | 483,053 | 5.2% | +0.6% | +0.6% |
| writers get, 8 thr, ops/s per thread | 9,306,999 | 9,288,776 | 9,501,994 | 9,381,011 | 3.6% | +0.1% | +1.3% |

36 figures. Median over the figures: +0.14% (median of rounds), +0.10% (best against best). Largest: +2.0% and +57.7%; smallest: -3.7% and -4.6%.
