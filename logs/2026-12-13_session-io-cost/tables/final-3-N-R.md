| figure | N median | R median | N best | R best | N spread | slower, median of rounds | slower, best against best |
|---|---|---|---|---|---|---|---|
| get_cache: off, ns/op | 197.3 | 198.9 | 194.0 | 193.4 | 4.0% | +0.5% | -0.3% |
| get_cache: on, no draw wins, ns/op | 197.6 | 199.2 | 194.1 | 194.7 | 3.2% | +0.8% | +0.3% |
| get_cache: on, initial difficulty, ns/op | 198.3 | 199.6 | 194.2 | 195.3 | 3.8% | +1.1% | +0.6% |
| get_cache: on, every draw wins, ns/op | 202.4 | 204.6 | 197.0 | 197.3 | 4.3% | +0.3% | +0.2% |
| readers get_root, 1 thr, ops/s per thread | 5,433,888 | 5,403,589 | 5,813,845 | 5,839,475 | 36.1% | -0.8% | -0.4% |
| readers get_root, 2 thr, ops/s per thread | 2,008,214 | 2,005,472 | 2,050,342 | 2,098,560 | 4.7% | +0.0% | -2.3% |
| readers get_root, 4 thr, ops/s per thread | 1,017,044 | 1,018,916 | 1,025,783 | 1,030,529 | 9.0% | -0.1% | -0.5% |
| readers get_root, 8 thr, ops/s per thread | 269,530 | 269,614 | 279,799 | 270,647 | 5.9% | -0.1% | +3.4% |
| readers shared, 1 thr, ops/s per thread | 11,669,042 | 11,363,232 | 11,834,388 | 11,822,893 | 2.0% | +3.4% | +0.1% |
| readers shared, 2 thr, ops/s per thread | 11,495,767 | 11,151,574 | 11,636,043 | 11,519,471 | 2.1% | +3.1% | +1.0% |
| readers shared, 4 thr, ops/s per thread | 11,310,635 | 11,006,691 | 11,440,879 | 11,180,736 | 1.5% | +2.6% | +2.3% |
| readers shared, 8 thr, ops/s per thread | 11,219,725 | 10,978,101 | 11,348,648 | 11,058,292 | 2.2% | +2.4% | +2.6% |
| readers cursor, 1 thr, ops/s per thread | 1,840,125 | 1,845,159 | 1,865,254 | 1,863,255 | 5.2% | +0.3% | +0.1% |
| readers cursor, 2 thr, ops/s per thread | 1,700,195 | 1,701,124 | 1,786,454 | 1,736,264 | 10.5% | +1.9% | +2.9% |
| readers cursor, 4 thr, ops/s per thread | 1,414,323 | 1,389,176 | 1,512,807 | 1,520,446 | 12.7% | +0.4% | -0.5% |
| readers cursor, 8 thr, ops/s per thread | 635,976 | 642,780 | 667,271 | 650,172 | 7.5% | -0.1% | +2.6% |
| scan: write psitri::big::Transaction, ns/key | 565.8 | 562.9 | 553.8 | 554.5 | 3.6% | +0.5% | +0.1% |
| scan: scan psitri::big::Cursor, ns/key | 36.5 | 36.5 | 36.0 | 35.9 | 3.0% | -0.3% | -0.3% |
| scan: scan MergedCursor over it, ns/key | 41.7 | 41.4 | 41.4 | 41.0 | 4.3% | -1.0% | -1.0% |
| scan: get psitri::big::Tree, ns/key | 299.7 | 303.0 | 294.2 | 287.2 | 11.9% | -1.3% | -2.4% |
| scan: scan sal_art_ref::Cursor, ns/key | 21.3 | 21.3 | 21.1 | 20.9 | 3.3% | -0.5% | -0.9% |
| scan: get sal_art_ref::Tree, ns/key | 286.6 | 287.7 | 274.4 | 261.5 | 13.4% | +0.0% | -4.7% |
| write: sal_art_ref inserts, ops/s | 1,794,514 | 1,789,685 | 1,811,186 | 1,820,605 | 11.9% | +0.1% | -0.5% |
| write: sal_art_ref gets in a transaction, ops/s | 8,190,634 | 8,178,089 | 8,315,602 | 8,543,701 | 10.7% | -2.8% | -2.7% |
| writers insert, 1 thr, ops/s per thread | 1,853,029 | 1,872,591 | 1,881,735 | 1,892,265 | 8.5% | -0.3% | -0.6% |
| writers update, 1 thr, ops/s per thread | 2,026,488 | 2,018,043 | 2,046,061 | 2,042,030 | 2.2% | +0.0% | +0.2% |
| writers get, 1 thr, ops/s per thread | 10,920,143 | 10,856,742 | 10,992,803 | 11,111,830 | 3.7% | -0.0% | -1.1% |
| writers insert, 2 thr, ops/s per thread | 1,583,600 | 1,594,525 | 1,592,327 | 1,621,476 | 1.5% | -0.6% | -1.8% |
| writers update, 2 thr, ops/s per thread | 1,637,544 | 1,631,213 | 1,643,963 | 1,647,851 | 1.4% | +0.3% | -0.2% |
| writers get, 2 thr, ops/s per thread | 10,560,084 | 10,537,788 | 10,614,878 | 10,715,373 | 1.5% | +0.4% | -0.9% |
| writers insert, 4 thr, ops/s per thread | 1,259,876 | 1,244,176 | 1,285,876 | 1,281,786 | 19.5% | +1.3% | +0.3% |
| writers update, 4 thr, ops/s per thread | 1,008,439 | 1,016,105 | 1,033,098 | 1,043,687 | 25.0% | -1.0% | -1.0% |
| writers get, 4 thr, ops/s per thread | 9,722,155 | 9,666,933 | 9,824,026 | 9,719,822 | 1.6% | +0.5% | +1.1% |
| writers insert, 8 thr, ops/s per thread | 546,855 | 571,533 | 579,353 | 581,840 | 8.6% | -0.4% | -0.4% |
| writers update, 8 thr, ops/s per thread | 458,892 | 468,669 | 486,290 | 483,053 | 8.2% | +0.2% | +0.7% |
| writers get, 8 thr, ops/s per thread | 9,408,446 | 9,288,776 | 9,445,663 | 9,381,011 | 2.3% | +1.4% | +0.7% |

36 figures. Median over the figures: +0.13% (median of rounds), -0.26% (best against best). Largest: +3.4% and +3.4%; smallest: -2.8% and -4.7%.
