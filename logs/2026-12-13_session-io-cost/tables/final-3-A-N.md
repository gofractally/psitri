| figure | A median | N median | A best | N best | A spread | slower, median of rounds | slower, best against best |
|---|---|---|---|---|---|---|---|
| get_cache: off, ns/op | 196.5 | 197.3 | 192.9 | 194.0 | 4.2% | +0.6% | +0.6% |
| get_cache: on, no draw wins, ns/op | 196.6 | 197.6 | 192.1 | 194.1 | 4.0% | -0.1% | +1.0% |
| get_cache: on, initial difficulty, ns/op | 197.2 | 198.3 | 191.4 | 194.2 | 4.8% | +1.0% | +1.5% |
| get_cache: on, every draw wins, ns/op | 199.9 | 202.4 | 198.9 | 197.0 | 2.9% | +1.1% | -1.0% |
| readers get_root, 1 thr, ops/s per thread | 5,183,457 | 5,433,888 | 5,569,278 | 5,813,845 | 12.2% | -4.3% | -4.2% |
| readers get_root, 2 thr, ops/s per thread | 1,996,653 | 2,008,214 | 2,199,818 | 2,050,342 | 10.6% | -0.5% | +7.3% |
| readers get_root, 4 thr, ops/s per thread | 1,011,886 | 1,017,044 | 1,150,095 | 1,025,783 | 14.1% | -0.4% | +12.1% |
| readers get_root, 8 thr, ops/s per thread | 269,472 | 269,530 | 426,889 | 279,799 | 59.7% | -0.0% | +52.6% |
| readers shared, 1 thr, ops/s per thread | 11,488,307 | 11,669,042 | 11,734,160 | 11,834,388 | 3.1% | -1.5% | -0.8% |
| readers shared, 2 thr, ops/s per thread | 11,358,289 | 11,495,767 | 11,435,557 | 11,636,043 | 1.8% | -1.4% | -1.7% |
| readers shared, 4 thr, ops/s per thread | 11,159,904 | 11,310,635 | 11,318,816 | 11,440,879 | 3.0% | -1.3% | -1.1% |
| readers shared, 8 thr, ops/s per thread | 11,176,685 | 11,219,725 | 11,267,779 | 11,348,648 | 2.9% | -0.7% | -0.7% |
| readers cursor, 1 thr, ops/s per thread | 1,825,632 | 1,840,125 | 1,857,403 | 1,865,254 | 3.8% | -1.1% | -0.4% |
| readers cursor, 2 thr, ops/s per thread | 1,685,805 | 1,700,195 | 1,802,404 | 1,786,454 | 10.1% | -0.9% | +0.9% |
| readers cursor, 4 thr, ops/s per thread | 1,388,601 | 1,414,323 | 1,450,060 | 1,512,807 | 7.4% | -2.6% | -4.1% |
| readers cursor, 8 thr, ops/s per thread | 639,704 | 635,976 | 671,203 | 667,271 | 12.2% | +0.5% | +0.6% |
| scan: write psitri::big::Transaction, ns/key | 557.0 | 565.8 | 552.8 | 553.8 | 2.9% | +1.4% | +0.2% |
| scan: scan psitri::big::Cursor, ns/key | 35.9 | 36.5 | 35.1 | 36.0 | 7.0% | +1.7% | +2.6% |
| scan: scan MergedCursor over it, ns/key | 42.9 | 41.7 | 41.4 | 41.4 | 6.3% | -1.2% | +0.0% |
| scan: get psitri::big::Tree, ns/key | 299.5 | 299.7 | 291.0 | 294.2 | 10.1% | -0.3% | +1.1% |
| scan: scan sal_art_ref::Cursor, ns/key | 21.2 | 21.3 | 19.6 | 21.1 | 10.4% | +0.5% | +7.7% |
| scan: get sal_art_ref::Tree, ns/key | 286.2 | 286.6 | 273.0 | 274.4 | 6.6% | -0.5% | +0.5% |
| write: sal_art_ref inserts, ops/s | 1,787,747 | 1,794,514 | 1,796,800 | 1,811,186 | 0.8% | -0.2% | -0.8% |
| write: sal_art_ref gets in a transaction, ops/s | 8,135,858 | 8,190,634 | 8,315,544 | 8,315,602 | 4.5% | -0.2% | -0.0% |
| writers insert, 1 thr, ops/s per thread | 1,864,558 | 1,853,029 | 1,901,474 | 1,881,735 | 4.1% | +0.6% | +1.0% |
| writers update, 1 thr, ops/s per thread | 2,030,187 | 2,026,488 | 2,042,874 | 2,046,061 | 1.6% | +0.2% | -0.2% |
| writers get, 1 thr, ops/s per thread | 10,819,059 | 10,920,143 | 11,012,672 | 10,992,803 | 3.6% | +0.1% | +0.2% |
| writers insert, 2 thr, ops/s per thread | 1,580,286 | 1,583,600 | 1,616,426 | 1,592,327 | 4.2% | +0.6% | +1.5% |
| writers update, 2 thr, ops/s per thread | 1,637,202 | 1,637,544 | 1,650,387 | 1,643,963 | 4.2% | -0.0% | +0.4% |
| writers get, 2 thr, ops/s per thread | 10,428,299 | 10,560,084 | 10,498,001 | 10,614,878 | 1.2% | -0.8% | -1.1% |
| writers insert, 4 thr, ops/s per thread | 1,260,949 | 1,259,876 | 1,291,446 | 1,285,876 | 7.4% | +0.9% | +0.4% |
| writers update, 4 thr, ops/s per thread | 1,020,531 | 1,008,439 | 1,038,668 | 1,033,098 | 12.3% | +1.9% | +0.5% |
| writers get, 4 thr, ops/s per thread | 9,681,299 | 9,722,155 | 9,721,732 | 9,824,026 | 2.2% | -0.6% | -1.0% |
| writers insert, 8 thr, ops/s per thread | 573,150 | 546,855 | 581,403 | 579,353 | 7.0% | +0.4% | +0.4% |
| writers update, 8 thr, ops/s per thread | 478,984 | 458,892 | 485,726 | 486,290 | 5.2% | +1.1% | -0.1% |
| writers get, 8 thr, ops/s per thread | 9,306,999 | 9,408,446 | 9,501,994 | 9,445,663 | 3.6% | -0.4% | +0.6% |

36 figures. Median over the figures: -0.11% (median of rounds), +0.37% (best against best). Largest: +1.9% and +52.6%; smallest: -4.3% and -4.2%.
