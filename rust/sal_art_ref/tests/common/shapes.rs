//! The generator's ten shapes (`rust/interop/cpp/psitri_interop_gen.cpp`), written
//! with the Rust writer: the same kinds of operations in the same proportions.
//! (The random data is not the generator's byte for byte; the shapes are.)
#![allow(dead_code)]

use super::{Expected, Model, Rng, Val};
use sal_art_ref::{Database, OpenMode, Transaction, WriteSession};
use std::path::{Path, PathBuf};

/// A database being written, which a shape may close and reopen.
pub struct Store {
    pub dir: PathBuf,
    db: Option<Database>,
}
/// `PSITRI_INTEROP_READ_CACHE=1`: the writers open with the read cache on and
/// a pinned cache of two segments, at a difficulty at which every sampled
/// read of a small object is a candidate (the generator's writers do the
/// same), so that promotions and pinning happen in stores this small.
pub fn read_cache_rounds() -> bool {
    std::env::var("PSITRI_INTEROP_READ_CACHE").is_ok_and(|v| !v.is_empty() && v != "0")
}
fn open_store(dir: &Path, mode: OpenMode) -> Database {
    if !read_cache_rounds() {
        return Database::open(dir, mode).unwrap();
    }
    let cfg = sal::RuntimeConfig {
        enable_read_cache: 1,
        max_pinned_cache_size_mb: 64,
        ..sal_art_ref::default_config()
    };
    let db = Database::open_with_options(dir, mode, cfg, Default::default()).unwrap();
    db.allocator().set_read_cache_difficulty(0);
    db
}
impl Store {
    pub fn create(dir: &Path) -> Store {
        Store {
            dir: dir.to_path_buf(),
            db: Some(open_store(dir, OpenMode::CreateNew)),
        }
    }
    pub fn open(dir: &Path) -> Store {
        Store {
            dir: dir.to_path_buf(),
            db: Some(open_store(dir, OpenMode::OpenExisting)),
        }
    }
    pub fn db(&mut self) -> &mut Database {
        self.db.as_mut().unwrap()
    }
    /// Runs `f` in a write session and ends the session.
    pub fn session<R>(&mut self, f: impl FnOnce(&mut WriteSession<'_>) -> R) -> R {
        let mut ws = self.db().start_write_session().unwrap();
        let r = f(&mut ws);
        ws.finish().unwrap();
        r
    }
    pub fn reopen(&mut self) {
        self.db.take().unwrap().close().unwrap();
        self.db = Some(open_store(&self.dir, OpenMode::OpenExisting));
    }
    pub fn close(mut self) {
        self.db.take().unwrap().close().unwrap();
    }
}

/// A batch applied to the database and to the model in one transaction.
pub struct Batch<'m, 's, 'db> {
    pub tx: Transaction<'s, 'db>,
    pub m: &'m mut Model,
}
impl Batch<'_, '_, '_> {
    pub fn put(&mut self, k: &[u8], v: &[u8]) {
        self.tx.upsert(k, v).unwrap();
        self.m.insert(k.to_vec(), Val::Bytes(v.to_vec()));
    }
    pub fn del(&mut self, k: &[u8]) {
        let removed = self.tx.remove(k).unwrap();
        assert_eq!(
            removed,
            self.m.remove(k).is_some(),
            "remove disagrees with the model"
        );
    }
}
/// One committed transaction on `root`.
pub fn batch(ws: &mut WriteSession<'_>, root: u32, m: &mut Model, f: impl FnOnce(&mut Batch)) {
    let tx = ws.start_transaction(root).unwrap();
    let mut b = Batch { tx, m };
    f(&mut b);
    b.tx.commit().unwrap();
}

pub fn be32(v: u32) -> Vec<u8> {
    v.to_be_bytes().to_vec()
}
pub fn be64(v: u64) -> Vec<u8> {
    v.to_be_bytes().to_vec()
}
fn cat(a: &[u8], b: &[u8]) -> Vec<u8> {
    let mut v = a.to_vec();
    v.extend_from_slice(b);
    v
}
fn rbytes(r: &mut Rng, below: u64) -> Vec<u8> {
    let n = r.below(below) as usize;
    r.bytes(n)
}
pub fn mixed_key_len(r: &mut Rng) -> usize {
    let c = r.below(100);
    (if c < 50 {
        r.below(33)
    } else if c < 80 {
        r.below(129)
    } else {
        r.below(1025)
    }) as usize
}

