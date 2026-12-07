//! What a readable snapshot of a tree that is being written costs, and what
//! it adds to the writes that follow.
//!
//!   cargo run --release -p psitri --example bench_snapshot_cost -- <dir> [options]
//!
//! One run is one configuration, on a new store in `<dir>` (removed at the
//! end). A tree of `--keys` rows is built first, in a detached tree that no
//! root and no other handle refers to, so that before the first snapshot
//! every node of it is the writer's alone. Then `--blocks` "blocks" of
//! `--txs` transactions are applied to it (after `--warmup` blocks that are
//! not timed). A transaction is three writes:
//!
//! * two updates of rows that exist ("balances": the value is replaced by
//!   another of the same 40 bytes);
//! * one insert of a row that does not exist (40-byte value).
//!
//! Keys are 22 bytes: `01 "tokens\0\0" <table> <id: u64 BE> 00 00 00 01`.
//! Balance rows are table 1 with id = a 64-bit mix of the row's number, so
//! the preload inserts in random key order and the rows are spread over the
//! whole tree. Inserted rows are table 2.
//!
//! `--workload hot`: the two updates of every transaction go to two of
//! `--hot` (300) fixed balance rows, the same in every block, chosen at
//! random among the preloaded ones; the insert's id counts up (rows land
//! side by side, as a log's or a sequence's do).
//! `--workload cold`: the two updates go to rows chosen uniformly among all
//! preloaded ones, and the insert's id is a 64-bit mix of a counter (a new
//! key anywhere in the table).
//!
//! `--snapshots S`: how many times per block the state is made readable, at
//! equal distances, the last at the block's end. A snapshot is what the
//! psibase node does at the end of a block to hand the state to readers
//! (`psinode-storage`, `publishable`): `WriteTransaction::get_tree()` ends
//! the editor and `Tree::share()` makes a `SharedTree`, which any thread's
//! read session can adopt; the next writes go through a new editor of the
//! same tree (`start_write_transaction`). The last `--retain` (1) snapshots
//! are kept, as a published head is; an older one is dropped as the new one
//! is taken. `S = 0` (mode `direct` only): no snapshot at all, one editor
//! for the whole run: every node stays the writer's alone.
//!
//! `--mode direct`: each write goes to the engine as the transaction makes
//! it. `--mode fold`: writes are kept in a sorted map in memory and applied
//! to the tree, in key order, just before each snapshot (what the node does
//! today once per block: `WriteSession::apply`); a row written several
//! times between two snapshots reaches the tree once.
//!
//! `--publish`: each snapshot is also committed as root 0 of the store with
//! sync `none` (`start_transaction(0)`, `set_root`, `commit_synced(None)`),
//! as the node publishes a head.
//!
//! `--no-compactor`: the compactor thread is not started, so the store's
//! "reclaimable bytes" (space of objects that were freed) only grows; its
//! growth per block is printed: the bytes of the copies that were made of
//! nodes and left behind once nobody held the old ones (the copies that
//! replaced them are live). Without the option the figure means nothing.
//!
//! Printed, one line: the configuration; transactions per second over the
//! timed blocks (all time between the first and the last, snapshots
//! included), and by block: median, slowest, fastest; the time of one
//! snapshot (`get_tree`, `share`, dropping the oldest kept, publishing if
//! asked, and the new editor; of it `take`: `get_tree` and `share`, and
//! `drop_old`: dropping the oldest kept; in mode `fold` the fold is timed
//! apart); freed bytes per block.
use psitri::{big, EngineConfig, OpenMode, SyncMode};
use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

fn mix(i: u64) -> u64 {
    let mut x = i.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}
