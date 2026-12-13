| figure | A1 median | R1 median | A1 best | R1 best | A1 spread | slower, median of rounds | slower, best against best |
|---|---|---|---|---|---|---|---|
| get_cache: off, ns/op | 198.4 | 198.2 | 196.2 | 194.6 | 3.9% | +0.2% | -0.8% |
| get_cache: on, no draw wins, ns/op | 198.6 | 199.2 | 195.7 | 195.2 | 4.6% | +0.2% | -0.3% |
| get_cache: on, initial difficulty, ns/op | 199.4 | 198.9 | 196.1 | 196.2 | 4.0% | -0.3% | +0.1% |
| get_cache: on, every draw wins, ns/op | 201.9 | 203.1 | 200.3 | 200.7 | 2.0% | +0.5% | +0.2% |
| readers get_root, 1 thr, ops/s per thread | 5,197,390 | 5,465,068 | 5,359,962 | 5,575,977 | 8.4% | -4.3% | -3.9% |
| readers get_root, 2 thr, ops/s per thread | 2,027,164 | 2,057,237 | 2,392,589 | 2,078,680 | 19.7% | -1.5% | +15.1% |
| readers get_root, 4 thr, ops/s per thread | 1,023,825 | 1,039,391 | 1,210,263 | 1,044,196 | 19.1% | -1.5% | +15.9% |
| readers get_root, 8 thr, ops/s per thread | 270,425 | 272,952 | 298,771 | 275,660 | 10.8% | -0.6% | +8.4% |
| readers shared, 1 thr, ops/s per thread | 12,193,946 | 11,901,271 | 12,262,993 | 12,116,017 | 1.8% | +1.7% | +1.2% |
| readers shared, 2 thr, ops/s per thread | 12,014,274 | 11,733,780 | 12,140,707 | 12,068,219 | 3.7% | +2.9% | +0.6% |
| readers shared, 4 thr, ops/s per thread | 11,887,851 | 11,639,271 | 11,939,262 | 11,799,678 | 3.3% | +2.2% | +1.2% |
| readers shared, 8 thr, ops/s per thread | 11,773,510 | 11,553,580 | 11,861,741 | 11,679,697 | 8.3% | +1.7% | +1.6% |
| readers cursor, 1 thr, ops/s per thread | 1,831,150 | 1,829,971 | 1,869,391 | 1,859,198 | 5.5% | +1.1% | +0.5% |
| readers cursor, 2 thr, ops/s per thread | 1,685,784 | 1,656,009 | 1,822,671 | 1,782,676 | 17.6% | +0.8% | +2.2% |
| readers cursor, 4 thr, ops/s per thread | 1,396,060 | 1,362,490 | 1,483,844 | 1,461,012 | 14.2% | +1.3% | +1.6% |
| readers cursor, 8 thr, ops/s per thread | 639,297 | 643,257 | 657,169 | 651,692 | 5.9% | -1.8% | +0.8% |
| scan: write psitri::big::Transaction, ns/key | 590.6 | 583.7 | 581.0 | 576.5 | 3.7% | -0.8% | -0.8% |
| scan: scan psitri::big::Cursor, ns/key | 36.6 | 37.1 | 36.3 | 36.7 | 2.5% | +1.4% | +1.1% |
| scan: scan MergedCursor over it, ns/key | 41.6 | 42.6 | 40.9 | 42.2 | 4.8% | +2.4% | +3.2% |
| scan: get psitri::big::Tree, ns/key | 298.7 | 298.3 | 294.2 | 293.6 | 3.2% | +0.4% | -0.2% |
| scan: scan sal_art_ref::Cursor, ns/key | 23.2 | 23.0 | 22.7 | 22.4 | 2.6% | -0.4% | -1.3% |
| scan: get sal_art_ref::Tree, ns/key | 289.9 | 286.3 | 278.9 | 280.3 | 5.7% | -0.8% | +0.5% |
| write: sal_art_ref inserts, ops/s | 1,796,036 | 1,786,230 | 1,800,253 | 1,795,033 | 0.8% | +0.4% | +0.3% |
| write: sal_art_ref gets in a transaction, ops/s | 8,135,841 | 8,093,859 | 8,270,347 | 8,324,182 | 6.3% | +0.5% | -0.6% |
| writers insert, 1 thr, ops/s per thread | 1,849,255 | 1,876,155 | 1,884,545 | 1,898,585 | 3.5% | -0.9% | -0.7% |
| writers update, 1 thr, ops/s per thread | 2,018,212 | 2,020,694 | 2,055,550 | 2,030,871 | 3.3% | +0.7% | +1.2% |
| writers get, 1 thr, ops/s per thread | 10,899,760 | 10,797,627 | 11,436,394 | 11,009,914 | 5.8% | +1.3% | +3.9% |
| writers insert, 2 thr, ops/s per thread | 1,572,734 | 1,564,712 | 1,604,486 | 1,602,554 | 4.6% | +0.1% | +0.1% |
| writers update, 2 thr, ops/s per thread | 1,622,806 | 1,623,892 | 1,643,702 | 1,631,870 | 4.0% | +0.0% | +0.7% |
| writers get, 2 thr, ops/s per thread | 10,658,402 | 10,430,983 | 10,771,325 | 10,512,107 | 2.4% | +2.2% | +2.5% |
| writers insert, 4 thr, ops/s per thread | 1,210,789 | 1,261,495 | 1,273,522 | 1,289,961 | 18.4% | -5.4% | -1.3% |
| writers update, 4 thr, ops/s per thread | 1,014,714 | 1,010,112 | 1,031,251 | 1,030,872 | 20.2% | -0.2% | +0.0% |
| writers get, 4 thr, ops/s per thread | 9,744,313 | 9,567,569 | 9,828,790 | 9,727,600 | 1.4% | +1.6% | +1.0% |
| writers insert, 8 thr, ops/s per thread | 542,612 | 574,964 | 580,504 | 596,940 | 9.7% | -0.6% | -2.8% |
| writers update, 8 thr, ops/s per thread | 455,930 | 480,697 | 484,630 | 485,018 | 8.0% | -0.7% | -0.1% |
| writers get, 8 thr, ops/s per thread | 9,337,759 | 9,208,947 | 9,507,624 | 9,288,325 | 5.5% | +1.4% | +2.4% |

36 figures. Median over the figures: +0.33% (median of rounds), +0.57% (best against best). Largest: +2.9% and +15.9%; smallest: -5.4% and -3.9%.
