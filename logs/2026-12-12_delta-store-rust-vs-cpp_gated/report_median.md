statistic: median
inputs identical in both languages: yes
check sums identical in both languages: yes
measured in Rust but not in C++: nothing
samples per cell: [5]

### 16-byte keys, 32-byte values: no view or mark ever taken (ns per operation, median)

1-minute load average when each invocation started: 6.4 to 7.9

| operation | 100: Rust | C++ | ratio | 10,000: Rust | C++ | ratio | 1,000,000: Rust | C++ | ratio |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| put new, random order | 87.6 | 30.6 | 2.9x | 196 | 45.3 | 4.3x | 833 | 117 | 7.1x |
| put new, ascending order | 74.5 | 21.6 | 3.4x | 135 | 32.6 | 4.2x | 711 | 106 | 6.7x |
| replace (put existing) | 85.8 | 20.4 | 4.2x | 207 | 28.5 | 7.3x | 1122 | 206 | 5.4x |
| erase existing (tombstone over value) | 79.3 | 14.2 | 5.6x | 193 | 24.7 | 7.8x | 1411 | 177 | 8.0x |
| erase absent (new tombstone) | 105 | 24.2 | 4.3x | 258 | 42.8 | 6.0x | 1396 | 162 | 8.6x |
| find hit | 15.8 | 6.56 | 2.4x | 119 | 10.6 | 11.3x | 904 | 69.1 | 13.1x |
| find miss | 18.5 | 8.83 | 2.1x | 126 | 15.8 | 7.9x | 874 | 52.3 | 16.7x |
| at_or_after, key absent | 84.9 | 11.6 | 7.3x | 216 | 23.3 | 9.2x | 939 | 134 | 7.0x |
| at_or_after, key present | 77.6 | 12.4 | 6.3x | 188 | 18.8 | 10.0x | 895 | 132 | 6.8x |
| forward walk, per entry | 6.03 | 3.02 | 2.0x | 10.6 | 6.27 | 1.7x | 48.6 | 19.2 | 2.5x |
| reverse walk, per entry | 6.72 | 2.44 | 2.8x | 10.1 | 6.08 | 1.7x | 47.4 | 19.9 | 2.4x |
| clear, per entry | 18.4 | 0.06 | 307.0x | 27.0 | 0.00 | - | 117 | 0.00 | - |
| freeze(), per call | 3.62 | 0.66 | 5.5x | 3.75 | 0.71 | 5.3x | 4.16 | 0.42 | 9.9x |
| save(), per call | 3.63 | 0.72 | 5.0x | 3.92 | 0.83 | 4.7x | 4.17 | 0.84 | 5.0x |

### 16-byte keys, 32-byte values: a view or mark outstanding during the writes (ns per operation, median)

1-minute load average when each invocation started: 6.4 to 7.9

| operation | 100: Rust | C++ | ratio | 10,000: Rust | C++ | ratio | 1,000,000: Rust | C++ | ratio |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| put new, random order | 131 | 32.1 | 4.1x | 278 | 52.3 | 5.3x | 1115 | 183 | 6.1x |
| replace | 101 | 24.4 | 4.1x | 198 | 37.1 | 5.3x | 1062 | 200 | 5.3x |
| erase existing | 93.7 | 22.9 | 4.1x | 197 | 34.8 | 5.7x | 1015 | 211 | 4.8x |
| put new, save() every 16 | 231 | 47.3 | 4.9x | 640 | 92.9 | 6.9x | 1939 | 602 | 3.2x |
| replace, save() every 16 | 162 | 37.0 | 4.4x | 521 | 74.9 | 7.0x | 1837 | 362 | 5.1x |

### 16-byte keys, 32-byte values: Rust allocations per operation (count / bytes requested)

