| figure | A median | R median | A best | R best | A spread | slower, median of rounds | slower, best against best |
|---|---|---|---|---|---|---|---|
| get_cache: off, ns/op | 199.2 | 199.8 | 192.9 | 196.7 | 4.6% | +1.4% | +2.0% |
| get_cache: on, no draw wins, ns/op | 201.1 | 198.4 | 194.7 | 193.9 | 4.4% | -1.1% | -0.4% |
| get_cache: on, initial difficulty, ns/op | 200.3 | 200.9 | 195.2 | 196.5 | 4.3% | +1.3% | +0.7% |
| get_cache: on, every draw wins, ns/op | 202.7 | 204.7 | 198.4 | 201.1 | 4.9% | +0.8% | +1.4% |
| readers get_root, 1 thr, ops/s per thread | 5,209,326 | 5,454,520 | 5,410,633 | 5,780,472 | 10.7% | -6.1% | -6.4% |
| readers get_root, 2 thr, ops/s per thread | 1,995,246 | 2,003,543 | 2,019,703 | 2,027,672 | 1.8% | -0.2% | -0.4% |
| readers get_root, 4 thr, ops/s per thread | 1,008,983 | 1,026,840 | 1,014,604 | 1,030,323 | 1.3% | -1.6% | -1.5% |
| readers get_root, 8 thr, ops/s per thread | 266,437 | 270,561 | 269,280 | 279,741 | 4.5% | -1.9% | -3.7% |
| readers shared, 1 thr, ops/s per thread | 11,473,864 | 11,307,895 | 11,700,385 | 11,478,037 | 4.1% | +1.2% | +1.9% |
| readers shared, 2 thr, ops/s per thread | 11,268,546 | 11,247,358 | 11,507,576 | 11,352,349 | 3.8% | +0.8% | +1.4% |
| readers shared, 4 thr, ops/s per thread | 11,152,975 | 10,988,991 | 11,404,040 | 11,261,480 | 4.6% | +1.3% | +1.3% |
| readers shared, 8 thr, ops/s per thread | 11,217,910 | 11,057,340 | 11,263,850 | 11,213,312 | 2.2% | +1.3% | +0.5% |
| readers cursor, 1 thr, ops/s per thread | 1,819,272 | 1,836,138 | 1,859,607 | 1,870,964 | 6.4% | +0.0% | -0.6% |
| readers cursor, 2 thr, ops/s per thread | 1,663,710 | 1,719,658 | 1,771,630 | 1,794,019 | 13.5% | -4.1% | -1.2% |
| readers cursor, 4 thr, ops/s per thread | 1,387,959 | 1,396,091 | 1,516,375 | 1,463,868 | 13.2% | -0.3% | +3.6% |
| readers cursor, 8 thr, ops/s per thread | 640,885 | 635,484 | 673,033 | 644,955 | 7.0% | +0.4% | +4.4% |
| scan: write psitri::big::Transaction, ns/key | 562.2 | 564.8 | 555.9 | 555.7 | 19.4% | -0.5% | -0.0% |
| scan: scan psitri::big::Cursor, ns/key | 35.9 | 36.4 | 35.4 | 36.1 | 3.9% | +1.1% | +2.0% |
| scan: scan MergedCursor over it, ns/key | 42.6 | 41.6 | 41.5 | 40.5 | 5.2% | -3.2% | -2.4% |
| scan: get psitri::big::Tree, ns/key | 304.4 | 300.8 | 300.7 | 290.8 | 5.7% | -0.9% | -3.3% |
| scan: scan sal_art_ref::Cursor, ns/key | 21.4 | 21.3 | 21.0 | 21.0 | 2.8% | -0.9% | +0.0% |
| scan: get sal_art_ref::Tree, ns/key | 290.3 | 285.7 | 278.1 | 282.8 | 6.6% | -0.8% | +1.7% |
| write: sal_art_ref inserts, ops/s | 1,784,133 | 1,779,308 | 1,795,329 | 1,803,827 | 11.9% | -0.1% | -0.5% |
| write: sal_art_ref gets in a transaction, ops/s | 8,091,564 | 8,154,686 | 8,230,106 | 8,236,260 | 6.9% | -0.8% | -0.1% |
| writers insert, 1 thr, ops/s per thread | 1,876,870 | 1,877,880 | 1,898,242 | 1,910,690 | 4.2% | -0.2% | -0.7% |
| writers update, 1 thr, ops/s per thread | 2,030,604 | 2,010,693 | 2,059,592 | 2,041,685 | 2.6% | +0.5% | +0.9% |
| writers get, 1 thr, ops/s per thread | 10,858,334 | 10,815,959 | 11,084,036 | 11,036,555 | 4.1% | -0.7% | +0.4% |
| writers insert, 2 thr, ops/s per thread | 1,580,996 | 1,590,381 | 1,604,330 | 1,611,131 | 2.1% | +0.3% | -0.4% |
| writers update, 2 thr, ops/s per thread | 1,644,286 | 1,629,725 | 1,652,065 | 1,641,219 | 0.9% | +0.7% | +0.7% |
| writers get, 2 thr, ops/s per thread | 10,488,903 | 10,515,180 | 10,646,394 | 10,565,256 | 2.7% | -0.3% | +0.8% |
| writers insert, 4 thr, ops/s per thread | 1,255,503 | 1,244,620 | 1,284,836 | 1,297,597 | 13.9% | +1.0% | -1.0% |
| writers update, 4 thr, ops/s per thread | 1,012,114 | 1,022,626 | 1,027,103 | 1,037,354 | 11.6% | -1.3% | -1.0% |
| writers get, 4 thr, ops/s per thread | 9,643,968 | 9,663,646 | 9,760,111 | 9,768,733 | 4.3% | -0.3% | -0.1% |
| writers insert, 8 thr, ops/s per thread | 568,364 | 578,069 | 578,921 | 582,012 | 7.6% | -0.7% | -0.5% |
| writers update, 8 thr, ops/s per thread | 471,942 | 478,975 | 483,802 | 485,556 | 6.4% | -0.1% | -0.4% |
| writers get, 8 thr, ops/s per thread | 9,272,765 | 9,263,734 | 9,524,410 | 9,408,966 | 8.9% | -0.1% | +1.2% |

36 figures. Median over the figures: -0.17% (median of rounds), -0.06% (best against best). Largest: +1.4% and +4.4%; smallest: -6.1% and -6.4%.
