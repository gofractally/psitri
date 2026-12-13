| figure | A best | R best | A: runs near its best, their median | R: runs near its best, their median | slower, best against best | slower, median against median |
|---|---|---|---|---|---|---|
| get_cache: off, ns/op | 186.9 | 188.6 | 14 of 18, 191.5 | 9 of 18, 192.5 | +0.9% | +0.5% |
| get_cache: on, no draw wins, ns/op | 187.1 | 188.8 | 13 of 18, 191.6 | 12 of 18, 193.8 | +0.9% | +1.2% |
| get_cache: on, initial difficulty, ns/op | 186.7 | 188.8 | 11 of 18, 190.0 | 9 of 18, 194.0 | +1.1% | +2.1% |
| get_cache: on, every draw wins, ns/op | 190.4 | 193.1 | 12 of 18, 196.0 | 6 of 18, 197.3 | +1.4% | +0.7% |
| readers get_root, 1 thr, ops/s per thread | 5,737,598 | 5,823,901 | 2 of 18, 5,632,159 | 4 of 18, 5,585,054 | -1.5% | +0.8% |
| readers get_root, 2 thr, ops/s per thread | 2,178,634 | 2,041,256 | 1 of 18, 2,178,634 | 5 of 18, 2,007,619 | +6.7% | +8.5% |
| readers get_root, 4 thr, ops/s per thread | 1,095,669 | 1,021,732 | 1 of 18, 1,095,669 | 4 of 18, 1,014,382 | +7.2% | +8.0% |
| readers get_root, 8 thr, ops/s per thread | 270,792 | 378,891 | 5 of 18, 268,930 | 1 of 18, 378,891 | -28.5% | -29.0% |
| readers shared, 1 thr, ops/s per thread | 11,624,092 | 11,384,814 | 4 of 18, 11,482,920 | 4 of 18, 11,343,146 | +2.1% | +1.2% |
| readers shared, 2 thr, ops/s per thread | 11,580,559 | 11,331,214 | 4 of 18, 11,383,956 | 5 of 18, 11,271,527 | +2.2% | +1.0% |
| readers shared, 4 thr, ops/s per thread | 11,348,538 | 11,230,464 | 3 of 18, 11,278,517 | 3 of 18, 11,109,346 | +1.1% | +1.5% |
| readers shared, 8 thr, ops/s per thread | 11,343,069 | 8,742,961 | 3 of 18, 11,257,830 | 3 of 18, 8,502,769 | +29.7% | +32.4% |
| readers cursor, 1 thr, ops/s per thread | 1,847,283 | 1,818,429 | 3 of 18, 1,834,885 | 2 of 18, 1,816,158 | +1.6% | +1.0% |
| readers cursor, 2 thr, ops/s per thread | 1,701,545 | 1,681,986 | 2 of 18, 1,677,765 | 2 of 18, 1,677,580 | +1.2% | +0.0% |
| readers cursor, 4 thr, ops/s per thread | 1,362,772 | 1,406,331 | 3 of 18, 1,345,286 | 2 of 18, 1,393,674 | -3.1% | -3.5% |
| readers cursor, 8 thr, ops/s per thread | 649,791 | 668,264 | 3 of 18, 648,943 | 2 of 18, 668,126 | -2.8% | -2.9% |
| scan: write psitri::big::Transaction, ns/key | 555.3 | 561.5 | 2 of 18, 565.7 | 1 of 18, 561.5 | +1.1% | -0.7% |
| scan: scan psitri::big::Cursor, ns/key | 35.7 | 36.5 | 2 of 18, 35.7 | 1 of 18, 36.5 | +2.2% | +2.2% |
| scan: scan MergedCursor over it, ns/key | 42.9 | 41.9 | 3 of 18, 43.2 | 1 of 18, 41.9 | -2.3% | -3.0% |
| scan: get psitri::big::Tree, ns/key | 297.4 | 297.3 | 2 of 18, 297.9 | 1 of 18, 297.3 | -0.0% | -0.2% |
| scan: scan sal_art_ref::Cursor, ns/key | 21.1 | 21.3 | 6 of 18, 21.6 | 3 of 18, 21.6 | +0.9% | -0.2% |
| scan: get sal_art_ref::Tree, ns/key | 272.5 | 282.2 | 3 of 18, 284.1 | 4 of 18, 287.9 | +3.6% | +1.3% |
| write: sal_art_ref inserts, ops/s | 1,828,749 | 1,865,522 | 15 of 18, 1,801,769 | 15 of 18, 1,804,058 | -2.0% | -0.1% |
| write: sal_art_ref gets in a transaction, ops/s | 8,587,779 | 8,663,694 | 11 of 18, 8,446,008 | 9 of 18, 8,481,141 | -0.9% | -0.4% |
| writers insert, 1 thr, ops/s per thread | 1,895,297 | 1,874,528 | 3 of 18, 1,871,587 | 1 of 18, 1,874,528 | +1.1% | -0.2% |
| writers update, 1 thr, ops/s per thread | 2,085,582 | 2,029,926 | 3 of 18, 2,018,069 | 2 of 18, 2,021,612 | +2.7% | -0.2% |
| writers get, 1 thr, ops/s per thread | 10,807,176 | 11,011,528 | 3 of 18, 10,797,804 | 3 of 18, 10,901,978 | -1.9% | -1.0% |
| writers insert, 2 thr, ops/s per thread | 1,592,674 | 1,586,127 | 7 of 18, 1,576,768 | 4 of 18, 1,565,450 | +0.4% | +0.7% |
| writers update, 2 thr, ops/s per thread | 1,644,907 | 1,637,888 | 6 of 18, 1,617,568 | 4 of 18, 1,620,518 | +0.4% | -0.2% |
| writers get, 2 thr, ops/s per thread | 10,538,509 | 10,496,512 | 3 of 18, 10,449,482 | 1 of 18, 10,496,512 | +0.4% | -0.4% |
| writers insert, 4 thr, ops/s per thread | 1,251,574 | 1,259,254 | 1 of 18, 1,251,574 | 1 of 18, 1,259,254 | -0.6% | -0.6% |
| writers update, 4 thr, ops/s per thread | 1,003,925 | 1,015,536 | 1 of 18, 1,003,925 | 1 of 18, 1,015,536 | -1.1% | -1.1% |
| writers get, 4 thr, ops/s per thread | 9,703,425 | 9,635,300 | 2 of 18, 9,671,894 | 1 of 18, 9,635,300 | +0.7% | +0.4% |
| writers insert, 8 thr, ops/s per thread | 581,160 | 540,980 | 3 of 18, 581,109 | 1 of 18, 540,980 | +7.4% | +7.4% |
| writers update, 8 thr, ops/s per thread | 482,794 | 459,617 | 2 of 18, 481,172 | 1 of 18, 459,617 | +5.0% | +4.7% |
| writers get, 8 thr, ops/s per thread | 9,419,039 | 9,375,915 | 2 of 18, 9,253,174 | 1 of 18, 9,375,915 | +0.5% | -1.3% |

36 figures. Over the figures, best against best: median +0.93%, from -28.5% to +29.7%; median against median of the runs near the best: median +0.20%, from -29.0% to +32.4%.