fn key(table: u8, id: u64) -> [u8; 22] {
    let mut k = [0u8; 22];
    k[0] = 1;
    k[1..7].copy_from_slice(b"tokens");
    k[9] = table;
    k[10..18].copy_from_slice(&id.to_be_bytes());
    k[21] = 1;
    k
}
fn value(seed: u64) -> [u8; 40] {
    let mut v = [0u8; 40];
    for (i, chunk) in v.chunks_mut(8).enumerate() {
        chunk.copy_from_slice(&mix(seed ^ i as u64).to_le_bytes());
    }
    v
}
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(1);
        mix(self.0)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let dir = std::path::PathBuf::from(args.next().expect("usage: bench_snapshot_cost <dir> [options]"));
    let (mut keys, mut txs, mut blocks, mut warmup) = (1_000_000u64, 1000u64, 300u64, 20u64);
    let (mut workload, mut mode) = (String::from("hot"), String::from("direct"));
    let (mut snapshots, mut retain, mut hot) = (1u64, 1usize, 300u64);
    let (mut publish, mut compactor) = (false, true);
    while let Some(arg) = args.next() {
        let mut v = || args.next().expect("value");
        match arg.as_str() {
            "--keys" => keys = v().parse()?,
            "--txs" => txs = v().parse()?,
            "--blocks" => blocks = v().parse()?,
            "--warmup" => warmup = v().parse()?,
            "--workload" => workload = v(),
            "--mode" => mode = v(),
            "--snapshots" => snapshots = v().parse()?,
            "--retain" => retain = v().parse()?,
            "--hot" => hot = v().parse()?,
            "--publish" => publish = true,
            "--no-compactor" => compactor = false,
            other => panic!("unknown option {other}"),
        }
    }
    assert!(workload == "hot" || workload == "cold");
    assert!(mode == "direct" || mode == "fold");
    assert!(mode == "direct" || snapshots > 0, "mode fold needs a snapshot to fold at");
    let fold = mode == "fold";

    let _ = std::fs::remove_dir_all(&dir);
    let mut cfg = big::Config::default();
    cfg.set_sync_mode(SyncMode::None);
    let options = big::OpenOptions {
        compactor,
        ..Default::default()
    };
    let db = big::Database::open_with(&dir, OpenMode::CreateOnly, &cfg, options)?;
    let ws = db.start_write_session()?;

    // The preload: a detached tree nobody else holds.
    let started = Instant::now();
    let mut edit = ws.start_write_transaction(ws.create_temporary_tree()?)?;
    for i in 0..keys {
        edit.upsert(&key(1, mix(i)), &value(i))?;
    }
    let preload = started.elapsed();

    let mut rng = Rng(0x5eed);
    let hot_rows: Vec<u64> = (0..hot).map(|_| rng.below(keys)).collect();
    let mut inserted = 0u64;
    let mut pending: BTreeMap<[u8; 22], [u8; 40]> = BTreeMap::new();
    let mut held: VecDeque<big::SharedTree> = VecDeque::new();

    let mut block_times = Vec::with_capacity(blocks as usize);
    let (mut snapshot_times, mut fold_times) = (Vec::new(), Vec::new());
    let (mut take_times, mut drop_times) = (Vec::new(), Vec::new());
    let mut editor = Some(edit);
    let mut before = None;
    let mut timed_started = Instant::now();
    for block in 0..warmup + blocks {
        if block == warmup {
            db.wait_for_compactor(Duration::from_secs(60))?;
            before = Some(db.health()?);
            timed_started = Instant::now();
        }
        let timed = block >= warmup;
        let block_started = Instant::now();
        for t in 0..txs {
            let (a, b) = if workload == "hot" {
                (hot_rows[rng.below(hot) as usize], hot_rows[rng.below(hot) as usize])
            } else {
                (rng.below(keys), rng.below(keys))
            };
            let id = if workload == "hot" { inserted } else { mix(inserted ^ 0xF00D_0000_0000_0000) };
            inserted += 1;
            let seed = rng.next();
            let writes = [
                (key(1, mix(a)), value(seed)),
                (key(1, mix(b)), value(seed ^ 1)),
                (key(2, id), value(seed ^ 2)),
            ];
            for (k, v) in writes {
                if fold {
                    pending.insert(k, v);
                } else {
                    editor.as_mut().unwrap().upsert(&k, &v)?;
                }
            }
            // (the transactions of a block in `snapshots` parts as equal as they
            // come: 100 in 8 is 12 or 13 each)
            if (t + 1) * snapshots / txs > t * snapshots / txs {
                let at = Instant::now();
                if fold {
                    let e = editor.as_mut().unwrap();
                    for (k, v) in &pending {
                        e.upsert(k, v)?;
                    }
                    pending.clear();
                    if timed {
                        fold_times.push(at.elapsed());
                    }
                }
                let at = Instant::now();
                let tree = editor.take().unwrap().get_tree()?;
                held.push_back(tree.share());
                let taken = at.elapsed();
                while held.len() > retain {
                    held.pop_front();
                }
                let dropped = at.elapsed();
                if publish {
                    let mut tx = ws.start_transaction(0)?;
                    tx.primary().set_root(tree.clone())?;
                    tx.commit_synced(SyncMode::None)?;
                }
                editor = Some(ws.start_write_transaction(tree)?);
                if timed {
                    snapshot_times.push(at.elapsed());
                    take_times.push(taken);
                    drop_times.push(dropped - taken);
                }
            }
        }
        if timed {
            block_times.push(block_started.elapsed());
        }
    }
    let total = timed_started.elapsed();
    db.wait_for_compactor(Duration::from_secs(60))?;
    let after = db.health()?;
    let before = before.unwrap();

    let us = |d: &Duration| d.as_secs_f64() * 1e6;
    let stats = |times: &mut Vec<Duration>| -> (f64, f64, f64) {
        if times.is_empty() {
            return (0.0, 0.0, 0.0);
        }
        times.sort();
        (us(&times[times.len() / 2]), us(&times[0]), us(times.last().unwrap()))
    };
    let (block_median, block_min, block_max) = stats(&mut block_times);
    let (snap_median, snap_min, snap_max) = stats(&mut snapshot_times);
    let (fold_median, fold_min, fold_max) = stats(&mut fold_times);
    let (take_median, ..) = stats(&mut take_times);
    let (drop_median, ..) = stats(&mut drop_times);
    let tps = |micros: f64| txs as f64 * 1e6 / micros;
    let freed = (after.reclaimable_bytes as i64 - before.reclaimable_bytes as i64) / blocks as i64;
    let grown = (after.store_bytes as i64 - before.store_bytes as i64) / blocks as i64;
    println!(
        "keys={keys} txs={txs} workload={workload} mode={mode} snapshots={snapshots} retain={retain} \
         publish={publish} compactor={compactor} blocks={blocks} preload_s={:.1} \
         tps_overall={:.0} tps_median_block={:.0} tps_slowest_block={:.0} tps_fastest_block={:.0} \
         block_us_median={block_median:.0} snapshot_us_median={snap_median:.1} snapshot_us_min={snap_min:.1} \
         snapshot_us_max={snap_max:.1} take_us_median={take_median:.1} drop_old_us_median={drop_median:.1} fold_us_median={fold_median:.0} fold_us_min={fold_min:.0} \
         fold_us_max={fold_max:.0} freed_bytes_per_block={freed} store_growth_bytes_per_block={grown}",
        preload.as_secs_f64(),
        (blocks * txs) as f64 / total.as_secs_f64(),
        tps(block_median),
        tps(block_max),
        tps(block_min),
    );

    drop(editor);
    drop(held);
    drop(ws);
    db.close()?;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