| operation | 100 | 10,000 | 1,000,000 |
|---|---:|---:|---:|
| put new, random order | 3.00 / 168 | 3.00 / 168 | 3.00 / 168 |
| put new, ascending order | 3.00 / 168 | 3.00 / 168 | 3.00 / 168 |
| replace (put existing) | 2.00 / 112 | 2.00 / 112 | 2.00 / 112 |
| erase existing (tombstone over value) | 2.00 / 48 | 2.00 / 48 | 2.00 / 48 |
| erase absent (new tombstone) | 3.00 / 104 | 3.00 / 104 | 3.00 / 104 |
| find hit | 0.00 / 0 | 0.00 / 0 | 0.00 / 0 |
| find miss | 0.00 / 0 | 0.00 / 0 | 0.00 / 0 |
| at_or_after, key absent | 2.00 / 96 | 3.00 / 224 | 4.00 / 480 |
| at_or_after, key present | 1.85 / 86 | 2.97 / 221 | 3.93 / 463 |
| forward walk, per entry | 0.02 / 1 | 0.00 / 0 | 0.00 / 0 |
| reverse walk, per entry | 0.02 / 1 | 0.00 / 0 | 0.00 / 0 |
| clear, per entry | 0.00 / 0 | 0.00 / 0 | 0.00 / 0 |
| freeze(), per call | 0.00 / 0 | 0.00 / 0 | 0.00 / 0 |
| save(), per call | 0.00 / 0 | 0.00 / 0 | 0.00 / 0 |
| with view: put new, random order | 3.93 / 220 | 3.87 / 217 | 3.87 / 216 |
| with view: replace | 3.00 / 168 | 3.00 / 168 | 3.00 / 168 |
| with view: erase existing | 3.00 / 104 | 3.00 / 104 | 3.00 / 104 |
| with view: put new, save() every 16 | 6.92 / 388 | 13.83 / 774 | 20.59 / 1153 |
| with view: replace, save() every 16 | 4.51 / 253 | 10.60 / 594 | 17.34 / 971 |

### 16-byte keys, 32-byte values: memory, bytes per entry

| figure | 100: Rust | C++ | 10,000: Rust | C++ | 1,000,000: Rust | C++ |
|---|---:|---:|---:|---:|---:|---:|
| bytes_after_fill | 104 | 152 | 104 | 176 | 104 | 187 |
| heap_live_after_fill | 124 | - | 120 | - | 120 | - |
| bytes_held_after_fill | - | 152 | - | 176 | - | 187 |
| bytes_after_ascending_fill | 104 | 154 | 104 | 172 | 104 | 177 |
| bytes_after_fill_replace | 152 | 280 | 152 | 304 | 152 | 315 |
| heap_live_after_fill_replace | 124 | - | 120 | - | 120 | - |
| bytes_after_fill_replace_erase_erase | 240 | 410 | 240 | 447 | 240 | 487 |
| view_put_new_bytes_added | 156 | 152 | 153 | 188 | 152 | 213 |
| view_replace_bytes_added | 104 | 151 | 104 | 167 | 104 | 166 |
| view_erase_bytes_added | 72 | 151 | 72 | 167 | 72 | 166 |
| save16_put_new_bytes_added | 324 | 274 | 710 | 1422 | 1089 | 2545 |
| save16_replace_bytes_added | 189 | 232 | 530 | 1005 | 907 | 2113 |

### 48-byte keys, 32-byte values: no view or mark ever taken (ns per operation, median)

1-minute load average when each invocation started: 5.6 to 7.4