fn shape_empty(st: &mut Store, e: &mut Expected, r: &mut Rng) {
    e.roots.entry(0).or_default(); // never written
    e.roots.entry(2).or_default();
    let m = e.roots.entry(1).or_default();
    st.session(|ws| {
        // root 1: written, then emptied again
        batch(ws, 1, m, |b| {
            for _ in 0..500 {
                let k = {
                    let n = 1 + r.below(20) as usize;
                    r.bytes(n)
                };
                let v = rbytes(r, 50);
                b.put(&k, &v);
            }
        });
        batch(ws, 1, m, |b| {
            let keys: Vec<Vec<u8>> = b.m.keys().cloned().collect();
            for k in keys {
                b.del(&k);
            }
        });
        // root 2: a transaction that commits nothing
        ws.start_transaction(2).unwrap().commit().unwrap();
    });
}

fn shape_one(st: &mut Store, e: &mut Expected, r: &mut Rng) {
    let keys = [
        b"k".to_vec(),
        vec![],
        r.bytes(1024),
        r.bytes(300),
        vec![0u8],
    ];
    let vals = [5usize, 0, 10, 200, 300];
    st.session(|ws| {
        for i in 0..5u32 {
            let v = r.bytes(vals[i as usize]);
            batch(ws, i, e.roots.entry(i).or_default(), |b| {
                b.put(&keys[i as usize], &v)
            });
        }
    });
}

fn shape_prefix(st: &mut Store, e: &mut Expected, r: &mut Rng) {
    let m = e.roots.entry(0).or_default();
    st.session(|ws| {
        batch(ws, 0, m, |b| {
            // groups of keys under long shared prefixes, of several lengths, some nested
            for g in 0..24 {
                let plen = 20 + r.below(980) as usize;
                let prefix = if g % 3 == 0 {
                    r.text(plen, 2)
                } else {
                    r.bytes(plen)
                };
                let n = 40 + r.below(300);
                for _ in 0..n {
                    let room = 1024 - plen;
                    let tail = if room != 0 {
                        r.below(room.min(40) as u64 + 1) as usize
                    } else {
                        0
                    };
                    let t = if r.below(2) != 0 {
                        r.text(tail, 3)
                    } else {
                        r.bytes(tail)
                    };
                    let v = rbytes(r, 120);
                    b.put(&cat(&prefix, &t), &v);
                }
                b.put(&prefix, b"the prefix itself");
                // a chain: every prefix of one long key
                if g % 6 == 0 {
                    let mut n2 = 0;
                    while n2 <= plen {
                        let v = rbytes(r, 30);
                        b.put(&prefix[..n2], &v);
                        n2 += 1 + r.below(7) as usize;
                    }
                }
            }
            // one-byte-alphabet keys: every length of "aaaa..."
            let mut n = 0usize;
            while n <= 1024 {
                let v = rbytes(r, 10);
                b.put(&vec![b'a'; n], &v);
                n += 1 + r.below(3) as usize;
            }
        });
    });
}

fn shape_random100k(st: &mut Store, e: &mut Expected, r: &mut Rng) {
    let m = e.roots.entry(0).or_default();
    let mut recent: Vec<Vec<u8>> = Vec::new();
    st.session(|ws| {
        for round in 0..10 {
            batch(ws, 0, m, |b| {
                if round == 0 {
                    let v = r.bytes(17);
                    b.put(&[], &v); // the empty key
                }
                for _ in 0..10000 {
                    let k = if !recent.is_empty() && r.below(10) == 0 {
                        // an extension or a truncation of an earlier key
                        let mut k = recent[r.below(recent.len() as u64) as usize].clone();
                        if r.below(2) != 0 {
                            let n = r.below(k.len() as u64 + 1) as usize;
                            k.truncate(n);
                        }
                        k.extend_from_slice(&rbytes(r, 12));
                        k.truncate(1024);
                        k
                    } else {
                        let n = mixed_key_len(r);
                        r.bytes(n)
                    };
                    let v = rbytes(r, 301);
                    b.put(&k, &v);
                    if recent.len() < 4096 {
                        recent.push(k);
                    } else {
                        let i = r.below(recent.len() as u64) as usize;
                        recent[i] = k;
                    }
                }
            });
        }
    });
}

