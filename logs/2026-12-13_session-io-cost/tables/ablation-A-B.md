| figure | A median | B median | A best | B best | A spread | slower, median of rounds | slower, best against best |
|---|---|---|---|---|---|---|---|
| readers get_root, 1 thr, ops/s per thread | 5,162,378 | 4,876,351 | 5,467,027 | 5,186,854 | 8.0% | +5.9% | +5.4% |
| readers get_root, 2 thr, ops/s per thread | 2,023,223 | 2,141,390 | 2,033,613 | 2,190,796 | 1.1% | -5.3% | -7.2% |
| readers get_root, 4 thr, ops/s per thread | 1,009,617 | 1,026,364 | 1,011,413 | 1,035,408 | 0.4% | -1.5% | -2.3% |
| readers get_root, 8 thr, ops/s per thread | 267,756 | 279,308 | 269,445 | 281,792 | 0.7% | -3.6% | -4.4% |
| readers shared, 1 thr, ops/s per thread | 11,532,925 | 10,861,132 | 11,620,556 | 11,367,573 | 1.5% | +5.5% | +2.2% |
| readers shared, 2 thr, ops/s per thread | 11,367,394 | 10,756,920 | 11,483,269 | 11,154,467 | 2.0% | +6.0% | +2.9% |
| readers shared, 4 thr, ops/s per thread | 11,176,097 | 10,591,515 | 11,245,872 | 10,634,821 | 1.5% | +5.7% | +5.7% |
| readers shared, 8 thr, ops/s per thread | 11,229,625 | 10,499,841 | 11,309,968 | 10,585,510 | 10.5% | +7.1% | +6.8% |
| readers cursor, 1 thr, ops/s per thread | 1,828,600 | 1,821,004 | 1,860,409 | 1,845,538 | 2.5% | +0.2% | +0.8% |
| readers cursor, 2 thr, ops/s per thread | 1,634,304 | 1,664,458 | 1,781,283 | 1,707,807 | 10.1% | +0.2% | +4.3% |
| readers cursor, 4 thr, ops/s per thread | 1,366,058 | 1,402,628 | 1,458,086 | 1,438,367 | 8.5% | -2.9% | +1.4% |
| readers cursor, 8 thr, ops/s per thread | 640,867 | 648,859 | 662,167 | 655,397 | 5.5% | -1.8% | +1.0% |
| scan: write psitri::big::Transaction, ns/key | 565.5 | 564.3 | 558.2 | 552.6 | 3.7% | -0.2% | -1.0% |
| scan: scan psitri::big::Cursor, ns/key | 36.8 | 37.8 | 35.7 | 37.4 | 3.3% | +3.5% | +4.8% |
| scan: scan MergedCursor over it, ns/key | 43.1 | 42.6 | 42.0 | 41.8 | 3.5% | -1.2% | -0.5% |
| scan: get psitri::big::Tree, ns/key | 302.5 | 302.8 | 289.1 | 283.4 | 5.6% | +0.8% | -2.0% |
| scan: scan sal_art_ref::Cursor, ns/key | 21.4 | 21.1 | 21.2 | 20.7 | 1.9% | -1.4% | -2.4% |
| scan: get sal_art_ref::Tree, ns/key | 286.7 | 283.2 | 283.4 | 260.8 | 2.0% | -1.9% | -8.0% |

18 figures. Median over the figures: +0.00% (median of rounds), +0.92% (best against best). Largest: +7.1% and +6.8%; smallest: -5.3% and -8.0%.
