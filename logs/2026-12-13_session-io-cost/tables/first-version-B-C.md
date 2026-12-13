| figure | B median | C median | B best | C best | B spread | slower, median of rounds | slower, best against best |
|---|---|---|---|---|---|---|---|
| get_cache: off, ns/op | 194.9 | 195.6 | 190.8 | 195.0 | 3.6% | +0.9% | +2.2% |
| get_cache: on, no draw wins, ns/op | 194.6 | 195.7 | 190.7 | 193.4 | 3.5% | +1.4% | +1.4% |
| get_cache: on, initial difficulty, ns/op | 194.2 | 198.3 | 193.3 | 194.1 | 1.8% | +1.8% | +0.4% |
| get_cache: on, every draw wins, ns/op | 199.5 | 201.7 | 195.3 | 199.5 | 3.3% | +1.3% | +2.2% |
| readers get_root, 1 thr, ops/s per thread | 4,685,241 | 4,977,436 | 5,152,269 | 5,153,156 | 18.1% | -3.7% | -0.0% |
| readers get_root, 2 thr, ops/s per thread | 2,039,394 | 2,040,608 | 2,133,498 | 2,058,452 | 5.6% | -0.0% | +3.6% |
| readers get_root, 4 thr, ops/s per thread | 1,004,072 | 1,017,179 | 1,039,378 | 1,021,477 | 4.1% | -1.3% | +1.8% |
| readers get_root, 8 thr, ops/s per thread | 269,629 | 269,552 | 289,403 | 403,993 | 8.7% | +0.1% | -28.4% |
| readers shared, 1 thr, ops/s per thread | 10,842,460 | 10,510,555 | 11,071,225 | 10,701,912 | 2.8% | +3.3% | +3.5% |
| readers shared, 2 thr, ops/s per thread | 10,689,472 | 10,419,162 | 10,788,999 | 10,483,213 | 2.0% | +2.3% | +2.9% |
| readers shared, 4 thr, ops/s per thread | 10,565,633 | 10,266,683 | 10,584,781 | 10,395,633 | 1.1% | +2.9% | +1.8% |
| readers shared, 8 thr, ops/s per thread | 10,479,152 | 10,157,049 | 10,659,477 | 10,386,071 | 2.1% | +2.8% | +2.6% |
| readers cursor, 1 thr, ops/s per thread | 1,829,911 | 1,806,660 | 1,838,190 | 1,836,918 | 3.3% | +0.6% | +0.1% |
| readers cursor, 2 thr, ops/s per thread | 1,709,766 | 1,677,122 | 1,759,075 | 1,737,771 | 7.2% | +1.2% | +1.2% |
| readers cursor, 4 thr, ops/s per thread | 1,384,189 | 1,371,242 | 1,480,580 | 1,438,064 | 9.3% | +1.7% | +3.0% |
| readers cursor, 8 thr, ops/s per thread | 647,356 | 643,813 | 659,802 | 653,451 | 2.7% | +1.3% | +1.0% |
| scan: write psitri::big::Transaction, ns/key | 562.8 | 587.4 | 551.1 | 581.3 | 2.3% | +4.7% | +5.5% |
| scan: scan psitri::big::Cursor, ns/key | 37.8 | 37.7 | 37.6 | 37.1 | 2.9% | -0.5% | -1.3% |
| scan: scan MergedCursor over it, ns/key | 42.4 | 42.2 | 41.8 | 41.9 | 4.0% | -0.2% | +0.2% |
| scan: get psitri::big::Tree, ns/key | 298.2 | 300.1 | 292.2 | 295.0 | 3.7% | +1.4% | +1.0% |
| scan: scan sal_art_ref::Cursor, ns/key | 21.1 | 21.3 | 21.0 | 21.1 | 3.3% | +0.5% | +0.5% |
| scan: get sal_art_ref::Tree, ns/key | 286.5 | 284.3 | 274.7 | 266.3 | 6.4% | -1.6% | -3.1% |
| write: sal_art_ref inserts, ops/s | 1,797,285 | 1,697,140 | 1,810,209 | 1,708,542 | 1.1% | +5.9% | +6.0% |
| write: sal_art_ref gets in a transaction, ops/s | 8,150,311 | 8,090,514 | 8,345,930 | 8,212,541 | 9.4% | +1.6% | +1.6% |
| writers insert, 1 thr, ops/s per thread | 1,882,707 | 1,797,839 | 1,901,419 | 1,819,829 | 2.9% | +4.4% | +4.5% |
| writers update, 1 thr, ops/s per thread | 2,037,804 | 1,935,910 | 2,076,305 | 1,977,937 | 2.8% | +5.6% | +5.0% |
| writers get, 1 thr, ops/s per thread | 10,730,731 | 10,250,349 | 10,824,682 | 10,338,836 | 2.2% | +4.6% | +4.7% |
| writers insert, 2 thr, ops/s per thread | 1,588,729 | 1,539,272 | 1,612,742 | 1,566,958 | 3.9% | +3.8% | +2.9% |
| writers update, 2 thr, ops/s per thread | 1,636,068 | 1,577,725 | 1,642,724 | 1,581,114 | 4.1% | +3.9% | +3.9% |
| writers get, 2 thr, ops/s per thread | 10,315,055 | 9,918,230 | 10,457,320 | 9,944,895 | 3.5% | +4.5% | +5.2% |
| writers insert, 4 thr, ops/s per thread | 1,218,135 | 1,216,570 | 1,281,196 | 1,242,749 | 5.8% | +1.5% | +3.1% |
| writers update, 4 thr, ops/s per thread | 1,020,251 | 997,694 | 1,029,165 | 1,008,370 | 2.7% | +2.1% | +2.1% |
| writers get, 4 thr, ops/s per thread | 9,519,282 | 9,097,910 | 9,549,466 | 9,131,723 | 1.6% | +4.5% | +4.6% |
| writers insert, 8 thr, ops/s per thread | 541,606 | 543,693 | 575,128 | 583,180 | 7.0% | +0.4% | -1.4% |
| writers update, 8 thr, ops/s per thread | 452,558 | 454,136 | 483,074 | 481,783 | 77.5% | +0.4% | +0.3% |
| writers get, 8 thr, ops/s per thread | 9,103,955 | 8,702,257 | 9,245,205 | 8,830,742 | 3.7% | +4.6% | +4.7% |

36 figures. Median over the figures: +1.55% (median of rounds), +2.11% (best against best). Largest: +5.9% and +6.0%; smallest: -3.7% and -28.4%.
