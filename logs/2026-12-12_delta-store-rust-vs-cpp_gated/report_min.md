statistic: min
inputs identical in both languages: yes
check sums identical in both languages: yes
measured in Rust but not in C++: nothing
samples per cell: [5]

### 16-byte keys, 32-byte values: no view or mark ever taken (ns per operation, min)

1-minute load average when each invocation started: 6.4 to 7.9

| operation | 100: Rust | C++ | ratio | 10,000: Rust | C++ | ratio | 1,000,000: Rust | C++ | ratio |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| put new, random order | 83.3 | 29.8 | 2.8x | 192 | 44.6 | 4.3x | 754 | 110 | 6.9x |
| put new, ascending order | 71.5 | 21.4 | 3.3x | 133 | 32.5 | 4.1x | 693 | 93.2 | 7.4x |
| replace (put existing) | 81.8 | 20.0 | 4.1x | 201 | 27.9 | 7.2x | 1048 | 178 | 5.9x |
| erase existing (tombstone over value) | 74.0 | 13.9 | 5.3x | 183 | 24.2 | 7.6x | 1202 | 169 | 7.1x |
| erase absent (new tombstone) | 92.8 | 23.7 | 3.9x | 238 | 42.0 | 5.7x | 1348 | 150 | 9.0x |
| find hit | 13.3 | 6.50 | 2.1x | 118 | 10.4 | 11.3x | 816 | 65.3 | 12.5x |
| find miss | 17.1 | 8.68 | 2.0x | 123 | 15.7 | 7.8x | 848 | 42.8 | 19.8x |
| at_or_after, key absent | 77.5 | 11.4 | 6.8x | 197 | 23.1 | 8.5x | 839 | 115 | 7.3x |
| at_or_after, key present | 73.1 | 12.1 | 6.0x | 179 | 18.3 | 9.8x | 817 | 123 | 6.6x |
| forward walk, per entry | 5.34 | 2.93 | 1.8x | 10.0 | 6.17 | 1.6x | 46.8 | 18.9 | 2.5x |
| reverse walk, per entry | 6.24 | 2.38 | 2.6x | 9.65 | 5.88 | 1.6x | 45.8 | 19.2 | 2.4x |
| clear, per entry | 16.9 | 0.06 | 281.5x | 24.4 | 0.00 | - | 108 | 0.00 | - |
| freeze(), per call | 3.52 | 0.65 | 5.4x | 3.54 | 0.67 | 5.3x | 3.33 | 0.41 | 8.1x |
| save(), per call | 3.60 | 0.71 | 5.1x | 3.67 | 0.67 | 5.5x | 3.75 | 0.83 | 4.5x |

### 16-byte keys, 32-byte values: a view or mark outstanding during the writes (ns per operation, min)

1-minute load average when each invocation started: 6.4 to 7.9

| operation | 100: Rust | C++ | ratio | 10,000: Rust | C++ | ratio | 1,000,000: Rust | C++ | ratio |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| put new, random order | 124 | 31.6 | 3.9x | 251 | 52.1 | 4.8x | 1084 | 157 | 6.9x |
| replace | 96.3 | 24.0 | 4.0x | 188 | 36.5 | 5.2x | 985 | 185 | 5.3x |
| erase existing | 87.6 | 22.3 | 3.9x | 184 | 34.4 | 5.3x | 933 | 193 | 4.8x |
| put new, save() every 16 | 223 | 46.9 | 4.8x | 621 | 92.1 | 6.7x | 1846 | 546 | 3.4x |
| replace, save() every 16 | 157 | 36.3 | 4.3x | 487 | 73.5 | 6.6x | 1706 | 348 | 4.9x |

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

### 48-byte keys, 32-byte values: no view or mark ever taken (ns per operation, min)

1-minute load average when each invocation started: 5.6 to 7.4