| operation | 100: Rust | C++ | ratio | 10,000: Rust | C++ | ratio | 1,000,000: Rust | C++ | ratio |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| put new, random order | 77.8 | 36.2 | 2.1x | 204 | 47.0 | 4.3x | 997 | 121 | 8.3x |
| put new, ascending order | 77.6 | 27.0 | 2.9x | 137 | 37.9 | 3.6x | 638 | 150 | 4.3x |
| replace (put existing) | 76.6 | 25.7 | 3.0x | 251 | 36.4 | 6.9x | 1381 | 227 | 6.1x |
| erase existing (tombstone over value) | 78.1 | 18.2 | 4.3x | 204 | 28.8 | 7.1x | 1504 | 207 | 7.3x |
| erase absent (new tombstone) | 92.4 | 32.7 | 2.8x | 257 | 43.9 | 5.9x | 1643 | 199 | 8.2x |
| find hit | 12.8 | 6.55 | 2.0x | 132 | 11.7 | 11.4x | 1251 | 70.5 | 17.8x |
| find miss | 15.2 | 9.97 | 1.5x | 135 | 16.9 | 8.0x | 1116 | 51.1 | 21.8x |
| at_or_after, key absent | 72.2 | 12.5 | 5.8x | 228 | 24.3 | 9.4x | 1241 | 129 | 9.6x |
| at_or_after, key present | 69.0 | 13.4 | 5.2x | 203 | 21.6 | 9.4x | 1316 | 154 | 8.5x |
| forward walk, per entry | 5.38 | 3.00 | 1.8x | 13.1 | 6.35 | 2.1x | 59.7 | 19.7 | 3.0x |
| reverse walk, per entry | 6.08 | 2.44 | 2.5x | 13.9 | 6.19 | 2.3x | 63.1 | 20.6 | 3.1x |
| clear, per entry | 19.2 | 0.06 | 320.7x | 28.2 | 0.00 | - | 114 | 0.00 | - |
| freeze(), per call | 3.53 | 0.66 | 5.3x | 4.21 | 0.71 | 5.9x | 3.34 | 0.42 | 8.0x |
| save(), per call | 3.63 | 0.73 | 5.0x | 4.04 | 0.83 | 4.9x | 4.17 | 0.83 | 5.0x |

### 48-byte keys, 32-byte values: a view or mark outstanding during the writes (ns per operation, median)

1-minute load average when each invocation started: 5.6 to 7.4

| operation | 100: Rust | C++ | ratio | 10,000: Rust | C++ | ratio | 1,000,000: Rust | C++ | ratio |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| put new, random order | 117 | 40.0 | 2.9x | 281 | 54.2 | 5.2x | 1305 | 197 | 6.6x |
| replace | 92.0 | 30.7 | 3.0x | 207 | 43.9 | 4.7x | 1325 | 239 | 5.5x |
| erase existing | 91.1 | 28.9 | 3.2x | 260 | 41.1 | 6.3x | 1169 | 225 | 5.2x |
| put new, save() every 16 | 219 | 61.4 | 3.6x | 655 | 98.8 | 6.6x | 2112 | 612 | 3.5x |
| replace, save() every 16 | 153 | 45.5 | 3.4x | 581 | 83.1 | 7.0x | 1882 | 386 | 4.9x |

### 48-byte keys, 32-byte values: Rust allocations per operation (count / bytes requested)

| operation | 100 | 10,000 | 1,000,000 |
|---|---:|---:|---:|
| put new, random order | 3.00 / 232 | 3.00 / 232 | 3.00 / 232 |
| put new, ascending order | 3.00 / 232 | 3.00 / 232 | 3.00 / 232 |
| replace (put existing) | 2.00 / 176 | 2.00 / 176 | 2.00 / 176 |
| erase existing (tombstone over value) | 2.00 / 112 | 2.00 / 112 | 2.00 / 112 |
| erase absent (new tombstone) | 3.00 / 168 | 3.00 / 168 | 3.00 / 168 |
| find hit | 0.00 / 0 | 0.00 / 0 | 0.00 / 0 |
| find miss | 0.00 / 0 | 0.00 / 0 | 0.00 / 0 |
| at_or_after, key absent | 2.00 / 96 | 3.00 / 224 | 4.00 / 480 |
| at_or_after, key present | 1.85 / 86 | 2.97 / 221 | 3.93 / 463 |
| forward walk, per entry | 0.02 / 1 | 0.00 / 0 | 0.00 / 0 |
| reverse walk, per entry | 0.02 / 1 | 0.00 / 0 | 0.00 / 0 |
| clear, per entry | 0.00 / 0 | 0.00 / 0 | 0.00 / 0 |
| freeze(), per call | 0.00 / 0 | 0.00 / 0 | 0.00 / 0 |
| save(), per call | 0.00 / 0 | 0.00 / 0 | 0.00 / 0 |
| with view: put new, random order | 3.93 / 284 | 3.87 / 281 | 3.87 / 280 |
| with view: replace | 3.00 / 232 | 3.00 / 232 | 3.00 / 232 |
| with view: erase existing | 3.00 / 168 | 3.00 / 168 | 3.00 / 168 |
| with view: put new, save() every 16 | 6.92 / 452 | 13.83 / 838 | 20.59 / 1217 |
| with view: replace, save() every 16 | 4.51 / 317 | 10.60 / 658 | 17.34 / 1035 |