fn shape_dense(st: &mut Store, e: &mut Expected, r: &mut Rng) {
    st.session(|ws| {
        // 4-byte big-endian counters: every router fan-out up to 256
        batch(ws, 0, e.roots.entry(0).or_default(), |b| {
            for i in 0..300_000u32 {
                let v = rbytes(r, 24);
                b.put(&be32(i), &v);
            }
        });
        // 8-byte counters from several bases, with gaps of several sizes: fan-outs
        // between the sparse and the full tiers
        batch(ws, 0, e.roots.entry(0).or_default(), |b| {
            for g in 0..48u64 {
                let base = ((0x80 + g) << 56) | (r.next() & 0x00FF_FFFF_0000_0000);
                let step = 1u64 << (g % 12);
                let n = 2000 + r.below(6000);
                for i in 0..n {
                    let v = rbytes(r, 40);
                    b.put(&be64(base.wrapping_add(i * step)), &v);
                }
            }
        });
        // 2-byte keys: all 65536
        batch(ws, 1, e.roots.entry(1).or_default(), |b| {
            for i in 0..65536u32 {
                b.put(&be32(i)[2..], &be32(i));
            }
        });
        // fan-outs of every size 1..256 at one level, each child a few pages
        batch(ws, 2, e.roots.entry(2).or_default(), |b| {
            let mut fan = 1u32;
            while fan <= 256 {
                let mut bytes: Vec<u8> = (0..=255u8).collect();
                for i in (1..256usize).rev() {
                    bytes.swap(i, r.below(i as u64 + 1) as usize);
                }
                // a narrow window for some, scattered for others
                if fan % 2 != 0 {
                    bytes.sort_unstable();
                }
                let at = r.below(257 - fan as u64) as u32;
                for c in 0..fan {
                    let mut head = be32(fan);
                    head.push(if fan % 2 != 0 {
                        (at + c) as u8
                    } else {
                        bytes[c as usize]
                    });
                    for i in 0..150u32 {
                        let v = {
                            let n = 8 + r.below(24) as usize;
                            r.bytes(n)
                        };
                        b.put(&cat(&head, &be32(i)), &v);
                    }
                }
                fan += if fan < 40 { 1 } else { 9 };
            }
        });
        // 20 to 23 children spread over a window of bytes: the one-cacheline window
        // nodes (stride 1: 32 wide, 2 and 3: 64 wide, 4 to 6: 128 wide)
        batch(ws, 3, e.roots.entry(3).or_default(), |b| {
            for stride in 1..=6u32 {
                for count in 20..=23u32 {
                    let at = r.below(257 - (stride * count) as u64) as u32;
                    for c in 0..count {
                        let head = [b'w', stride as u8, count as u8, (at + c * stride) as u8];
                        for i in 0..150u32 {
                            let v = {
                                let n = 8 + r.below(24) as usize;
                                r.bytes(n)
                            };
                            b.put(&cat(&head, &be32(i)), &v);
                        }
                    }
                }
            }
            // two runs of adjacent bytes a distance apart
            let sizes = [
                [10u32, 10],
                [10, 9],
                [9, 10],
                [9, 9],
                [11, 9],
                [8, 11],
                [10, 8],
                [12, 8],
                [11, 10],
                [7, 12],
            ];
            let mut id = 0u8;
            for distance in [40u32, 100] {
                for size in sizes {
                    let at = r.below((256 - distance - size[1]) as u64) as u32;
                    for c in 0..size[0] + size[1] {
                        let byte = if c < size[0] {
                            at + c
                        } else {
                            at + distance + (c - size[0])
                        };
                        let head = [b'g', id, byte as u8];
                        for i in 0..150u32 {
                            let v = {
                                let n = 8 + r.below(24) as usize;
                                r.bytes(n)
                            };
                            b.put(&cat(&head, &be32(i)), &v);
                        }
                    }
                    id += 1;
                }
            }
        });
    });
}

