| figure | A median | E1 median | A best | E1 best | A spread | slower, median of rounds | slower, best against best |
|---|---|---|---|---|---|---|---|
| readers get_root, 1 thr, ops/s per thread | 5,162,378 | 5,065,859 | 5,467,027 | 5,210,952 | 8.0% | +1.6% | +4.9% |
| readers get_root, 2 thr, ops/s per thread | 2,023,223 | 2,034,857 | 2,033,613 | 2,067,264 | 1.1% | -0.6% | -1.6% |
| readers get_root, 4 thr, ops/s per thread | 1,009,617 | 1,004,611 | 1,011,413 | 1,012,739 | 0.4% | +0.3% | -0.1% |
| readers get_root, 8 thr, ops/s per thread | 267,756 | 267,684 | 269,445 | 268,672 | 0.7% | +0.3% | +0.3% |
| readers shared, 1 thr, ops/s per thread | 11,532,925 | 11,149,464 | 11,620,556 | 11,311,294 | 1.5% | +3.3% | +2.7% |
| readers shared, 2 thr, ops/s per thread | 11,367,394 | 10,971,940 | 11,483,269 | 11,103,554 | 2.0% | +3.8% | +3.4% |
| readers shared, 4 thr, ops/s per thread | 11,176,097 | 10,732,287 | 11,245,872 | 10,937,872 | 1.5% | +4.4% | +2.8% |
| readers shared, 8 thr, ops/s per thread | 11,229,625 | 10,798,216 | 11,309,968 | 11,019,237 | 10.5% | +4.0% | +2.6% |
| readers cursor, 1 thr, ops/s per thread | 1,828,600 | 1,833,384 | 1,860,409 | 1,864,679 | 2.5% | -1.1% | -0.2% |
| readers cursor, 2 thr, ops/s per thread | 1,634,304 | 1,676,806 | 1,781,283 | 1,756,756 | 10.1% | -1.3% | +1.4% |
| readers cursor, 4 thr, ops/s per thread | 1,366,058 | 1,374,900 | 1,458,086 | 1,430,929 | 8.5% | -1.8% | +1.9% |
| readers cursor, 8 thr, ops/s per thread | 640,867 | 638,576 | 662,167 | 653,377 | 5.5% | +1.3% | +1.3% |
| scan: write psitri::big::Transaction, ns/key | 565.5 | 570.8 | 558.2 | 557.5 | 3.7% | +2.1% | -0.1% |
| scan: scan psitri::big::Cursor, ns/key | 36.8 | 38.1 | 35.7 | 38.0 | 3.3% | +5.0% | +6.4% |
| scan: scan MergedCursor over it, ns/key | 43.1 | 43.0 | 42.0 | 42.4 | 3.5% | +0.2% | +1.0% |
| scan: get psitri::big::Tree, ns/key | 302.5 | 298.9 | 289.1 | 285.6 | 5.6% | -1.2% | -1.2% |
| scan: scan sal_art_ref::Cursor, ns/key | 21.4 | 21.6 | 21.2 | 20.8 | 1.9% | +0.5% | -1.9% |
| scan: get sal_art_ref::Tree, ns/key | 286.7 | 276.1 | 283.4 | 265.7 | 2.0% | -3.3% | -6.2% |

18 figures. Median over the figures: +0.38% (median of rounds), +1.15% (best against best). Largest: +5.0% and +6.4%; smallest: -3.3% and -6.2%.