### 48-byte keys, 32-byte values: memory, bytes per entry

| figure | 100: Rust | C++ | 10,000: Rust | C++ | 1,000,000: Rust | C++ |
|---|---:|---:|---:|---:|---:|---:|
| bytes_after_fill | 136 | 152 | 136 | 176 | 136 | 187 |
| heap_live_after_fill | 156 | - | 152 | - | 152 | - |
| bytes_held_after_fill | - | 152 | - | 176 | - | 187 |
| bytes_after_ascending_fill | 136 | 154 | 136 | 172 | 136 | 177 |
| bytes_after_fill_replace | 216 | 280 | 216 | 304 | 216 | 315 |
| heap_live_after_fill_replace | 156 | - | 152 | - | 152 | - |
| bytes_after_fill_replace_erase_erase | 368 | 411 | 368 | 447 | 368 | 487 |
| view_put_new_bytes_added | 188 | 152 | 185 | 188 | 184 | 213 |
| view_replace_bytes_added | 136 | 151 | 136 | 167 | 136 | 166 |
| view_erase_bytes_added | 104 | 151 | 104 | 167 | 104 | 166 |
| save16_put_new_bytes_added | 356 | 274 | 742 | 1422 | 1121 | 2545 |
| save16_replace_bytes_added | 221 | 232 | 562 | 1005 | 939 | 2113 |

### 128-byte keys, 32-byte values: no view or mark ever taken (ns per operation, median)

1-minute load average when each invocation started: 5.5 to 7.4

| operation | 100: Rust | C++ | ratio | 10,000: Rust | C++ | ratio | 1,000,000: Rust | C++ | ratio |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| put new, random order | 79.1 | 42.4 | 1.9x | 204 | 77.5 | 2.6x | 1169 | 138 | 8.5x |
| put new, ascending order | 80.5 | 33.7 | 2.4x | 150 | 84.3 | 1.8x | 643 | 158 | 4.1x |
| replace (put existing) | 80.1 | 34.9 | 2.3x | 222 | 130 | 1.7x | 1527 | 324 | 4.7x |
| erase existing (tombstone over value) | 78.2 | 28.8 | 2.7x | 212 | 134 | 1.6x | 1471 | 256 | 5.7x |
| erase absent (new tombstone) | 94.8 | 46.6 | 2.0x | 260 | 75.1 | 3.5x | 1599 | 206 | 7.8x |
| find hit | 16.7 | 6.55 | 2.6x | 134 | 31.8 | 4.2x | 1167 | 72.5 | 16.1x |
| find miss | 18.5 | 9.27 | 2.0x | 137 | 20.9 | 6.6x | 1118 | 50.2 | 22.3x |
| at_or_after, key absent | 76.4 | 10.9 | 7.0x | 213 | 37.3 | 5.7x | 1362 | 132 | 10.3x |
| at_or_after, key present | 73.5 | 14.1 | 5.2x | 205 | 60.0 | 3.4x | 1319 | 173 | 7.6x |
| forward walk, per entry | 5.22 | 3.03 | 1.7x | 11.8 | 10.4 | 1.1x | 57.0 | 21.6 | 2.6x |
| reverse walk, per entry | 5.77 | 2.44 | 2.4x | 10.6 | 9.43 | 1.1x | 61.0 | 22.2 | 2.7x |
| clear, per entry | 17.3 | 0.06 | 287.7x | 29.5 | 0.00 | - | 119 | 0.00 | - |
| freeze(), per call | 3.53 | 0.67 | 5.3x | 4.21 | 0.79 | 5.3x | 4.17 | 0.83 | 5.0x |
| save(), per call | 3.61 | 0.72 | 5.0x | 3.87 | 0.83 | 4.7x | 4.17 | 0.83 | 5.0x |