fn shape_large(st: &mut Store, e: &mut Expected, r: &mut Rng) {
    st.session(|ws| {
        let m = e.roots.entry(0).or_default();
        batch(ws, 0, m, |b| {
            b.put(b"v/64k", &r.bytes(64 * 1024));
            b.put(b"v/3m", &r.bytes(3 * 1024 * 1024));
            b.put(b"v/empty", b"");
            b.put(b"v/128", &r.bytes(128));
            b.put(b"v/129", &r.bytes(129));
            b.put(b"v/4096", &r.bytes(4096));
            b.put(b"v/4097", &r.bytes(4097));
            b.put(b"v/2m", &r.bytes(2 * 1024 * 1024));
            b.put(b"v/2m+1", &r.bytes(2 * 1024 * 1024 + 1));
        });
        batch(ws, 0, m, |b| {
            // more than a segment: must be chunked
            b.put(b"v/33m", &r.bytes(33 * 1024 * 1024 + 7));
            b.put(b"v/70m", &r.bytes(70 * 1024 * 1024 + 12345));
            // long keys with large and medium values: the key is stored with the value
            let k = r.bytes(1024);
            b.put(&k, &r.bytes(64 * 1024));
            let k = r.bytes(700);
            b.put(&k, &r.bytes(3 * 1024 * 1024));
            b.put(&[b'k'; 300], &r.bytes(40 * 1024 * 1024));
            for _ in 0..200 {
                let k = cat(b"m/", &rbytes(r, 400));
                let v = {
                    let n = 100 + r.below(9000) as usize;
                    r.bytes(n)
                };
                b.put(&k, &v);
            }
        });
        // replace a large value by a small one and a small one by a large one
        batch(ws, 0, m, |b| {
            b.put(b"v/64k", b"small now");
            b.put(b"v/128", &r.bytes(5 * 1024 * 1024));
        });
        // a second root whose only content is one large value
        batch(ws, 1, e.roots.entry(1).or_default(), |b| {
            b.put(b"", &r.bytes(3 * 1024 * 1024));
        });
    });
}

fn shape_multiroot(st: &mut Store, e: &mut Expected, r: &mut Rng) {
    st.session(|ws| {
        for root in [0u32, 1, 2, 5, 17, 511, 1023] {
            batch(ws, root, e.roots.entry(root).or_default(), |b| {
                let n = if root == 2 {
                    0
                } else {
                    1 + r.below(if root == 1023 { 20000 } else { 3000 })
                };
                for _ in 0..n {
                    let k = cat(format!("root{root}/").as_bytes(), &rbytes(r, 60));
                    let v = rbytes(r, 200);
                    b.put(&k, &v);
                }
            });
        }
    });
}

fn shape_churn(st: &mut Store, e: &mut Expected, r: &mut Rng) {
    st.session(|ws| {
        let m = e.roots.entry(0).or_default();
        batch(ws, 0, m, |b| {
            for i in 0..120_000u32 {
                let k = if i % 3 == 0 {
                    be32(r.below(400_000) as u32)
                } else {
                    let n = 1 + r.below(if i % 7 == 0 { 300 } else { 24 }) as usize;
                    r.bytes(n)
                };
                let v = rbytes(r, if i % 11 == 0 { 2000 } else { 150 });
                b.put(&k, &v);
            }
        });
        let mut keys: Vec<Vec<u8>> = m.keys().cloned().collect();
        // remove most of it, in several commits and in a scattered order
        for i in (1..keys.len()).rev() {
            keys.swap(i, r.below(i as u64 + 1) as usize);
        }
        let remove_n = keys.len() * 9 / 10;
        let mut at = 0;
        while at < remove_n {
            let stop = remove_n.min(at + 20000);
            batch(ws, 0, m, |b| {
                for k in &keys[at..stop] {
                    b.del(k);
                }
            });
            at = stop;
        }
        // a contiguous range gone entirely: whole pages and routers drop out
        {
            let mut tx = ws.start_transaction(0).unwrap();
            let gone: Vec<Vec<u8>> = m
                .range(vec![0x40u8]..vec![0x90u8])
                .map(|(k, _)| k.clone())
                .collect();
            let n = tx.remove_range_counted(&[0x40], &[0x90]).unwrap();
            assert_eq!(n as usize, gone.len());
            for k in gone {
                m.remove(&k);
            }
            tx.commit().unwrap();
        }
        // reinsert: half of the removed keys with new values, and new keys
        batch(ws, 0, m, |b| {
            for k in &keys[..remove_n / 2] {
                let v = rbytes(r, 100);
                b.put(k, &v);
            }
            for _ in 0..30000 {
                let k = {
                    let n = 1 + r.below(40) as usize;
                    r.bytes(n)
                };
                let v = rbytes(r, 200);
                b.put(&k, &v);
            }
        });
        // root 1: filled, emptied, filled again with other keys
        let m1 = e.roots.entry(1).or_default();
        batch(ws, 1, m1, |b| {
            for i in 0..20000u32 {
                b.put(&be32(i * 7), b"first");
            }
        });
        batch(ws, 1, m1, |b| {
            for i in 0..20000u32 {
                b.del(&be32(i * 7));
            }
        });
        batch(ws, 1, m1, |b| {
            for i in 0..5000u32 {
                b.put(&be32(i * 13 + 1), b"second");
            }
        });
        // root 2: the smallest keys removed; the leftmost page stays, empty
        let m2 = e.roots.entry(2).or_default();
        batch(ws, 2, m2, |b| {
            for i in 0..30000u32 {
                let v = rbytes(r, 40);
                b.put(&be32(i * 3), &v);
            }
        });
        batch(ws, 2, m2, |b| {
            let n = 4000 + r.below(500) as u32;
            for i in 0..n {
                b.del(&be32(i * 3));
            }
        });
    });
}

