| figure | A median | A1 median | A best | A1 best | A spread | slower, median of rounds | slower, best against best |
|---|---|---|---|---|---|---|---|
| get_cache: off, ns/op | 196.5 | 198.4 | 192.9 | 196.2 | 4.2% | +1.2% | +1.7% |
| get_cache: on, no draw wins, ns/op | 196.6 | 198.6 | 192.1 | 195.7 | 4.0% | +2.0% | +1.9% |
| get_cache: on, initial difficulty, ns/op | 197.2 | 199.4 | 191.4 | 196.1 | 4.8% | +1.3% | +2.5% |
| get_cache: on, every draw wins, ns/op | 199.9 | 201.9 | 198.9 | 200.3 | 2.9% | +1.3% | +0.7% |
| readers get_root, 1 thr, ops/s per thread | 5,183,457 | 5,197,390 | 5,569,278 | 5,359,962 | 12.2% | +0.3% | +3.9% |
| readers get_root, 2 thr, ops/s per thread | 1,996,653 | 2,027,164 | 2,199,818 | 2,392,589 | 10.6% | -1.5% | -8.1% |
| readers get_root, 4 thr, ops/s per thread | 1,011,886 | 1,023,825 | 1,150,095 | 1,210,263 | 14.1% | -1.1% | -5.0% |
| readers get_root, 8 thr, ops/s per thread | 269,472 | 270,425 | 426,889 | 298,771 | 59.7% | -0.0% | +42.9% |
| readers shared, 1 thr, ops/s per thread | 11,488,307 | 12,193,946 | 11,734,160 | 12,262,993 | 3.1% | -5.8% | -4.3% |
| readers shared, 2 thr, ops/s per thread | 11,358,289 | 12,014,274 | 11,435,557 | 12,140,707 | 1.8% | -5.9% | -5.8% |
| readers shared, 4 thr, ops/s per thread | 11,159,904 | 11,887,851 | 11,318,816 | 11,939,262 | 3.0% | -5.3% | -5.2% |
| readers shared, 8 thr, ops/s per thread | 11,176,685 | 11,773,510 | 11,267,779 | 11,861,741 | 2.9% | -5.1% | -5.0% |
| readers cursor, 1 thr, ops/s per thread | 1,825,632 | 1,831,150 | 1,857,403 | 1,869,391 | 3.8% | -1.2% | -0.6% |
| readers cursor, 2 thr, ops/s per thread | 1,685,805 | 1,685,784 | 1,802,404 | 1,822,671 | 10.1% | -0.7% | -1.1% |
| readers cursor, 4 thr, ops/s per thread | 1,388,601 | 1,396,060 | 1,450,060 | 1,483,844 | 7.4% | -1.1% | -2.3% |
| readers cursor, 8 thr, ops/s per thread | 639,704 | 639,297 | 671,203 | 657,169 | 12.2% | +0.1% | +2.1% |
| scan: write psitri::big::Transaction, ns/key | 557.0 | 590.6 | 552.8 | 581.0 | 2.9% | +5.8% | +5.1% |
| scan: scan psitri::big::Cursor, ns/key | 35.9 | 36.6 | 35.1 | 36.3 | 7.0% | +2.8% | +3.4% |
| scan: scan MergedCursor over it, ns/key | 42.9 | 41.6 | 41.4 | 40.9 | 6.3% | -2.6% | -1.2% |
| scan: get psitri::big::Tree, ns/key | 299.5 | 298.7 | 291.0 | 294.2 | 10.1% | -0.2% | +1.1% |
| scan: scan sal_art_ref::Cursor, ns/key | 21.2 | 23.2 | 19.6 | 22.7 | 10.4% | +9.4% | +15.8% |
| scan: get sal_art_ref::Tree, ns/key | 286.2 | 289.9 | 273.0 | 278.9 | 6.6% | +0.8% | +2.2% |
| write: sal_art_ref inserts, ops/s | 1,787,747 | 1,796,036 | 1,796,800 | 1,800,253 | 0.8% | -0.3% | -0.2% |
| write: sal_art_ref gets in a transaction, ops/s | 8,135,858 | 8,135,841 | 8,315,544 | 8,270,347 | 4.5% | -0.5% | +0.5% |
| writers insert, 1 thr, ops/s per thread | 1,864,558 | 1,849,255 | 1,901,474 | 1,884,545 | 4.1% | +0.9% | +0.9% |
| writers update, 1 thr, ops/s per thread | 2,030,187 | 2,018,212 | 2,042,874 | 2,055,550 | 1.6% | +0.1% | -0.6% |
| writers get, 1 thr, ops/s per thread | 10,819,059 | 10,899,760 | 11,012,672 | 11,436,394 | 3.6% | -1.6% | -3.7% |
| writers insert, 2 thr, ops/s per thread | 1,580,286 | 1,572,734 | 1,616,426 | 1,604,486 | 4.2% | +1.9% | +0.7% |
| writers update, 2 thr, ops/s per thread | 1,637,202 | 1,622,806 | 1,650,387 | 1,643,702 | 4.2% | +0.8% | +0.4% |
| writers get, 2 thr, ops/s per thread | 10,428,299 | 10,658,402 | 10,498,001 | 10,771,325 | 1.2% | -1.9% | -2.5% |
| writers insert, 4 thr, ops/s per thread | 1,260,949 | 1,210,789 | 1,291,446 | 1,273,522 | 7.4% | +2.7% | +1.4% |
| writers update, 4 thr, ops/s per thread | 1,020,531 | 1,014,714 | 1,038,668 | 1,031,251 | 12.3% | -0.5% | +0.7% |
| writers get, 4 thr, ops/s per thread | 9,681,299 | 9,744,313 | 9,721,732 | 9,828,790 | 2.2% | -1.2% | -1.1% |
| writers insert, 8 thr, ops/s per thread | 573,150 | 542,612 | 581,403 | 580,504 | 7.0% | +1.1% | +0.2% |
| writers update, 8 thr, ops/s per thread | 478,984 | 455,930 | 485,726 | 484,630 | 5.2% | +1.8% | +0.2% |
| writers get, 8 thr, ops/s per thread | 9,306,999 | 9,337,759 | 9,501,994 | 9,507,624 | 3.6% | -0.9% | -0.1% |

36 figures. Median over the figures: -0.14% (median of rounds), +0.32% (best against best). Largest: +9.4% and +42.9%; smallest: -5.9% and -8.1%.
