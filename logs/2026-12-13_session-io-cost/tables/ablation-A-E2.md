| figure | A median | E2 median | A best | E2 best | A spread | slower, median of rounds | slower, best against best |
|---|---|---|---|---|---|---|---|
| readers get_root, 1 thr, ops/s per thread | 5,162,378 | 4,643,782 | 5,467,027 | 5,283,449 | 8.0% | +11.2% | +3.5% |
| readers get_root, 2 thr, ops/s per thread | 2,023,223 | 2,028,223 | 2,033,613 | 2,167,900 | 1.1% | -0.2% | -6.2% |
| readers get_root, 4 thr, ops/s per thread | 1,009,617 | 1,004,911 | 1,011,413 | 1,012,056 | 0.4% | +0.5% | -0.1% |
| readers get_root, 8 thr, ops/s per thread | 267,756 | 266,854 | 269,445 | 282,187 | 0.7% | +0.7% | -4.5% |
| readers shared, 1 thr, ops/s per thread | 11,532,925 | 10,870,910 | 11,620,556 | 11,012,692 | 1.5% | +6.2% | +5.5% |
| readers shared, 2 thr, ops/s per thread | 11,367,394 | 10,759,008 | 11,483,269 | 10,845,937 | 2.0% | +6.0% | +5.9% |
| readers shared, 4 thr, ops/s per thread | 11,176,097 | 10,560,868 | 11,245,872 | 10,584,850 | 1.5% | +6.2% | +6.2% |
| readers shared, 8 thr, ops/s per thread | 11,229,625 | 9,918,333 | 11,309,968 | 10,582,149 | 10.5% | +6.9% | +6.9% |
| readers cursor, 1 thr, ops/s per thread | 1,828,600 | 1,832,628 | 1,860,409 | 1,856,288 | 2.5% | -0.0% | +0.2% |
| readers cursor, 2 thr, ops/s per thread | 1,634,304 | 1,691,759 | 1,781,283 | 1,756,756 | 10.1% | -3.1% | +1.4% |
| readers cursor, 4 thr, ops/s per thread | 1,366,058 | 1,392,511 | 1,458,086 | 1,481,805 | 8.5% | -2.0% | -1.6% |
| readers cursor, 8 thr, ops/s per thread | 640,867 | 633,855 | 662,167 | 661,995 | 5.5% | +2.6% | +0.0% |
| scan: write psitri::big::Transaction, ns/key | 565.5 | 572.8 | 558.2 | 563.4 | 3.7% | +0.8% | +0.9% |
| scan: scan psitri::big::Cursor, ns/key | 36.8 | 36.9 | 35.7 | 36.7 | 3.3% | +1.7% | +2.8% |
| scan: scan MergedCursor over it, ns/key | 43.1 | 41.5 | 42.0 | 40.5 | 3.5% | -3.6% | -3.6% |
| scan: get psitri::big::Tree, ns/key | 302.5 | 298.9 | 289.1 | 289.8 | 5.6% | -0.2% | +0.2% |
| scan: scan sal_art_ref::Cursor, ns/key | 21.4 | 21.1 | 21.2 | 20.6 | 1.9% | -1.4% | -2.8% |
| scan: get sal_art_ref::Tree, ns/key | 286.7 | 280.6 | 283.4 | 272.1 | 2.0% | -2.0% | -4.0% |

18 figures. Median over the figures: +0.60% (median of rounds), +0.23% (best against best). Largest: +11.2% and +6.9%; smallest: -3.6% and -6.2%.