fn shape_commits(st: &mut Store, e: &mut Expected, r: &mut Rng) {
    for round in 0..8u64 {
        st.session(|ws| {
            for _c in 0..3 {
                let m0 = e.roots.entry(0).or_default();
                batch(ws, 0, m0, |b| {
                    for _ in 0..4000 {
                        let k = {
                            let n = 1 + r.below(30) as usize;
                            r.bytes(n)
                        };
                        let v = rbytes(r, 250);
                        b.put(&k, &v);
                    }
                    // update and remove some of what earlier commits wrote
                    let keys: Vec<Vec<u8>> = b.m.keys().cloned().collect();
                    let mut at = 0usize;
                    let mut n = 0;
                    while at < keys.len() && n < 600 {
                        let k = &keys[at];
                        at += 1 + r.below(40) as usize;
                        if n % 3 == 0 {
                            b.del(k);
                        } else {
                            let v = rbytes(r, 600);
                            b.put(k, &v);
                        }
                        n += 1;
                    }
                });
            }
            batch(ws, 3, e.roots.entry(3).or_default(), |b| {
                for i in 0..1000u64 {
                    let v = rbytes(r, 64);
                    b.put(&be64(round * 1000 + i), &v);
                }
                if round == 4 {
                    b.put(b"big", &r.bytes(1024 * 1024));
                }
            });
            // an aborted transaction leaves nothing
            let mut tx = ws.start_transaction(0).unwrap();
            tx.upsert(format!("aborted/{round}").as_bytes(), b"never committed")
                .unwrap();
            tx.abort().unwrap();
        });
        st.reopen();
    }
}

fn shape_subtree_typed(st: &mut Store, e: &mut Expected, r: &mut Rng) {
    let mut trees: Vec<(u32, Model)> = Vec::new();
    let m = e.roots.entry(0).or_default();
    st.session(|ws| {
        let mut tx = ws.start_transaction(0).unwrap();
        for _ in 0..3000 {
            let k = cat(b"plain/", &rbytes(r, 30));
            let v = rbytes(r, 100);
            tx.upsert(&k, &v).unwrap();
            m.insert(k, Val::Bytes(v));
        }
        // typed values: small (in the page) and large tokens (in a record of their own)
        for i in 0..400 {
            let k = cat(b"typed/", &rbytes(r, if i % 9 == 0 { 300 } else { 20 }));
            let typenum = 1 + r.below(60000) as u16;
            let tok = if i % 5 == 0 {
                let n = 130 + r.below(120) as usize;
                r.bytes(n)
            } else {
                rbytes(r, 40)
            };
            tx.upsert_typed(&k, typenum, &tok).unwrap();
            m.insert(k, Val::Typed(typenum, tok));
        }
        // subtrees: empty, small, large (many pages), and one under a long key
        for (id, n) in (1u32..).zip([0usize, 1, 7, 300, 20000]) {
            let mut k = format!("sub/{n}").into_bytes();
            if n == 300 {
                k.extend_from_slice(&[b'/'; 400]); // a long key: the record is external
            }
            let mut sm = Model::new();
            tx.create_subtree(&k, |s| {
                for _ in 0..n {
                    let sk = rbytes(r, 24);
                    let sv = rbytes(r, if n == 7 { 4000 } else { 80 });
                    s.upsert(&sk, &sv)?;
                    sm.insert(sk, Val::Bytes(sv));
                }
                Ok(())
            })
            .unwrap();
            m.insert(k, Val::Sub(id));
            trees.push((id, sm));
        }
        tx.commit().unwrap();
    });
    for (id, sm) in trees {
        e.trees.insert(id, sm);
    }
}

