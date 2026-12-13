| figure | N1 median | R1 median | N1 best | R1 best | N1 spread | slower, median of rounds | slower, best against best |
|---|---|---|---|---|---|---|---|
| get_cache: off, ns/op | 199.2 | 198.2 | 194.5 | 194.6 | 4.3% | +0.1% | +0.1% |
| get_cache: on, no draw wins, ns/op | 198.3 | 199.2 | 195.4 | 195.2 | 4.8% | +0.5% | -0.1% |
| get_cache: on, initial difficulty, ns/op | 199.0 | 198.9 | 196.0 | 196.2 | 4.1% | -0.2% | +0.1% |
| get_cache: on, every draw wins, ns/op | 202.1 | 203.1 | 199.5 | 200.7 | 4.4% | +0.2% | +0.6% |
| readers get_root, 1 thr, ops/s per thread | 5,399,780 | 5,465,068 | 5,645,579 | 5,575,977 | 29.1% | +0.2% | +1.2% |
| readers get_root, 2 thr, ops/s per thread | 2,048,126 | 2,057,237 | 2,062,350 | 2,078,680 | 2.9% | -0.5% | -0.8% |
| readers get_root, 4 thr, ops/s per thread | 1,041,724 | 1,039,391 | 1,045,720 | 1,044,196 | 8.7% | +0.2% | +0.1% |
| readers get_root, 8 thr, ops/s per thread | 272,605 | 272,952 | 424,439 | 275,660 | 57.0% | -0.6% | +54.0% |
| readers shared, 1 thr, ops/s per thread | 11,660,988 | 11,901,271 | 11,945,585 | 12,116,017 | 3.0% | -1.4% | -1.4% |
| readers shared, 2 thr, ops/s per thread | 11,493,454 | 11,733,780 | 11,603,733 | 12,068,219 | 2.0% | -2.1% | -3.8% |
| readers shared, 4 thr, ops/s per thread | 11,355,849 | 11,639,271 | 11,530,289 | 11,799,678 | 4.0% | -2.4% | -2.3% |
| readers shared, 8 thr, ops/s per thread | 11,385,509 | 11,553,580 | 11,531,972 | 11,679,697 | 2.2% | -0.4% | -1.3% |
| readers cursor, 1 thr, ops/s per thread | 1,843,642 | 1,829,971 | 1,863,839 | 1,859,198 | 1.6% | +1.2% | +0.2% |
| readers cursor, 2 thr, ops/s per thread | 1,696,464 | 1,656,009 | 1,730,050 | 1,782,676 | 7.1% | +1.8% | -3.0% |
| readers cursor, 4 thr, ops/s per thread | 1,396,666 | 1,362,490 | 1,507,488 | 1,461,012 | 14.8% | +4.2% | +3.2% |
| readers cursor, 8 thr, ops/s per thread | 642,081 | 643,257 | 658,736 | 651,692 | 5.2% | -0.2% | +1.1% |
| scan: write psitri::big::Transaction, ns/key | 582.4 | 583.7 | 578.2 | 576.5 | 3.4% | -0.2% | -0.3% |
| scan: scan psitri::big::Cursor, ns/key | 37.0 | 37.1 | 36.6 | 36.7 | 1.9% | +0.5% | +0.3% |
| scan: scan MergedCursor over it, ns/key | 42.1 | 42.6 | 41.5 | 42.2 | 4.8% | +1.2% | +1.7% |
| scan: get psitri::big::Tree, ns/key | 298.1 | 298.3 | 292.3 | 293.6 | 5.4% | +0.6% | +0.4% |
| scan: scan sal_art_ref::Cursor, ns/key | 22.9 | 23.0 | 22.8 | 22.4 | 2.6% | +0.0% | -1.8% |
| scan: get sal_art_ref::Tree, ns/key | 288.7 | 286.3 | 275.1 | 280.3 | 10.9% | -0.5% | +1.9% |
| write: sal_art_ref inserts, ops/s | 1,785,664 | 1,786,230 | 1,794,940 | 1,795,033 | 2.0% | -0.0% | -0.0% |
| write: sal_art_ref gets in a transaction, ops/s | 8,153,822 | 8,093,859 | 8,213,055 | 8,324,182 | 8.6% | +0.4% | -1.3% |
| writers insert, 1 thr, ops/s per thread | 1,877,915 | 1,876,155 | 1,903,674 | 1,898,585 | 11.3% | -0.1% | +0.3% |
| writers update, 1 thr, ops/s per thread | 2,017,583 | 2,020,694 | 2,041,179 | 2,030,871 | 2.2% | -0.2% | +0.5% |
| writers get, 1 thr, ops/s per thread | 10,859,517 | 10,797,627 | 10,928,647 | 11,009,914 | 2.4% | -0.5% | -0.7% |
| writers insert, 2 thr, ops/s per thread | 1,584,231 | 1,564,712 | 1,596,585 | 1,602,554 | 1.8% | +1.5% | -0.4% |
| writers update, 2 thr, ops/s per thread | 1,620,331 | 1,623,892 | 1,631,629 | 1,631,870 | 1.7% | -0.5% | -0.0% |
| writers get, 2 thr, ops/s per thread | 10,450,347 | 10,430,983 | 10,618,405 | 10,512,107 | 2.7% | +0.5% | +1.0% |
| writers insert, 4 thr, ops/s per thread | 1,249,095 | 1,261,495 | 1,288,452 | 1,289,961 | 5.7% | -0.3% | -0.1% |
| writers update, 4 thr, ops/s per thread | 1,021,174 | 1,010,112 | 1,033,298 | 1,030,872 | 2.2% | +0.6% | +0.2% |
| writers get, 4 thr, ops/s per thread | 9,623,588 | 9,567,569 | 9,674,318 | 9,727,600 | 1.4% | +0.1% | -0.5% |
| writers insert, 8 thr, ops/s per thread | 575,904 | 574,964 | 582,134 | 596,940 | 9.3% | +0.2% | -2.5% |
| writers update, 8 thr, ops/s per thread | 480,211 | 480,697 | 482,224 | 485,018 | 82.5% | -1.0% | -0.6% |
| writers get, 8 thr, ops/s per thread | 9,172,906 | 9,208,947 | 9,449,428 | 9,288,325 | 5.9% | -0.5% | +1.7% |

36 figures. Median over the figures: -0.01% (median of rounds), +0.02% (best against best). Largest: +4.2% and +54.0%; smallest: -2.4% and -3.8%.
