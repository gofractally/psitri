| figure | A median | E3 median | A best | E3 best | A spread | slower, median of rounds | slower, best against best |
|---|---|---|---|---|---|---|---|
| readers get_root, 1 thr, ops/s per thread | 5,162,378 | 4,794,559 | 5,467,027 | 4,844,460 | 8.0% | +10.4% | +12.9% |
| readers get_root, 2 thr, ops/s per thread | 2,023,223 | 2,018,616 | 2,033,613 | 2,044,233 | 1.1% | -0.0% | -0.5% |
| readers get_root, 4 thr, ops/s per thread | 1,009,617 | 1,001,012 | 1,011,413 | 1,005,829 | 0.4% | +1.0% | +0.6% |
| readers get_root, 8 thr, ops/s per thread | 267,756 | 266,999 | 269,445 | 276,955 | 0.7% | +0.8% | -2.7% |
| readers shared, 1 thr, ops/s per thread | 11,532,925 | 10,825,818 | 11,620,556 | 10,904,105 | 1.5% | +6.5% | +6.6% |
| readers shared, 2 thr, ops/s per thread | 11,367,394 | 10,711,164 | 11,483,269 | 10,778,780 | 2.0% | +6.1% | +6.5% |
| readers shared, 4 thr, ops/s per thread | 11,176,097 | 10,508,551 | 11,245,872 | 10,583,233 | 1.5% | +6.4% | +6.3% |
| readers shared, 8 thr, ops/s per thread | 11,229,625 | 10,495,048 | 11,309,968 | 10,548,973 | 10.5% | +6.9% | +7.2% |
| readers cursor, 1 thr, ops/s per thread | 1,828,600 | 1,821,362 | 1,860,409 | 1,869,227 | 2.5% | +0.1% | -0.5% |
| readers cursor, 2 thr, ops/s per thread | 1,634,304 | 1,657,934 | 1,781,283 | 1,699,117 | 10.1% | -1.8% | +4.8% |
| readers cursor, 4 thr, ops/s per thread | 1,366,058 | 1,372,020 | 1,458,086 | 1,484,123 | 8.5% | -0.4% | -1.8% |
| readers cursor, 8 thr, ops/s per thread | 640,867 | 639,526 | 662,167 | 654,305 | 5.5% | +0.2% | +1.2% |
| scan: write psitri::big::Transaction, ns/key | 565.5 | 570.3 | 558.2 | 560.8 | 3.7% | +0.5% | +0.5% |
| scan: scan psitri::big::Cursor, ns/key | 36.8 | 36.6 | 35.7 | 36.5 | 3.3% | +0.3% | +2.2% |
| scan: scan MergedCursor over it, ns/key | 43.1 | 41.0 | 42.0 | 40.6 | 3.5% | -5.6% | -3.3% |
| scan: get psitri::big::Tree, ns/key | 302.5 | 311.7 | 289.1 | 292.2 | 5.6% | +3.8% | +1.1% |
| scan: scan sal_art_ref::Cursor, ns/key | 21.4 | 21.3 | 21.2 | 21.1 | 1.9% | +0.5% | -0.5% |
| scan: get sal_art_ref::Tree, ns/key | 286.7 | 281.5 | 283.4 | 279.4 | 2.0% | -1.4% | -1.4% |

18 figures. Median over the figures: +0.47% (median of rounds), +0.81% (best against best). Largest: +10.4% and +12.9%; smallest: -5.6% and -3.3%.