pub type Shape = fn(&mut Store, &mut Expected, &mut Rng);
pub const SHAPES: [(&str, Shape); 10] = [
    ("empty", shape_empty),
    ("one", shape_one),
    ("prefix", shape_prefix),
    ("random100k", shape_random100k),
    ("dense", shape_dense),
    ("large", shape_large),
    ("multiroot", shape_multiroot),
    ("churn", shape_churn),
    ("commits", shape_commits),
    ("subtree_typed", shape_subtree_typed),
];
pub fn shape(name: &str) -> Shape {
    SHAPES
        .iter()
        .find(|s| s.0 == name)
        .unwrap_or_else(|| panic!("no shape {name}"))
        .1
}

/// More random writes on a store somebody else may have written (the Rust side
/// of the generator's `--continue`): upserts of new keys, of neighbours of keys
/// the store holds and of the keys themselves, removes, a range remove now and
/// then, values of every storage class, in one to three commits per root.
pub fn continue_store(st: &mut Store, e: &mut Expected, r: &mut Rng) {
    e.absent.clear(); // (keys that were absent may be written now)
    let mut roots: Vec<u32> = e.roots.keys().copied().collect();
    let extra = 300 + r.below(300) as u32;
    if !e.roots.contains_key(&extra) {
        roots.push(extra);
    }
    st.session(|ws| {
        for idx in roots {
            let m = e.roots.entry(idx).or_default();
            let mut keys: Vec<Vec<u8>> = m.keys().cloned().collect();
            let commits = 1 + r.below(3);
            for _ in 0..commits {
                let mut tx = ws.start_transaction(idx).unwrap();
                let ops = 200 + r.below(1500);
                for i in 0..ops {
                    let pick = r.below(10);
                    let k = if !keys.is_empty() && pick < 6 {
                        let mut k = keys[r.below(keys.len() as u64) as usize].clone();
                        if pick >= 4 {
                            if r.below(2) != 0 {
                                k.pop();
                            }
                            k.extend_from_slice(&rbytes(r, 6));
                            k.truncate(1024);
                        }
                        k
                    } else if pick == 9 {
                        let n = r.below(40) as usize;
                        r.text(n, 3)
                    } else {
                        let n = mixed_key_len(r);
                        r.bytes(n)
                    };
                    if i % 400 == 399 {
                        // a small range around the key
                        let mut upper = k.clone();
                        upper.push(0x40);
                        let gone: Vec<Vec<u8>> = m
                            .range(k.clone()..upper.clone())
                            .map(|(x, _)| x.clone())
                            .collect();
                        let n = tx.remove_range_counted(&k, &upper).unwrap();
                        assert_eq!(n as usize, gone.len(), "range remove count");
                        for g in gone {
                            m.remove(&g);
                        }
                        continue;
                    }
                    let have = m.get(&k);
                    if have.is_some() && r.below(3) == 0 {
                        assert!(tx.remove(&k).unwrap());
                        m.remove(&k);
                        continue;
                    }
                    if matches!(have, Some(Val::Sub(_) | Val::Typed(..))) {
                        continue; // subtrees and typed values are replaced by nobody here
                    }
                    let mut vlen = r.below(120) as usize;
                    let big = r.below(1000);
                    if big < 20 {
                        vlen = 129 + r.below(4000) as usize;
                    } else if big == 20 {
                        vlen = 70_000 + r.below(300_000) as usize;
                    } else if big == 21 && i % 7 == 0 {
                        vlen = 2 * 1024 * 1024 + r.below(1024 * 1024) as usize;
                    }
                    let v = r.bytes(vlen);
                    tx.upsert(&k, &v).unwrap();
                    m.insert(k.clone(), Val::Bytes(v));
                    keys.push(k);
                }
                tx.commit().unwrap();
            }
        }
    });
}
