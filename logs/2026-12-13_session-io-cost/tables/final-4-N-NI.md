| figure | N median | NI median | N best | NI best | N spread | slower, median of rounds | slower, best against best |
|---|---|---|---|---|---|---|---|
| get_cache: off, ns/op | 198.3 | 202.1 | 193.3 | 192.8 | 4.5% | +1.8% | -0.3% |
| get_cache: on, no draw wins, ns/op | 196.2 | 201.2 | 193.9 | 193.7 | 3.3% | +1.7% | -0.1% |
| get_cache: on, initial difficulty, ns/op | 197.7 | 201.9 | 194.7 | 194.6 | 3.8% | +1.6% | -0.1% |
| get_cache: on, every draw wins, ns/op | 202.5 | 207.2 | 200.5 | 199.4 | 2.5% | +1.8% | -0.5% |
| readers get_root, 1 thr, ops/s per thread | 5,367,590 | 5,520,707 | 5,651,325 | 5,615,473 | 8.3% | -3.5% | +0.6% |
| readers get_root, 2 thr, ops/s per thread | 2,010,624 | 1,995,152 | 2,043,172 | 2,024,952 | 3.9% | +0.6% | +0.9% |
| readers get_root, 4 thr, ops/s per thread | 1,018,776 | 1,021,460 | 1,024,131 | 1,028,500 | 3.5% | -0.5% | -0.4% |
| readers get_root, 8 thr, ops/s per thread | 268,210 | 269,239 | 278,221 | 279,012 | 6.6% | -0.2% | -0.3% |
| readers shared, 1 thr, ops/s per thread | 11,581,427 | 11,181,024 | 11,751,749 | 11,293,264 | 2.7% | +3.6% | +4.1% |
| readers shared, 2 thr, ops/s per thread | 11,386,958 | 11,026,383 | 11,542,225 | 11,169,711 | 3.0% | +3.3% | +3.3% |
| readers shared, 4 thr, ops/s per thread | 11,237,676 | 10,846,343 | 11,411,020 | 11,030,133 | 3.9% | +3.4% | +3.5% |
| readers shared, 8 thr, ops/s per thread | 11,173,333 | 10,862,426 | 11,308,184 | 10,975,960 | 1.9% | +2.7% | +3.0% |
| readers cursor, 1 thr, ops/s per thread | 1,822,118 | 1,832,840 | 1,862,243 | 1,864,587 | 4.5% | -0.7% | -0.1% |
| readers cursor, 2 thr, ops/s per thread | 1,695,856 | 1,700,150 | 1,765,395 | 1,730,057 | 9.9% | +0.6% | +2.0% |
| readers cursor, 4 thr, ops/s per thread | 1,410,380 | 1,388,079 | 1,459,371 | 1,478,848 | 7.0% | +3.3% | -1.3% |
| readers cursor, 8 thr, ops/s per thread | 645,933 | 644,385 | 650,469 | 656,878 | 3.0% | -0.2% | -1.0% |
| scan: write psitri::big::Transaction, ns/key | 566.5 | 566.9 | 556.1 | 561.4 | 2.6% | +0.6% | +1.0% |
| scan: scan psitri::big::Cursor, ns/key | 36.6 | 36.4 | 35.7 | 35.7 | 5.7% | -0.5% | +0.0% |
| scan: scan MergedCursor over it, ns/key | 42.0 | 41.8 | 40.9 | 41.3 | 6.2% | -0.5% | +1.0% |
| scan: get psitri::big::Tree, ns/key | 299.6 | 303.4 | 291.7 | 300.4 | 13.4% | +1.8% | +3.0% |
| scan: scan sal_art_ref::Cursor, ns/key | 21.3 | 21.2 | 21.1 | 21.0 | 2.3% | -0.5% | -0.5% |
| scan: get sal_art_ref::Tree, ns/key | 287.9 | 288.8 | 277.3 | 273.2 | 7.0% | -0.3% | -1.5% |
| write: sal_art_ref inserts, ops/s | 1,786,387 | 1,778,482 | 1,792,268 | 1,785,867 | 1.0% | +0.3% | +0.4% |
| write: sal_art_ref gets in a transaction, ops/s | 8,171,824 | 8,135,444 | 8,239,404 | 8,423,864 | 6.1% | +0.4% | -2.2% |
| writers insert, 1 thr, ops/s per thread | 1,869,224 | 1,876,815 | 1,903,236 | 1,892,922 | 3.0% | +0.0% | +0.5% |
| writers update, 1 thr, ops/s per thread | 2,026,309 | 2,036,446 | 2,043,440 | 2,043,276 | 2.5% | -0.3% | +0.0% |
| writers get, 1 thr, ops/s per thread | 10,865,722 | 10,708,972 | 11,008,291 | 10,835,429 | 2.9% | +1.0% | +1.6% |
| writers insert, 2 thr, ops/s per thread | 1,577,597 | 1,576,953 | 1,592,694 | 1,604,073 | 2.3% | -0.0% | -0.7% |
| writers update, 2 thr, ops/s per thread | 1,635,971 | 1,633,421 | 1,650,320 | 1,637,360 | 1.3% | +0.6% | +0.8% |
| writers get, 2 thr, ops/s per thread | 10,527,548 | 10,361,015 | 10,612,848 | 10,468,571 | 2.2% | +1.3% | +1.4% |
| writers insert, 4 thr, ops/s per thread | 1,247,285 | 1,255,040 | 1,270,554 | 1,281,897 | 4.8% | -0.6% | -0.9% |
| writers update, 4 thr, ops/s per thread | 1,017,856 | 1,017,917 | 1,037,799 | 1,033,117 | 13.3% | +0.3% | +0.5% |
| writers get, 4 thr, ops/s per thread | 9,698,423 | 9,470,155 | 9,762,557 | 9,539,134 | 1.5% | +2.6% | +2.3% |
| writers insert, 8 thr, ops/s per thread | 577,534 | 577,478 | 583,440 | 589,368 | 7.6% | +0.3% | -1.0% |
| writers update, 8 thr, ops/s per thread | 481,949 | 482,193 | 485,693 | 484,753 | 33.4% | +0.1% | +0.2% |
| writers get, 8 thr, ops/s per thread | 9,347,210 | 9,113,082 | 9,410,446 | 9,321,201 | 2.3% | +3.1% | +1.0% |

36 figures. Median over the figures: +0.52% (median of rounds), +0.28% (best against best). Largest: +3.6% and +4.1%; smallest: -3.5% and -2.2%.