| operation | 100: Rust | C++ | ratio | 10,000: Rust | C++ | ratio | 1,000,000: Rust | C++ | ratio |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| put new, random order | 76.2 | 36.1 | 2.1x | 195 | 46.4 | 4.2x | 922 | 116 | 8.0x |
| put new, ascending order | 76.8 | 26.6 | 2.9x | 132 | 37.4 | 3.5x | 622 | 136 | 4.6x |
| replace (put existing) | 75.9 | 25.0 | 3.0x | 219 | 35.1 | 6.2x | 1246 | 215 | 5.8x |
| erase existing (tombstone over value) | 77.2 | 18.0 | 4.3x | 196 | 28.0 | 7.0x | 1421 | 189 | 7.5x |
| erase absent (new tombstone) | 91.6 | 32.6 | 2.8x | 239 | 43.5 | 5.5x | 1472 | 181 | 8.1x |
| find hit | 12.6 | 6.51 | 1.9x | 130 | 11.6 | 11.2x | 1187 | 69.0 | 17.2x |
| find miss | 15.1 | 9.75 | 1.6x | 123 | 16.6 | 7.4x | 1038 | 48.7 | 21.3x |
| at_or_after, key absent | 71.3 | 12.2 | 5.9x | 208 | 23.5 | 8.9x | 1144 | 124 | 9.2x |
| at_or_after, key present | 68.5 | 13.3 | 5.2x | 197 | 21.1 | 9.4x | 1286 | 149 | 8.6x |
| forward walk, per entry | 5.18 | 2.96 | 1.8x | 11.2 | 6.29 | 1.8x | 56.9 | 19.5 | 2.9x |
| reverse walk, per entry | 5.91 | 2.41 | 2.5x | 10.8 | 6.10 | 1.8x | 54.8 | 20.1 | 2.7x |
| clear, per entry | 18.4 | 0.06 | 307.3x | 24.7 | 0.00 | - | 106 | 0.00 | - |
| freeze(), per call | 3.49 | 0.65 | 5.4x | 3.83 | 0.63 | 6.1x | 2.91 | 0.42 | 6.9x |
| save(), per call | 3.57 | 0.72 | 5.0x | 3.92 | 0.83 | 4.7x | 3.75 | 0.42 | 8.9x |

### 48-byte keys, 32-byte values: a view or mark outstanding during the writes (ns per operation, min)

1-minute load average when each invocation started: 5.6 to 7.4

| operation | 100: Rust | C++ | ratio | 10,000: Rust | C++ | ratio | 1,000,000: Rust | C++ | ratio |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| put new, random order | 116 | 39.6 | 2.9x | 269 | 53.5 | 5.0x | 1207 | 182 | 6.6x |
| replace | 91.1 | 30.0 | 3.0x | 205 | 42.7 | 4.8x | 1234 | 237 | 5.2x |
| erase existing | 90.8 | 28.2 | 3.2x | 203 | 40.8 | 5.0x | 1074 | 221 | 4.9x |
| put new, save() every 16 | 218 | 61.2 | 3.6x | 645 | 97.9 | 6.6x | 1961 | 601 | 3.3x |
| replace, save() every 16 | 152 | 45.1 | 3.4x | 498 | 81.5 | 6.1x | 1692 | 378 | 4.5x |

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

### 128-byte keys, 32-byte values: no view or mark ever taken (ns per operation, min)

1-minute load average when each invocation started: 5.5 to 7.4

| operation | 100: Rust | C++ | ratio | 10,000: Rust | C++ | ratio | 1,000,000: Rust | C++ | ratio |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| put new, random order | 78.2 | 42.2 | 1.9x | 202 | 57.1 | 3.5x | 1123 | 130 | 8.6x |
| put new, ascending order | 77.9 | 33.4 | 2.3x | 146 | 55.3 | 2.6x | 636 | 156 | 4.1x |
| replace (put existing) | 78.1 | 34.7 | 2.2x | 217 | 68.3 | 3.2x | 1312 | 303 | 4.3x |
| erase existing (tombstone over value) | 74.9 | 28.5 | 2.6x | 208 | 62.7 | 3.3x | 1433 | 247 | 5.8x |
| erase absent (new tombstone) | 91.0 | 46.3 | 2.0x | 256 | 55.2 | 4.6x | 1455 | 163 | 8.9x |
| find hit | 15.7 | 6.54 | 2.4x | 132 | 13.9 | 9.5x | 1150 | 69.7 | 16.5x |
| find miss | 17.6 | 9.23 | 1.9x | 135 | 16.7 | 8.1x | 1010 | 49.6 | 20.4x |
| at_or_after, key absent | 72.6 | 10.8 | 6.7x | 212 | 27.5 | 7.7x | 1210 | 120 | 10.1x |
| at_or_after, key present | 70.5 | 13.9 | 5.1x | 204 | 31.2 | 6.6x | 1256 | 164 | 7.7x |
| forward walk, per entry | 4.91 | 2.99 | 1.6x | 11.0 | 6.80 | 1.6x | 55.3 | 20.9 | 2.6x |
| reverse walk, per entry | 5.59 | 2.42 | 2.3x | 10.3 | 6.79 | 1.5x | 54.3 | 21.8 | 2.5x |
| clear, per entry | 16.5 | 0.06 | 275.2x | 26.9 | 0.00 | - | 117 | 0.00 | - |
| freeze(), per call | 3.51 | 0.65 | 5.4x | 4.00 | 0.71 | 5.6x | 4.16 | 0.42 | 9.9x |
| save(), per call | 3.59 | 0.71 | 5.1x | 3.83 | 0.79 | 4.8x | 3.33 | 0.83 | 4.0x |

