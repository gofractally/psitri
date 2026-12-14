| figure | A median | RI median | A best | RI best | A spread | slower, median of rounds | slower, best against best |
|---|---|---|---|---|---|---|---|
| get_cache: off, ns/op | 199.2 | 200.9 | 192.9 | 196.0 | 4.6% | +0.5% | +1.6% |
| get_cache: on, no draw wins, ns/op | 201.1 | 200.6 | 194.7 | 195.4 | 4.4% | -0.2% | +0.4% |
| get_cache: on, initial difficulty, ns/op | 200.3 | 201.0 | 195.2 | 197.1 | 4.3% | +0.6% | +1.0% |
| get_cache: on, every draw wins, ns/op | 202.7 | 205.5 | 198.4 | 201.0 | 4.9% | +0.0% | +1.3% |
| readers get_root, 1 thr, ops/s per thread | 5,209,326 | 5,488,380 | 5,410,633 | 5,582,251 | 10.7% | -2.8% | -3.1% |
| readers get_root, 2 thr, ops/s per thread | 1,995,246 | 1,994,795 | 2,019,703 | 2,023,549 | 1.8% | +0.1% | -0.2% |
| readers get_root, 4 thr, ops/s per thread | 1,008,983 | 1,014,106 | 1,014,604 | 1,025,933 | 1.3% | -0.9% | -1.1% |
| readers get_root, 8 thr, ops/s per thread | 266,437 | 269,006 | 269,280 | 278,306 | 4.5% | -0.9% | -3.2% |
| readers shared, 1 thr, ops/s per thread | 11,473,864 | 11,020,973 | 11,700,385 | 11,263,128 | 4.1% | +4.9% | +3.9% |
| readers shared, 2 thr, ops/s per thread | 11,268,546 | 10,877,548 | 11,507,576 | 11,102,596 | 3.8% | +4.6% | +3.6% |
| readers shared, 4 thr, ops/s per thread | 11,152,975 | 10,751,874 | 11,404,040 | 11,108,839 | 4.6% | +4.6% | +2.7% |
| readers shared, 8 thr, ops/s per thread | 11,217,910 | 10,669,743 | 11,263,850 | 10,906,796 | 2.2% | +4.5% | +3.3% |
| readers cursor, 1 thr, ops/s per thread | 1,819,272 | 1,838,567 | 1,859,607 | 1,853,332 | 6.4% | -1.1% | +0.3% |
| readers cursor, 2 thr, ops/s per thread | 1,663,710 | 1,655,548 | 1,771,630 | 1,775,636 | 13.5% | +1.0% | -0.2% |
| readers cursor, 4 thr, ops/s per thread | 1,387,959 | 1,368,874 | 1,516,375 | 1,425,760 | 13.2% | +1.3% | +6.4% |
| readers cursor, 8 thr, ops/s per thread | 640,885 | 640,371 | 673,033 | 662,978 | 7.0% | -0.5% | +1.5% |
| scan: write psitri::big::Transaction, ns/key | 562.2 | 565.0 | 555.9 | 557.0 | 19.4% | +0.8% | +0.2% |
| scan: scan psitri::big::Cursor, ns/key | 35.9 | 36.1 | 35.4 | 35.5 | 3.9% | +0.3% | +0.3% |
| scan: scan MergedCursor over it, ns/key | 42.6 | 41.1 | 41.5 | 40.7 | 5.2% | -2.8% | -1.9% |
| scan: get psitri::big::Tree, ns/key | 304.4 | 306.2 | 300.7 | 295.7 | 5.7% | +0.6% | -1.7% |
| scan: scan sal_art_ref::Cursor, ns/key | 21.4 | 21.4 | 21.0 | 21.0 | 2.8% | -0.9% | +0.0% |
| scan: get sal_art_ref::Tree, ns/key | 290.3 | 285.7 | 278.1 | 277.9 | 6.6% | -0.6% | -0.1% |
| write: sal_art_ref inserts, ops/s | 1,784,133 | 1,782,835 | 1,795,329 | 1,821,852 | 11.9% | -0.2% | -1.5% |
| write: sal_art_ref gets in a transaction, ops/s | 8,091,564 | 8,030,744 | 8,230,106 | 8,192,667 | 6.9% | +1.3% | +0.5% |
| writers insert, 1 thr, ops/s per thread | 1,876,870 | 1,863,751 | 1,898,242 | 1,903,179 | 4.2% | +0.2% | -0.3% |
| writers update, 1 thr, ops/s per thread | 2,030,604 | 2,024,363 | 2,059,592 | 2,049,372 | 2.6% | +0.5% | +0.5% |
| writers get, 1 thr, ops/s per thread | 10,858,334 | 10,596,790 | 11,084,036 | 10,689,654 | 4.1% | +2.6% | +3.7% |
| writers insert, 2 thr, ops/s per thread | 1,580,996 | 1,578,554 | 1,604,330 | 1,609,520 | 2.1% | +0.9% | -0.3% |
| writers update, 2 thr, ops/s per thread | 1,644,286 | 1,633,082 | 1,652,065 | 1,646,225 | 0.9% | +0.7% | +0.4% |
| writers get, 2 thr, ops/s per thread | 10,488,903 | 10,261,639 | 10,646,394 | 10,384,657 | 2.7% | +2.1% | +2.5% |
| writers insert, 4 thr, ops/s per thread | 1,255,503 | 1,226,917 | 1,284,836 | 1,288,344 | 13.9% | +2.0% | -0.3% |
| writers update, 4 thr, ops/s per thread | 1,012,114 | 1,016,185 | 1,027,103 | 1,033,204 | 11.6% | -0.5% | -0.6% |
| writers get, 4 thr, ops/s per thread | 9,643,968 | 9,378,807 | 9,760,111 | 9,434,199 | 4.3% | +2.8% | +3.5% |
| writers insert, 8 thr, ops/s per thread | 568,364 | 575,253 | 578,921 | 584,728 | 7.6% | -1.1% | -1.0% |
| writers update, 8 thr, ops/s per thread | 471,942 | 479,440 | 483,802 | 485,794 | 6.4% | -0.4% | -0.4% |
| writers get, 8 thr, ops/s per thread | 9,272,765 | 8,830,636 | 9,524,410 | 9,143,937 | 8.9% | +4.3% | +4.2% |

36 figures. Median over the figures: +0.51% (median of rounds), +0.31% (best against best). Largest: +4.9% and +6.4%; smallest: -2.8% and -3.2%.