### 128-byte keys, 32-byte values: a view or mark outstanding during the writes (ns per operation, median)

1-minute load average when each invocation started: 5.5 to 7.4

| operation | 100: Rust | C++ | ratio | 10,000: Rust | C++ | ratio | 1,000,000: Rust | C++ | ratio |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| put new, random order | 119 | 54.5 | 2.2x | 282 | 86.1 | 3.3x | 1422 | 203 | 7.0x |
| replace | 93.7 | 42.8 | 2.2x | 231 | 149 | 1.6x | 1267 | 306 | 4.1x |
| erase existing | 91.1 | 41.0 | 2.2x | 221 | 137 | 1.6x | 1238 | 311 | 4.0x |
| put new, save() every 16 | 216 | 87.0 | 2.5x | 637 | 167 | 3.8x | 2385 | 658 | 3.6x |
| replace, save() every 16 | 154 | 63.2 | 2.4x | 526 | 202 | 2.6x | 2088 | 457 | 4.6x |

### 128-byte keys, 32-byte values: Rust allocations per operation (count / bytes requested)

| operation | 100 | 10,000 | 1,000,000 |
|---|---:|---:|---:|
| put new, random order | 3.00 / 392 | 3.00 / 392 | 3.00 / 392 |
| put new, ascending order | 3.00 / 392 | 3.00 / 392 | 3.00 / 392 |
| replace (put existing) | 2.00 / 336 | 2.00 / 336 | 2.00 / 336 |
| erase existing (tombstone over value) | 2.00 / 272 | 2.00 / 272 | 2.00 / 272 |
| erase absent (new tombstone) | 3.00 / 328 | 3.00 / 328 | 3.00 / 328 |
| find hit | 0.00 / 0 | 0.00 / 0 | 0.00 / 0 |
| find miss | 0.00 / 0 | 0.00 / 0 | 0.00 / 0 |
| at_or_after, key absent | 2.00 / 96 | 3.00 / 224 | 4.00 / 480 |
| at_or_after, key present | 1.85 / 86 | 2.97 / 221 | 3.93 / 463 |
| forward walk, per entry | 0.02 / 1 | 0.00 / 0 | 0.00 / 0 |
| reverse walk, per entry | 0.02 / 1 | 0.00 / 0 | 0.00 / 0 |
| clear, per entry | 0.00 / 0 | 0.00 / 0 | 0.00 / 0 |
| freeze(), per call | 0.00 / 0 | 0.00 / 0 | 0.00 / 0 |
| save(), per call | 0.00 / 0 | 0.00 / 0 | 0.00 / 0 |
| with view: put new, random order | 3.93 / 444 | 3.87 / 441 | 3.87 / 440 |
| with view: replace | 3.00 / 392 | 3.00 / 392 | 3.00 / 392 |
| with view: erase existing | 3.00 / 328 | 3.00 / 328 | 3.00 / 328 |
| with view: put new, save() every 16 | 6.92 / 612 | 13.83 / 998 | 20.59 / 1377 |
| with view: replace, save() every 16 | 4.51 / 477 | 10.60 / 818 | 17.34 / 1195 |

### 128-byte keys, 32-byte values: memory, bytes per entry

