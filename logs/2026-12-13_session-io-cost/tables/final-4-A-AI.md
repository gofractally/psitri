| figure | A median | AI median | A best | AI best | A spread | slower, median of rounds | slower, best against best |
|---|---|---|---|---|---|---|---|
| get_cache: off, ns/op | 199.2 | 199.4 | 192.9 | 196.3 | 4.6% | -0.1% | +1.8% |
| get_cache: on, no draw wins, ns/op | 201.1 | 199.4 | 194.7 | 194.4 | 4.4% | -0.5% | -0.2% |
| get_cache: on, initial difficulty, ns/op | 200.3 | 199.2 | 195.2 | 197.0 | 4.3% | -0.8% | +0.9% |
| get_cache: on, every draw wins, ns/op | 202.7 | 203.4 | 198.4 | 198.8 | 4.9% | +0.2% | +0.2% |
| readers get_root, 1 thr, ops/s per thread | 5,209,326 | 5,297,541 | 5,410,633 | 5,526,580 | 10.7% | -1.7% | -2.1% |
| readers get_root, 2 thr, ops/s per thread | 1,995,246 | 1,972,432 | 2,019,703 | 2,088,272 | 1.8% | +1.0% | -3.3% |
| readers get_root, 4 thr, ops/s per thread | 1,008,983 | 997,289 | 1,014,604 | 1,106,589 | 1.3% | +0.9% | -8.3% |
| readers get_root, 8 thr, ops/s per thread | 266,437 | 267,609 | 269,280 | 295,979 | 4.5% | -0.8% | -9.0% |
| readers shared, 1 thr, ops/s per thread | 11,473,864 | 11,102,162 | 11,700,385 | 11,394,237 | 4.1% | +2.5% | +2.7% |
| readers shared, 2 thr, ops/s per thread | 11,268,546 | 10,978,957 | 11,507,576 | 11,283,354 | 3.8% | +3.0% | +2.0% |
| readers shared, 4 thr, ops/s per thread | 11,152,975 | 10,789,358 | 11,404,040 | 10,965,808 | 4.6% | +3.6% | +4.0% |
| readers shared, 8 thr, ops/s per thread | 11,217,910 | 10,709,394 | 11,263,850 | 10,850,656 | 2.2% | +4.0% | +3.8% |
| readers cursor, 1 thr, ops/s per thread | 1,819,272 | 1,835,959 | 1,859,607 | 1,880,970 | 6.4% | -0.3% | -1.1% |
| readers cursor, 2 thr, ops/s per thread | 1,663,710 | 1,696,327 | 1,771,630 | 1,774,012 | 13.5% | -4.5% | -0.1% |
| readers cursor, 4 thr, ops/s per thread | 1,387,959 | 1,382,675 | 1,516,375 | 1,439,791 | 13.2% | +0.5% | +5.3% |
| readers cursor, 8 thr, ops/s per thread | 640,885 | 636,017 | 673,033 | 649,079 | 7.0% | +1.5% | +3.7% |
| scan: write psitri::big::Transaction, ns/key | 562.2 | 561.5 | 555.9 | 558.0 | 19.4% | +0.3% | +0.4% |
| scan: scan psitri::big::Cursor, ns/key | 35.9 | 36.0 | 35.4 | 35.5 | 3.9% | +0.6% | +0.3% |
| scan: scan MergedCursor over it, ns/key | 42.6 | 43.1 | 41.5 | 41.3 | 5.2% | +1.2% | -0.5% |
| scan: get psitri::big::Tree, ns/key | 304.4 | 301.3 | 300.7 | 295.1 | 5.7% | -1.2% | -1.9% |
| scan: scan sal_art_ref::Cursor, ns/key | 21.4 | 21.4 | 21.0 | 21.0 | 2.8% | +0.0% | +0.0% |
| scan: get sal_art_ref::Tree, ns/key | 290.3 | 289.5 | 278.1 | 267.6 | 6.6% | -0.3% | -3.8% |
| write: sal_art_ref inserts, ops/s | 1,784,133 | 1,786,786 | 1,795,329 | 1,802,098 | 11.9% | -0.4% | -0.4% |
| write: sal_art_ref gets in a transaction, ops/s | 8,091,564 | 8,132,960 | 8,230,106 | 8,262,010 | 6.9% | +0.5% | -0.4% |
| writers insert, 1 thr, ops/s per thread | 1,876,870 | 1,887,824 | 1,898,242 | 1,904,538 | 4.2% | +0.1% | -0.3% |
| writers update, 1 thr, ops/s per thread | 2,030,604 | 2,036,390 | 2,059,592 | 2,058,389 | 2.6% | +0.7% | +0.1% |
| writers get, 1 thr, ops/s per thread | 10,858,334 | 10,462,780 | 11,084,036 | 10,795,024 | 4.1% | +4.0% | +2.7% |
| writers insert, 2 thr, ops/s per thread | 1,580,996 | 1,594,445 | 1,604,330 | 1,608,818 | 2.1% | -0.9% | -0.3% |
| writers update, 2 thr, ops/s per thread | 1,644,286 | 1,637,622 | 1,652,065 | 1,644,695 | 0.9% | +0.4% | +0.4% |
| writers get, 2 thr, ops/s per thread | 10,488,903 | 10,132,973 | 10,646,394 | 10,272,182 | 2.7% | +3.8% | +3.6% |
| writers insert, 4 thr, ops/s per thread | 1,255,503 | 1,222,431 | 1,284,836 | 1,270,313 | 13.9% | +2.2% | +1.1% |
| writers update, 4 thr, ops/s per thread | 1,012,114 | 1,019,128 | 1,027,103 | 1,032,124 | 11.6% | -1.1% | -0.5% |
| writers get, 4 thr, ops/s per thread | 9,643,968 | 9,340,751 | 9,760,111 | 9,412,514 | 4.3% | +2.9% | +3.7% |
| writers insert, 8 thr, ops/s per thread | 568,364 | 573,334 | 578,921 | 580,850 | 7.6% | -0.9% | -0.3% |
| writers update, 8 thr, ops/s per thread | 471,942 | 480,864 | 483,802 | 488,739 | 6.4% | -1.5% | -1.0% |
| writers get, 8 thr, ops/s per thread | 9,272,765 | 8,936,120 | 9,524,410 | 9,062,044 | 8.9% | +3.0% | +5.1% |

36 figures. Median over the figures: +0.36% (median of rounds), +0.03% (best against best). Largest: +4.0% and +5.3%; smallest: -4.5% and -9.0%.
