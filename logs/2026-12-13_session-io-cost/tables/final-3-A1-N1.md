| figure | A1 median | N1 median | A1 best | N1 best | A1 spread | slower, median of rounds | slower, best against best |
|---|---|---|---|---|---|---|---|
| get_cache: off, ns/op | 198.4 | 199.2 | 196.2 | 194.5 | 3.9% | -0.9% | -0.9% |
| get_cache: on, no draw wins, ns/op | 198.6 | 198.3 | 195.7 | 195.4 | 4.6% | -0.6% | -0.2% |
| get_cache: on, initial difficulty, ns/op | 199.4 | 199.0 | 196.1 | 196.0 | 4.0% | -0.3% | -0.1% |
| get_cache: on, every draw wins, ns/op | 201.9 | 202.1 | 200.3 | 199.5 | 2.0% | -0.2% | -0.4% |
| readers get_root, 1 thr, ops/s per thread | 5,197,390 | 5,399,780 | 5,359,962 | 5,645,579 | 8.4% | -3.7% | -5.1% |
| readers get_root, 2 thr, ops/s per thread | 2,027,164 | 2,048,126 | 2,392,589 | 2,062,350 | 19.7% | -0.4% | +16.0% |
| readers get_root, 4 thr, ops/s per thread | 1,023,825 | 1,041,724 | 1,210,263 | 1,045,720 | 19.1% | -1.4% | +15.7% |
| readers get_root, 8 thr, ops/s per thread | 270,425 | 272,605 | 298,771 | 424,439 | 10.8% | -0.1% | -29.6% |
| readers shared, 1 thr, ops/s per thread | 12,193,946 | 11,660,988 | 12,262,993 | 11,945,585 | 1.8% | +4.5% | +2.7% |
| readers shared, 2 thr, ops/s per thread | 12,014,274 | 11,493,454 | 12,140,707 | 11,603,733 | 3.7% | +5.0% | +4.6% |
| readers shared, 4 thr, ops/s per thread | 11,887,851 | 11,355,849 | 11,939,262 | 11,530,289 | 3.3% | +4.9% | +3.5% |
| readers shared, 8 thr, ops/s per thread | 11,773,510 | 11,385,509 | 11,861,741 | 11,531,972 | 8.3% | +2.8% | +2.9% |
| readers cursor, 1 thr, ops/s per thread | 1,831,150 | 1,843,642 | 1,869,391 | 1,863,839 | 5.5% | -0.1% | +0.3% |
| readers cursor, 2 thr, ops/s per thread | 1,685,784 | 1,696,464 | 1,822,671 | 1,730,050 | 17.6% | +0.7% | +5.4% |
| readers cursor, 4 thr, ops/s per thread | 1,396,060 | 1,396,666 | 1,483,844 | 1,507,488 | 14.2% | -0.7% | -1.6% |
| readers cursor, 8 thr, ops/s per thread | 639,297 | 642,081 | 657,169 | 658,736 | 5.9% | -1.0% | -0.2% |
| scan: write psitri::big::Transaction, ns/key | 590.6 | 582.4 | 581.0 | 578.2 | 3.7% | -1.2% | -0.5% |
| scan: scan psitri::big::Cursor, ns/key | 36.6 | 37.0 | 36.3 | 36.6 | 2.5% | +0.5% | +0.8% |
| scan: scan MergedCursor over it, ns/key | 41.6 | 42.1 | 40.9 | 41.5 | 4.8% | +0.7% | +1.5% |
| scan: get psitri::big::Tree, ns/key | 298.7 | 298.1 | 294.2 | 292.3 | 3.2% | +0.1% | -0.6% |
| scan: scan sal_art_ref::Cursor, ns/key | 23.2 | 22.9 | 22.7 | 22.8 | 2.6% | -1.3% | +0.4% |
| scan: get sal_art_ref::Tree, ns/key | 289.9 | 288.7 | 278.9 | 275.1 | 5.7% | -0.3% | -1.4% |
| write: sal_art_ref inserts, ops/s | 1,796,036 | 1,785,664 | 1,800,253 | 1,794,940 | 0.8% | +0.7% | +0.3% |
| write: sal_art_ref gets in a transaction, ops/s | 8,135,841 | 8,153,822 | 8,270,347 | 8,213,055 | 6.3% | -0.3% | +0.7% |
| writers insert, 1 thr, ops/s per thread | 1,849,255 | 1,877,915 | 1,884,545 | 1,903,674 | 3.5% | -0.6% | -1.0% |
| writers update, 1 thr, ops/s per thread | 2,018,212 | 2,017,583 | 2,055,550 | 2,041,179 | 3.3% | +0.7% | +0.7% |
| writers get, 1 thr, ops/s per thread | 10,899,760 | 10,859,517 | 11,436,394 | 10,928,647 | 5.8% | +2.0% | +4.6% |
| writers insert, 2 thr, ops/s per thread | 1,572,734 | 1,584,231 | 1,604,486 | 1,596,585 | 4.6% | -0.7% | +0.5% |
| writers update, 2 thr, ops/s per thread | 1,622,806 | 1,620,331 | 1,643,702 | 1,631,629 | 4.0% | +0.2% | +0.7% |
| writers get, 2 thr, ops/s per thread | 10,658,402 | 10,450,347 | 10,771,325 | 10,618,405 | 2.4% | +2.0% | +1.4% |
| writers insert, 4 thr, ops/s per thread | 1,210,789 | 1,249,095 | 1,273,522 | 1,288,452 | 18.4% | -2.5% | -1.2% |
| writers update, 4 thr, ops/s per thread | 1,014,714 | 1,021,174 | 1,031,251 | 1,033,298 | 20.2% | -0.7% | -0.2% |
| writers get, 4 thr, ops/s per thread | 9,744,313 | 9,623,588 | 9,828,790 | 9,674,318 | 1.4% | +1.6% | +1.6% |
| writers insert, 8 thr, ops/s per thread | 542,612 | 575,904 | 580,504 | 582,134 | 9.7% | -0.6% | -0.3% |
| writers update, 8 thr, ops/s per thread | 455,930 | 480,211 | 484,630 | 482,224 | 8.0% | +0.1% | +0.5% |
| writers get, 8 thr, ops/s per thread | 9,337,759 | 9,172,906 | 9,507,624 | 9,449,428 | 5.5% | +1.9% | +0.6% |

36 figures. Median over the figures: -0.16% (median of rounds), +0.47% (best against best). Largest: +5.0% and +16.0%; smallest: -3.7% and -29.6%.