### 128-byte keys, 32-byte values: a view or mark outstanding during the writes (ns per operation, min)

1-minute load average when each invocation started: 5.5 to 7.4

| operation | 100: Rust | C++ | ratio | 10,000: Rust | C++ | ratio | 1,000,000: Rust | C++ | ratio |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| put new, random order | 115 | 54.5 | 2.1x | 272 | 63.3 | 4.3x | 1208 | 186 | 6.5x |
| replace | 92.2 | 42.8 | 2.2x | 222 | 77.6 | 2.9x | 1191 | 283 | 4.2x |
| erase existing | 88.1 | 40.9 | 2.2x | 216 | 68.4 | 3.2x | 1204 | 275 | 4.4x |
| put new, save() every 16 | 214 | 86.2 | 2.5x | 634 | 139 | 4.6x | 2082 | 616 | 3.4x |
| replace, save() every 16 | 150 | 63.0 | 2.4x | 508 | 133 | 3.8x | 1818 | 429 | 4.2x |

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

### 48-byte keys, 256-byte values: no view or mark ever taken (ns per operation, min)

1-minute load average when each invocation started: 5.4 to 7.7

| operation | 100: Rust | C++ | ratio | 10,000: Rust | C++ | ratio | 1,000,000: Rust | C++ | ratio |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| put new, random order | 89.2 | 36.6 | 2.4x | 219 | 56.8 | 3.8x | 965 | 122 | 7.9x |
| put new, ascending order | 88.0 | 27.3 | 3.2x | 149 | 42.3 | 3.5x | 683 | 135 | 5.1x |
| replace (put existing) | 92.2 | 25.7 | 3.6x | 245 | 45.0 | 5.4x | 1408 | 220 | 6.4x |
| erase existing (tombstone over value) | 79.6 | 18.4 | 4.3x | 229 | 40.4 | 5.7x | 1293 | 182 | 7.1x |
| erase absent (new tombstone) | 95.2 | 33.0 | 2.9x | 235 | 50.0 | 4.7x | 1333 | 150 | 8.9x |
| find hit | 13.3 | 6.58 | 2.0x | 136 | 12.9 | 10.5x | 988 | 68.5 | 14.4x |
| find miss | 15.7 | 9.83 | 1.6x | 133 | 17.2 | 7.8x | 1095 | 47.7 | 22.9x |
| at_or_after, key absent | 71.1 | 11.8 | 6.0x | 214 | 28.3 | 7.6x | 1162 | 122 | 9.5x |
| at_or_after, key present | 67.2 | 12.8 | 5.3x | 204 | 28.3 | 7.2x | 1048 | 170 | 6.2x |
| forward walk, per entry | 5.30 | 2.91 | 1.8x | 16.4 | 7.02 | 2.3x | 55.9 | 20.8 | 2.7x |
| reverse walk, per entry | 5.76 | 2.43 | 2.4x | 10.6 | 6.70 | 1.6x | 54.6 | 20.2 | 2.7x |
| clear, per entry | 16.1 | 0.06 | 267.7x | 25.9 | 0.00 | - | 114 | 0.00 | - |
| freeze(), per call | 3.52 | 0.66 | 5.3x | 3.83 | 0.79 | 4.8x | 2.92 | 0.42 | 7.0x |
| save(), per call | 3.58 | 0.72 | 5.0x | 3.58 | 0.67 | 5.3x | 3.34 | 0.41 | 8.1x |

### 48-byte keys, 256-byte values: a view or mark outstanding during the writes (ns per operation, min)

1-minute load average when each invocation started: 5.4 to 7.7

| operation | 100: Rust | C++ | ratio | 10,000: Rust | C++ | ratio | 1,000,000: Rust | C++ | ratio |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| put new, random order | 128 | 40.0 | 3.2x | 307 | 67.2 | 4.6x | 1266 | 183 | 6.9x |
| replace | 102 | 30.3 | 3.4x | 238 | 54.8 | 4.3x | 1093 | 247 | 4.4x |
| erase existing | 91.9 | 28.7 | 3.2x | 213 | 46.6 | 4.6x | 1019 | 214 | 4.8x |
| put new, save() every 16 | 230 | 62.0 | 3.7x | 691 | 123 | 5.6x | 1998 | 643 | 3.1x |
| replace, save() every 16 | 158 | 45.3 | 3.5x | 562 | 110 | 5.1x | 1826 | 390 | 4.7x |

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
