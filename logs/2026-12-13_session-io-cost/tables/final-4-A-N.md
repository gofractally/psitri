| figure | A median | N median | A best | N best | A spread | slower, median of rounds | slower, best against best |
|---|---|---|---|---|---|---|---|
| get_cache: off, ns/op | 199.2 | 198.3 | 192.9 | 193.3 | 4.6% | -1.2% | +0.2% |
| get_cache: on, no draw wins, ns/op | 201.1 | 196.2 | 194.7 | 193.9 | 4.4% | -1.8% | -0.4% |
| get_cache: on, initial difficulty, ns/op | 200.3 | 197.7 | 195.2 | 194.7 | 4.3% | -0.6% | -0.3% |
| get_cache: on, every draw wins, ns/op | 202.7 | 202.5 | 198.4 | 200.5 | 4.9% | -0.2% | +1.1% |
| readers get_root, 1 thr, ops/s per thread | 5,209,326 | 5,367,590 | 5,410,633 | 5,651,325 | 10.7% | -2.9% | -4.3% |
| readers get_root, 2 thr, ops/s per thread | 1,995,246 | 2,010,624 | 2,019,703 | 2,043,172 | 1.8% | -0.9% | -1.1% |
| readers get_root, 4 thr, ops/s per thread | 1,008,983 | 1,018,776 | 1,014,604 | 1,024,131 | 1.3% | -0.4% | -0.9% |
| readers get_root, 8 thr, ops/s per thread | 266,437 | 268,210 | 269,280 | 278,221 | 4.5% | -0.2% | -3.2% |
| readers shared, 1 thr, ops/s per thread | 11,473,864 | 11,581,427 | 11,700,385 | 11,751,749 | 4.1% | -0.7% | -0.4% |
| readers shared, 2 thr, ops/s per thread | 11,268,546 | 11,386,958 | 11,507,576 | 11,542,225 | 3.8% | -1.5% | -0.3% |
| readers shared, 4 thr, ops/s per thread | 11,152,975 | 11,237,676 | 11,404,040 | 11,411,020 | 4.6% | -0.3% | -0.1% |
| readers shared, 8 thr, ops/s per thread | 11,217,910 | 11,173,333 | 11,263,850 | 11,308,184 | 2.2% | +0.1% | -0.4% |
| readers cursor, 1 thr, ops/s per thread | 1,819,272 | 1,822,118 | 1,859,607 | 1,862,243 | 6.4% | +0.3% | -0.1% |
| readers cursor, 2 thr, ops/s per thread | 1,663,710 | 1,695,856 | 1,771,630 | 1,765,395 | 13.5% | -0.5% | +0.4% |
| readers cursor, 4 thr, ops/s per thread | 1,387,959 | 1,410,380 | 1,516,375 | 1,459,371 | 13.2% | -0.5% | +3.9% |
| readers cursor, 8 thr, ops/s per thread | 640,885 | 645,933 | 673,033 | 650,469 | 7.0% | -0.4% | +3.5% |
| scan: write psitri::big::Transaction, ns/key | 562.2 | 566.5 | 555.9 | 556.1 | 19.4% | -0.1% | +0.0% |
| scan: scan psitri::big::Cursor, ns/key | 35.9 | 36.6 | 35.4 | 35.7 | 3.9% | +1.1% | +0.8% |
| scan: scan MergedCursor over it, ns/key | 42.6 | 42.0 | 41.5 | 40.9 | 5.2% | -1.2% | -1.4% |
| scan: get psitri::big::Tree, ns/key | 304.4 | 299.6 | 300.7 | 291.7 | 5.7% | -2.4% | -3.0% |
| scan: scan sal_art_ref::Cursor, ns/key | 21.4 | 21.3 | 21.0 | 21.1 | 2.8% | -0.5% | +0.5% |
| scan: get sal_art_ref::Tree, ns/key | 290.3 | 287.9 | 278.1 | 277.3 | 6.6% | +0.6% | -0.3% |
| write: sal_art_ref inserts, ops/s | 1,784,133 | 1,786,387 | 1,795,329 | 1,792,268 | 11.9% | -0.2% | +0.2% |
| write: sal_art_ref gets in a transaction, ops/s | 8,091,564 | 8,171,824 | 8,230,106 | 8,239,404 | 6.9% | -0.6% | -0.1% |
| writers insert, 1 thr, ops/s per thread | 1,876,870 | 1,869,224 | 1,898,242 | 1,903,236 | 4.2% | +0.1% | -0.3% |
| writers update, 1 thr, ops/s per thread | 2,030,604 | 2,026,309 | 2,059,592 | 2,043,440 | 2.6% | +0.5% | +0.8% |
| writers get, 1 thr, ops/s per thread | 10,858,334 | 10,865,722 | 11,084,036 | 11,008,291 | 4.1% | +0.3% | +0.7% |
| writers insert, 2 thr, ops/s per thread | 1,580,996 | 1,577,597 | 1,604,330 | 1,592,694 | 2.1% | +0.9% | +0.7% |
| writers update, 2 thr, ops/s per thread | 1,644,286 | 1,635,971 | 1,652,065 | 1,650,320 | 0.9% | +0.4% | +0.1% |
| writers get, 2 thr, ops/s per thread | 10,488,903 | 10,527,548 | 10,646,394 | 10,612,848 | 2.7% | -0.2% | +0.3% |
| writers insert, 4 thr, ops/s per thread | 1,255,503 | 1,247,285 | 1,284,836 | 1,270,554 | 13.9% | +0.4% | +1.1% |
| writers update, 4 thr, ops/s per thread | 1,012,114 | 1,017,856 | 1,027,103 | 1,037,799 | 11.6% | -0.5% | -1.0% |
| writers get, 4 thr, ops/s per thread | 9,643,968 | 9,698,423 | 9,760,111 | 9,762,557 | 4.3% | -0.3% | -0.0% |
| writers insert, 8 thr, ops/s per thread | 568,364 | 577,534 | 578,921 | 583,440 | 7.6% | -1.5% | -0.8% |
| writers update, 8 thr, ops/s per thread | 471,942 | 481,949 | 483,802 | 485,693 | 6.4% | -1.2% | -0.4% |
| writers get, 8 thr, ops/s per thread | 9,272,765 | 9,347,210 | 9,524,410 | 9,410,446 | 8.9% | -0.4% | +1.2% |

36 figures. Median over the figures: -0.41% (median of rounds), -0.09% (best against best). Largest: +1.1% and +3.9%; smallest: -2.9% and -4.3%.