| figure | 100: Rust | C++ | 10,000: Rust | C++ | 1,000,000: Rust | C++ |
|---|---:|---:|---:|---:|---:|---:|
| bytes_after_fill | 216 | 280 | 216 | 304 | 216 | 315 |
| heap_live_after_fill | 236 | - | 232 | - | 232 | - |
| bytes_held_after_fill | - | 280 | - | 304 | - | 315 |
| bytes_after_ascending_fill | 216 | 282 | 216 | 300 | 216 | 305 |
| bytes_after_fill_replace | 376 | 536 | 376 | 560 | 376 | 571 |
| heap_live_after_fill_replace | 236 | - | 232 | - | 232 | - |
| bytes_after_fill_replace_erase_erase | 688 | 812 | 688 | 831 | 688 | 871 |
| view_put_new_bytes_added | 268 | 289 | 265 | 316 | 264 | 341 |
| view_replace_bytes_added | 216 | 279 | 216 | 295 | 216 | 294 |
| view_erase_bytes_added | 184 | 279 | 184 | 295 | 184 | 294 |
| save16_put_new_bytes_added | 436 | 410 | 822 | 1550 | 1201 | 2673 |
| save16_replace_bytes_added | 301 | 360 | 642 | 1133 | 1019 | 2241 |

### 48-byte keys, 256-byte values: no view or mark ever taken (ns per operation, median)

1-minute load average when each invocation started: 5.4 to 7.7

| operation | 100: Rust | C++ | ratio | 10,000: Rust | C++ | ratio | 1,000,000: Rust | C++ | ratio |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| put new, random order | 90.0 | 37.5 | 2.4x | 247 | 61.0 | 4.0x | 1008 | 132 | 7.6x |
| put new, ascending order | 88.7 | 27.4 | 3.2x | 164 | 45.9 | 3.6x | 687 | 139 | 4.9x |
| replace (put existing) | 93.1 | 25.9 | 3.6x | 288 | 50.5 | 5.7x | 1463 | 230 | 6.4x |
| erase existing (tombstone over value) | 81.9 | 18.9 | 4.3x | 244 | 52.0 | 4.7x | 1461 | 196 | 7.4x |
| erase absent (new tombstone) | 95.6 | 33.8 | 2.8x | 261 | 53.7 | 4.9x | 1392 | 158 | 8.8x |
| find hit | 13.4 | 6.68 | 2.0x | 153 | 15.1 | 10.2x | 1056 | 72.2 | 14.6x |
| find miss | 16.0 | 9.95 | 1.6x | 142 | 17.6 | 8.1x | 1175 | 49.1 | 23.9x |
| at_or_after, key absent | 72.8 | 12.2 | 5.9x | 247 | 34.7 | 7.1x | 1205 | 128 | 9.4x |
| at_or_after, key present | 68.9 | 12.9 | 5.3x | 224 | 32.5 | 6.9x | 1174 | 171 | 6.9x |
| forward walk, per entry | 5.73 | 3.02 | 1.9x | 20.6 | 7.47 | 2.8x | 57.2 | 20.9 | 2.7x |
| reverse walk, per entry | 6.04 | 2.48 | 2.4x | 11.4 | 7.20 | 1.6x | 56.6 | 22.6 | 2.5x |
| clear, per entry | 16.6 | 0.06 | 276.0x | 32.4 | 0.00 | - | 130 | 0.00 | - |
| freeze(), per call | 3.54 | 0.66 | 5.4x | 4.12 | 0.79 | 5.2x | 4.16 | 0.83 | 5.0x |
| save(), per call | 3.59 | 0.73 | 4.9x | 3.79 | 0.79 | 4.8x | 3.75 | 0.84 | 4.5x |

### 48-byte keys, 256-byte values: a view or mark outstanding during the writes (ns per operation, median)

1-minute load average when each invocation started: 5.4 to 7.7

