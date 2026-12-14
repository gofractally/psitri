| figure | R median | RI median | R best | RI best | R spread | slower, median of rounds | slower, best against best |
|---|---|---|---|---|---|---|---|
| get_cache: off, ns/op | 199.8 | 200.9 | 196.7 | 196.0 | 4.1% | +0.9% | -0.4% |
| get_cache: on, no draw wins, ns/op | 198.4 | 200.6 | 193.9 | 195.4 | 5.9% | +0.9% | +0.8% |
| get_cache: on, initial difficulty, ns/op | 200.9 | 201.0 | 196.5 | 197.1 | 4.5% | -0.8% | +0.3% |
| get_cache: on, every draw wins, ns/op | 204.7 | 205.5 | 201.1 | 201.0 | 3.9% | -0.2% | -0.0% |
| readers get_root, 1 thr, ops/s per thread | 5,454,520 | 5,488,380 | 5,780,472 | 5,582,251 | 27.1% | +1.5% | +3.6% |
| readers get_root, 2 thr, ops/s per thread | 2,003,543 | 1,994,795 | 2,027,672 | 2,023,549 | 2.1% | +0.3% | +0.2% |
| readers get_root, 4 thr, ops/s per thread | 1,026,840 | 1,014,106 | 1,030,323 | 1,025,933 | 9.1% | +1.2% | +0.4% |
| readers get_root, 8 thr, ops/s per thread | 270,561 | 269,006 | 279,741 | 278,306 | 4.5% | +0.7% | +0.5% |
| readers shared, 1 thr, ops/s per thread | 11,307,895 | 11,020,973 | 11,478,037 | 11,263,128 | 2.5% | +2.7% | +1.9% |
| readers shared, 2 thr, ops/s per thread | 11,247,358 | 10,877,548 | 11,352,349 | 11,102,596 | 9.8% | +3.0% | +2.2% |
| readers shared, 4 thr, ops/s per thread | 10,988,991 | 10,751,874 | 11,261,480 | 11,108,839 | 7.3% | +2.3% | +1.4% |
| readers shared, 8 thr, ops/s per thread | 11,057,340 | 10,669,743 | 11,213,312 | 10,906,796 | 2.7% | +3.2% | +2.8% |
| readers cursor, 1 thr, ops/s per thread | 1,836,138 | 1,838,567 | 1,870,964 | 1,853,332 | 7.0% | +0.3% | +1.0% |
| readers cursor, 2 thr, ops/s per thread | 1,719,658 | 1,655,548 | 1,794,019 | 1,775,636 | 8.2% | +2.0% | +1.0% |
| readers cursor, 4 thr, ops/s per thread | 1,396,091 | 1,368,874 | 1,463,868 | 1,425,760 | 10.3% | +1.7% | +2.7% |
| readers cursor, 8 thr, ops/s per thread | 635,484 | 640,371 | 644,955 | 662,978 | 2.1% | -1.1% | -2.7% |
| scan: write psitri::big::Transaction, ns/key | 564.8 | 565.0 | 555.7 | 557.0 | 5.9% | -0.2% | +0.2% |
| scan: scan psitri::big::Cursor, ns/key | 36.4 | 36.1 | 36.1 | 35.5 | 3.0% | -0.5% | -1.7% |
| scan: scan MergedCursor over it, ns/key | 41.6 | 41.1 | 40.5 | 40.7 | 4.3% | -1.4% | +0.5% |
| scan: get psitri::big::Tree, ns/key | 300.8 | 306.2 | 290.8 | 295.7 | 9.4% | +1.6% | +1.7% |
| scan: scan sal_art_ref::Cursor, ns/key | 21.3 | 21.4 | 21.0 | 21.0 | 6.6% | +0.9% | +0.0% |
| scan: get sal_art_ref::Tree, ns/key | 285.7 | 285.7 | 282.8 | 277.9 | 3.2% | -1.1% | -1.7% |
| write: sal_art_ref inserts, ops/s | 1,779,308 | 1,782,835 | 1,803,827 | 1,821,852 | 10.1% | +0.1% | -1.0% |
| write: sal_art_ref gets in a transaction, ops/s | 8,154,686 | 8,030,744 | 8,236,260 | 8,192,667 | 4.1% | +2.3% | +0.5% |
| writers insert, 1 thr, ops/s per thread | 1,877,880 | 1,863,751 | 1,910,690 | 1,903,179 | 9.9% | +0.8% | +0.4% |
| writers update, 1 thr, ops/s per thread | 2,010,693 | 2,024,363 | 2,041,685 | 2,049,372 | 3.2% | -0.6% | -0.4% |
| writers get, 1 thr, ops/s per thread | 10,815,959 | 10,596,790 | 11,036,555 | 10,689,654 | 3.2% | +2.1% | +3.2% |
| writers insert, 2 thr, ops/s per thread | 1,590,381 | 1,578,554 | 1,611,131 | 1,609,520 | 3.8% | -0.0% | +0.1% |
| writers update, 2 thr, ops/s per thread | 1,629,725 | 1,633,082 | 1,641,219 | 1,646,225 | 1.3% | -0.4% | -0.3% |
| writers get, 2 thr, ops/s per thread | 10,515,180 | 10,261,639 | 10,565,256 | 10,384,657 | 1.3% | +2.5% | +1.7% |
| writers insert, 4 thr, ops/s per thread | 1,244,620 | 1,226,917 | 1,297,597 | 1,288,344 | 7.5% | +0.7% | +0.7% |
| writers update, 4 thr, ops/s per thread | 1,022,626 | 1,016,185 | 1,037,354 | 1,033,204 | 6.4% | +0.8% | +0.4% |
| writers get, 4 thr, ops/s per thread | 9,663,646 | 9,378,807 | 9,768,733 | 9,434,199 | 2.6% | +2.9% | +3.5% |
| writers insert, 8 thr, ops/s per thread | 578,069 | 575,253 | 582,012 | 584,728 | 10.1% | +0.5% | -0.5% |
| writers update, 8 thr, ops/s per thread | 478,975 | 479,440 | 485,556 | 485,794 | 77.7% | -1.0% | -0.0% |
| writers get, 8 thr, ops/s per thread | 9,263,734 | 8,830,636 | 9,408,966 | 9,143,937 | 3.3% | +4.9% | +2.9% |

36 figures. Median over the figures: +0.80% (median of rounds), +0.46% (best against best). Largest: +4.9% and +3.6%; smallest: -1.4% and -2.7%.
