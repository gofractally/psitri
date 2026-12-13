| figure | A median | C median | A best | C best | A spread | slower, median of rounds | slower, best against best |
|---|---|---|---|---|---|---|---|
| get_cache: off, ns/op | 192.4 | 195.6 | 187.8 | 195.0 | 4.3% | +1.7% | +3.8% |
| get_cache: on, no draw wins, ns/op | 191.1 | 195.7 | 189.5 | 193.4 | 3.8% | +2.8% | +2.1% |
| get_cache: on, initial difficulty, ns/op | 194.9 | 198.3 | 191.0 | 194.1 | 2.7% | +1.5% | +1.6% |
| get_cache: on, every draw wins, ns/op | 196.4 | 201.7 | 192.5 | 199.5 | 4.0% | +2.0% | +3.6% |
| readers get_root, 1 thr, ops/s per thread | 5,267,649 | 4,977,436 | 5,542,185 | 5,153,156 | 12.4% | +5.8% | +7.5% |
| readers get_root, 2 thr, ops/s per thread | 2,020,900 | 2,040,608 | 2,051,412 | 2,058,452 | 3.9% | -1.1% | -0.3% |
| readers get_root, 4 thr, ops/s per thread | 1,007,736 | 1,017,179 | 1,017,383 | 1,021,477 | 1.5% | -0.9% | -0.4% |
| readers get_root, 8 thr, ops/s per thread | 268,756 | 269,552 | 270,308 | 403,993 | 2.9% | -0.3% | -33.1% |
| readers shared, 1 thr, ops/s per thread | 11,591,634 | 10,510,555 | 11,666,425 | 10,701,912 | 1.9% | +10.3% | +9.0% |
| readers shared, 2 thr, ops/s per thread | 11,410,247 | 10,419,162 | 11,601,255 | 10,483,213 | 2.7% | +10.0% | +10.7% |
| readers shared, 4 thr, ops/s per thread | 11,251,345 | 10,266,683 | 11,359,713 | 10,395,633 | 2.7% | +9.7% | +9.3% |
| readers shared, 8 thr, ops/s per thread | 11,154,945 | 10,157,049 | 11,299,962 | 10,386,071 | 6.7% | +10.1% | +8.8% |
| readers cursor, 1 thr, ops/s per thread | 1,841,786 | 1,806,660 | 1,881,564 | 1,836,918 | 3.1% | +2.1% | +2.4% |
| readers cursor, 2 thr, ops/s per thread | 1,671,610 | 1,677,122 | 1,717,412 | 1,737,771 | 6.8% | -1.3% | -1.2% |
| readers cursor, 4 thr, ops/s per thread | 1,390,569 | 1,371,242 | 1,441,351 | 1,438,064 | 4.5% | +1.5% | +0.2% |
| readers cursor, 8 thr, ops/s per thread | 637,077 | 643,813 | 647,470 | 653,451 | 9.7% | -0.9% | -0.9% |
| scan: write psitri::big::Transaction, ns/key | 561.1 | 587.4 | 557.9 | 581.3 | 19.2% | +3.6% | +4.2% |
| scan: scan psitri::big::Cursor, ns/key | 35.8 | 37.7 | 35.2 | 37.1 | 2.5% | +6.1% | +5.4% |
| scan: scan MergedCursor over it, ns/key | 43.1 | 42.2 | 41.8 | 41.9 | 5.1% | -1.9% | +0.2% |
| scan: get psitri::big::Tree, ns/key | 301.1 | 300.1 | 295.7 | 295.0 | 3.0% | -0.3% | -0.2% |
| scan: scan sal_art_ref::Cursor, ns/key | 21.3 | 21.3 | 21.1 | 21.1 | 2.8% | +0.5% | +0.0% |
| scan: get sal_art_ref::Tree, ns/key | 284.0 | 284.3 | 270.7 | 266.3 | 6.0% | +0.1% | -1.6% |
| write: sal_art_ref inserts, ops/s | 1,785,929 | 1,697,140 | 1,796,581 | 1,708,542 | 1.9% | +5.2% | +5.2% |
| write: sal_art_ref gets in a transaction, ops/s | 8,206,548 | 8,090,514 | 8,318,037 | 8,212,541 | 4.0% | +1.9% | +1.3% |
| writers insert, 1 thr, ops/s per thread | 1,859,008 | 1,797,839 | 1,884,862 | 1,819,829 | 5.0% | +3.4% | +3.6% |
| writers update, 1 thr, ops/s per thread | 2,038,452 | 1,935,910 | 2,055,624 | 1,977,937 | 3.0% | +5.0% | +3.9% |
| writers get, 1 thr, ops/s per thread | 10,782,384 | 10,250,349 | 10,928,136 | 10,338,836 | 2.0% | +5.5% | +5.7% |
| writers insert, 2 thr, ops/s per thread | 1,575,162 | 1,539,272 | 1,605,207 | 1,566,958 | 4.9% | +2.9% | +2.4% |
| writers update, 2 thr, ops/s per thread | 1,628,484 | 1,577,725 | 1,651,285 | 1,581,114 | 4.1% | +3.2% | +4.4% |
| writers get, 2 thr, ops/s per thread | 10,504,162 | 9,918,230 | 10,599,512 | 9,944,895 | 1.4% | +6.2% | +6.6% |
| writers insert, 4 thr, ops/s per thread | 1,224,101 | 1,216,570 | 1,274,843 | 1,242,749 | 23.7% | -1.0% | +2.6% |
| writers update, 4 thr, ops/s per thread | 1,016,924 | 997,694 | 1,029,421 | 1,008,370 | 25.0% | +1.4% | +2.1% |
| writers get, 4 thr, ops/s per thread | 9,676,606 | 9,097,910 | 9,707,553 | 9,131,723 | 1.0% | +6.2% | +6.3% |
| writers insert, 8 thr, ops/s per thread | 572,832 | 543,693 | 585,073 | 583,180 | 9.1% | +0.6% | +0.3% |
| writers update, 8 thr, ops/s per thread | 475,658 | 454,136 | 485,453 | 481,783 | 8.4% | -0.2% | +0.8% |
| writers get, 8 thr, ops/s per thread | 9,312,294 | 8,702,257 | 9,404,466 | 8,830,742 | 4.1% | +7.6% | +6.5% |

36 figures. Median over the figures: +2.03% (median of rounds), +2.51% (best against best). Largest: +10.3% and +10.7%; smallest: -1.9% and -33.1%.