| operation | 100: Rust | C++ | ratio | 10,000: Rust | C++ | ratio | 1,000,000: Rust | C++ | ratio |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| put new, random order | 131 | 41.1 | 3.2x | 340 | 67.5 | 5.0x | 1272 | 216 | 5.9x |
| replace | 103 | 31.1 | 3.3x | 271 | 67.3 | 4.0x | 1180 | 256 | 4.6x |
| erase existing | 93.5 | 29.6 | 3.2x | 247 | 64.6 | 3.8x | 1123 | 238 | 4.7x |
| put new, save() every 16 | 233 | 62.1 | 3.7x | 728 | 131 | 5.6x | 2341 | 722 | 3.2x |
| replace, save() every 16 | 161 | 45.9 | 3.5x | 639 | 138 | 4.6x | 1969 | 394 | 5.0x |

### 48-byte keys, 256-byte values: Rust allocations per operation (count / bytes requested)

| operation | 100 | 10,000 | 1,000,000 |
|---|---:|---:|---:|
| put new, random order | 3.00 / 680 | 3.00 / 680 | 3.00 / 680 |
| put new, ascending order | 3.00 / 680 | 3.00 / 680 | 3.00 / 680 |
| replace (put existing) | 2.00 / 624 | 2.00 / 624 | 2.00 / 624 |
| erase existing (tombstone over value) | 2.00 / 112 | 2.00 / 112 | 2.00 / 112 |
| erase absent (new tombstone) | 3.00 / 168 | 3.00 / 168 | 3.00 / 168 |
| find hit | 0.00 / 0 | 0.00 / 0 | 0.00 / 0 |
| find miss | 0.00 / 0 | 0.00 / 0 | 0.00 / 0 |
| at_or_after, key absent | 2.00 / 96 | 3.00 / 224 | 4.00 / 480 |
| at_or_after, key present | 1.85 / 86 | 2.97 / 221 | 3.93 / 463 |
| forward walk, per entry | 0.02 / 1 | 0.00 / 0 | 0.00 / 0 |
| reverse walk, per entry | 0.02 / 1 | 0.00 / 0 | 0.00 / 0 |
| clear, per entry | 0.00 / 0 | 0.00 / 0 | 0.00 / 0 |
| freeze(), per call | 0.00 / 0 | 0.00 / 0 | 0.00 / 0 |
| save(), per call | 0.00 / 0 | 0.00 / 0 | 0.00 / 0 |
| with view: put new, random order | 3.93 / 732 | 3.87 / 729 | 3.87 / 728 |
| with view: replace | 3.00 / 680 | 3.00 / 680 | 3.00 / 680 |
| with view: erase existing | 3.00 / 168 | 3.00 / 168 | 3.00 / 168 |
| with view: put new, save() every 16 | 6.92 / 900 | 13.83 / 1286 | 20.59 / 1665 |
| with view: replace, save() every 16 | 4.51 / 765 | 10.60 / 1106 | 17.34 / 1483 |

### 48-byte keys, 256-byte values: memory, bytes per entry

| figure | 100: Rust | C++ | 10,000: Rust | C++ | 1,000,000: Rust | C++ |
|---|---:|---:|---:|---:|---:|---:|
| bytes_after_fill | 360 | 408 | 360 | 432 | 360 | 443 |
| heap_live_after_fill | 380 | - | 376 | - | 376 | - |
| bytes_held_after_fill | - | 408 | - | 432 | - | 443 |
| bytes_after_ascending_fill | 360 | 410 | 360 | 428 | 360 | 433 |
| bytes_after_fill_replace | 664 | 792 | 664 | 816 | 664 | 827 |
| heap_live_after_fill_replace | 380 | - | 376 | - | 376 | - |
| bytes_after_fill_replace_erase_erase | 816 | 923 | 816 | 959 | 816 | 999 |
| view_put_new_bytes_added | 412 | 408 | 409 | 444 | 408 | 469 |
| view_replace_bytes_added | 360 | 407 | 360 | 423 | 360 | 422 |
| view_erase_bytes_added | 104 | 151 | 104 | 167 | 104 | 166 |
| save16_put_new_bytes_added | 580 | 530 | 966 | 1678 | 1345 | 2801 |
| save16_replace_bytes_added | 445 | 488 | 786 | 1261 | 1163 | 2369 |
