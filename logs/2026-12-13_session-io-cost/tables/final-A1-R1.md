| figure | A1 best | R1 best | A1: runs near its best, their median | R1: runs near its best, their median | slower, best against best | slower, median against median |
|---|---|---|---|---|---|---|
| get_cache: off, ns/op | 190.4 | 189.7 | 10 of 18, 195.4 | 12 of 18, 193.8 | -0.4% | -0.8% |
| get_cache: on, no draw wins, ns/op | 189.9 | 190.8 | 12 of 18, 195.7 | 12 of 18, 194.5 | +0.5% | -0.6% |
| get_cache: on, initial difficulty, ns/op | 190.2 | 190.4 | 12 of 18, 193.8 | 12 of 18, 193.9 | +0.1% | +0.1% |
| get_cache: on, every draw wins, ns/op | 193.2 | 194.9 | 12 of 18, 198.2 | 13 of 18, 198.9 | +0.9% | +0.3% |
| readers get_root, 1 thr, ops/s per thread | 5,502,831 | 5,925,656 | 3 of 18, 5,380,308 | 1 of 18, 5,925,656 | -7.1% | -9.2% |
| readers get_root, 2 thr, ops/s per thread | 2,206,923 | 2,080,976 | 1 of 18, 2,206,923 | 5 of 18, 2,052,800 | +6.1% | +7.5% |
| readers get_root, 4 thr, ops/s per thread | 1,125,616 | 1,039,697 | 1 of 18, 1,125,616 | 5 of 18, 1,020,792 | +8.3% | +10.3% |
| readers get_root, 8 thr, ops/s per thread | 274,651 | 436,569 | 3 of 18, 271,195 | 1 of 18, 436,569 | -37.1% | -37.9% |
| readers shared, 1 thr, ops/s per thread | 12,153,625 | 11,766,581 | 2 of 18, 12,111,052 | 2 of 18, 11,757,392 | +3.3% | +3.0% |
| readers shared, 2 thr, ops/s per thread | 12,038,142 | 11,645,899 | 2 of 18, 12,016,616 | 3 of 18, 11,584,534 | +3.4% | +3.7% |
| readers shared, 4 thr, ops/s per thread | 11,877,963 | 11,540,387 | 2 of 18, 11,804,301 | 2 of 18, 11,536,402 | +2.9% | +2.3% |
| readers shared, 8 thr, ops/s per thread | 11,822,053 | 11,519,079 | 1 of 18, 11,822,053 | 2 of 18, 11,442,476 | +2.6% | +3.3% |
| readers cursor, 1 thr, ops/s per thread | 1,813,532 | 1,836,803 | 1 of 18, 1,813,532 | 2 of 18, 1,815,104 | -1.3% | -0.1% |
| readers cursor, 2 thr, ops/s per thread | 1,741,019 | 1,691,581 | 2 of 18, 1,706,122 | 1 of 18, 1,691,581 | +2.9% | +0.9% |
| readers cursor, 4 thr, ops/s per thread | 1,360,485 | 1,413,141 | 2 of 18, 1,343,034 | 1 of 18, 1,413,141 | -3.7% | -5.0% |
| readers cursor, 8 thr, ops/s per thread | 621,862 | 673,847 | 1 of 18, 621,862 | 1 of 18, 673,847 | -7.7% | -7.7% |
| scan: write psitri::big::Transaction, ns/key | 579.0 | 582.4 | 1 of 18, 579.0 | 2 of 18, 586.6 | +0.6% | +1.3% |
| scan: scan psitri::big::Cursor, ns/key | 36.4 | 36.8 | 1 of 18, 36.4 | 2 of 18, 37.1 | +1.1% | +2.1% |
| scan: scan MergedCursor over it, ns/key | 41.5 | 42.3 | 1 of 18, 41.5 | 2 of 18, 42.7 | +1.9% | +2.9% |
| scan: get psitri::big::Tree, ns/key | 302.6 | 295.7 | 1 of 18, 302.6 | 1 of 18, 295.7 | -2.3% | -2.3% |
| scan: scan sal_art_ref::Cursor, ns/key | 22.9 | 23.3 | 4 of 18, 23.1 | 6 of 18, 23.4 | +1.7% | +1.3% |
| scan: get sal_art_ref::Tree, ns/key | 263.4 | 280.6 | 1 of 18, 263.4 | 4 of 18, 284.0 | +6.5% | +7.8% |
| write: sal_art_ref inserts, ops/s | 1,826,987 | 1,843,252 | 13 of 18, 1,807,204 | 15 of 18, 1,806,480 | -0.9% | +0.0% |
| write: sal_art_ref gets in a transaction, ops/s | 8,584,066 | 8,575,278 | 11 of 18, 8,372,682 | 12 of 18, 8,366,830 | +0.1% | +0.1% |
| writers insert, 1 thr, ops/s per thread | 1,838,785 | 1,810,665 | 1 of 18, 1,838,785 | 1 of 18, 1,810,665 | +1.6% | +1.6% |
| writers update, 1 thr, ops/s per thread | 2,042,100 | 2,045,587 | 1 of 18, 2,042,100 | 2 of 18, 2,033,662 | -0.2% | +0.4% |
| writers get, 1 thr, ops/s per thread | 11,017,204 | 10,724,622 | 1 of 18, 11,017,204 | 3 of 18, 10,510,546 | +2.7% | +4.8% |
| writers insert, 2 thr, ops/s per thread | 1,590,458 | 1,611,526 | 3 of 18, 1,576,780 | 4 of 18, 1,579,604 | -1.3% | -0.2% |
| writers update, 2 thr, ops/s per thread | 1,628,599 | 1,614,130 | 1 of 18, 1,628,599 | 4 of 18, 1,605,828 | +0.9% | +1.4% |
| writers get, 2 thr, ops/s per thread | 10,603,607 | 10,273,469 | 1 of 18, 10,603,607 | 2 of 18, 10,244,642 | +3.2% | +3.5% |
| writers insert, 4 thr, ops/s per thread | 1,281,710 | 1,245,196 | 1 of 18, 1,281,710 | 1 of 18, 1,245,196 | +2.9% | +2.9% |
| writers update, 4 thr, ops/s per thread | 1,022,307 | 1,007,185 | 1 of 18, 1,022,307 | 1 of 18, 1,007,185 | +1.5% | +1.5% |
| writers get, 4 thr, ops/s per thread | 9,653,786 | 9,476,998 | 1 of 18, 9,653,786 | 2 of 18, 9,474,654 | +1.9% | +1.9% |
| writers insert, 8 thr, ops/s per thread | 576,551 | 579,266 | 1 of 18, 576,551 | 2 of 18, 568,968 | -0.5% | +1.3% |
| writers update, 8 thr, ops/s per thread | 456,119 | 475,362 | 1 of 18, 456,119 | 2 of 18, 475,068 | -4.0% | -4.0% |
| writers get, 8 thr, ops/s per thread | 9,191,282 | 8,926,293 | 1 of 18, 9,191,282 | 1 of 18, 8,926,293 | +3.0% | +3.0% |

36 figures. Over the figures, best against best: median +1.00%, from -37.1% to +8.3%; median against median of the runs near the best: median +1.32%, from -37.9% to +10.3%.
