| figure | A median | NI median | A best | NI best | A spread | slower, median of rounds | slower, best against best |
|---|---|---|---|---|---|---|---|
| get_cache: off, ns/op | 199.2 | 202.1 | 192.9 | 192.8 | 4.6% | +1.3% | -0.1% |
| get_cache: on, no draw wins, ns/op | 201.1 | 201.2 | 194.7 | 193.7 | 4.4% | +0.4% | -0.5% |
| get_cache: on, initial difficulty, ns/op | 200.3 | 201.9 | 195.2 | 194.6 | 4.3% | +1.3% | -0.3% |
| get_cache: on, every draw wins, ns/op | 202.7 | 207.2 | 198.4 | 199.4 | 4.9% | +1.7% | +0.5% |
| readers get_root, 1 thr, ops/s per thread | 5,209,326 | 5,520,707 | 5,410,633 | 5,615,473 | 10.7% | -4.8% | -3.6% |
| readers get_root, 2 thr, ops/s per thread | 1,995,246 | 1,995,152 | 2,019,703 | 2,024,952 | 1.8% | +0.0% | -0.3% |
| readers get_root, 4 thr, ops/s per thread | 1,008,983 | 1,021,460 | 1,014,604 | 1,028,500 | 1.3% | -1.6% | -1.4% |
| readers get_root, 8 thr, ops/s per thread | 266,437 | 269,239 | 269,280 | 279,012 | 4.5% | -1.3% | -3.5% |
| readers shared, 1 thr, ops/s per thread | 11,473,864 | 11,181,024 | 11,700,385 | 11,293,264 | 4.1% | +2.5% | +3.6% |
| readers shared, 2 thr, ops/s per thread | 11,268,546 | 11,026,383 | 11,507,576 | 11,169,711 | 3.8% | +2.1% | +3.0% |
| readers shared, 4 thr, ops/s per thread | 11,152,975 | 10,846,343 | 11,404,040 | 11,030,133 | 4.6% | +2.8% | +3.4% |
| readers shared, 8 thr, ops/s per thread | 11,217,910 | 10,862,426 | 11,263,850 | 10,975,960 | 2.2% | +3.3% | +2.6% |
| readers cursor, 1 thr, ops/s per thread | 1,819,272 | 1,832,840 | 1,859,607 | 1,864,587 | 6.4% | -0.4% | -0.3% |
| readers cursor, 2 thr, ops/s per thread | 1,663,710 | 1,700,150 | 1,771,630 | 1,730,057 | 13.5% | -2.2% | +2.4% |
| readers cursor, 4 thr, ops/s per thread | 1,387,959 | 1,388,079 | 1,516,375 | 1,478,848 | 13.2% | +1.4% | +2.5% |
| readers cursor, 8 thr, ops/s per thread | 640,885 | 644,385 | 673,033 | 656,878 | 7.0% | -0.2% | +2.5% |
| scan: write psitri::big::Transaction, ns/key | 562.2 | 566.9 | 555.9 | 561.4 | 19.4% | +0.1% | +1.0% |
| scan: scan psitri::big::Cursor, ns/key | 35.9 | 36.4 | 35.4 | 35.7 | 3.9% | +1.1% | +0.8% |
| scan: scan MergedCursor over it, ns/key | 42.6 | 41.8 | 41.5 | 41.3 | 5.2% | -1.9% | -0.5% |
| scan: get psitri::big::Tree, ns/key | 304.4 | 303.4 | 300.7 | 300.4 | 5.7% | -0.0% | -0.1% |
| scan: scan sal_art_ref::Cursor, ns/key | 21.4 | 21.2 | 21.0 | 21.0 | 2.8% | -0.5% | +0.0% |
| scan: get sal_art_ref::Tree, ns/key | 290.3 | 288.8 | 278.1 | 273.2 | 6.6% | +0.4% | -1.8% |
| write: sal_art_ref inserts, ops/s | 1,784,133 | 1,778,482 | 1,795,329 | 1,785,867 | 11.9% | +0.2% | +0.5% |
| write: sal_art_ref gets in a transaction, ops/s | 8,091,564 | 8,135,444 | 8,230,106 | 8,423,864 | 6.9% | -0.8% | -2.3% |
| writers insert, 1 thr, ops/s per thread | 1,876,870 | 1,876,815 | 1,898,242 | 1,892,922 | 4.2% | +0.4% | +0.3% |
| writers update, 1 thr, ops/s per thread | 2,030,604 | 2,036,446 | 2,059,592 | 2,043,276 | 2.6% | +0.3% | +0.8% |
| writers get, 1 thr, ops/s per thread | 10,858,334 | 10,708,972 | 11,084,036 | 10,835,429 | 4.1% | +1.3% | +2.3% |
| writers insert, 2 thr, ops/s per thread | 1,580,996 | 1,576,953 | 1,604,330 | 1,604,073 | 2.1% | +0.3% | +0.0% |
| writers update, 2 thr, ops/s per thread | 1,644,286 | 1,633,421 | 1,652,065 | 1,637,360 | 0.9% | +0.5% | +0.9% |
| writers get, 2 thr, ops/s per thread | 10,488,903 | 10,361,015 | 10,646,394 | 10,468,571 | 2.7% | +1.2% | +1.7% |
| writers insert, 4 thr, ops/s per thread | 1,255,503 | 1,255,040 | 1,284,836 | 1,281,897 | 13.9% | +0.6% | +0.2% |
| writers update, 4 thr, ops/s per thread | 1,012,114 | 1,017,917 | 1,027,103 | 1,033,117 | 11.6% | -0.7% | -0.6% |
| writers get, 4 thr, ops/s per thread | 9,643,968 | 9,470,155 | 9,760,111 | 9,539,134 | 4.3% | +2.0% | +2.3% |
| writers insert, 8 thr, ops/s per thread | 568,364 | 577,478 | 578,921 | 589,368 | 7.6% | -1.3% | -1.8% |
| writers update, 8 thr, ops/s per thread | 471,942 | 482,193 | 483,802 | 484,753 | 6.4% | -1.4% | -0.2% |
| writers get, 8 thr, ops/s per thread | 9,272,765 | 9,113,082 | 9,524,410 | 9,321,201 | 8.9% | +1.2% | +2.2% |

36 figures. Median over the figures: +0.37% (median of rounds), +0.26% (best against best). Largest: +3.3% and +3.6%; smallest: -4.8% and -3.6%.
