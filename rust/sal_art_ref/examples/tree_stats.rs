//! Prints what each non-empty root of a database is made of.
//!
//!   cargo run --release --example tree_stats -- <database dir>
use sal_art_ref::Database;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::args()
        .nth(1)
        .ok_or("usage: tree_stats <database dir>")?;
    let db = Database::open_read_only(&dir)?;
    for index in 0..1024 {
        let root = db.root(index)?;
        if root.is_null() {
            continue;
        }
        let st = root.stats()?;
        println!("root {index}: {} keys, depth {}", st.keys, st.max_depth);
        println!("  objects by kind: {:?}", st.objects);
        println!("  records by value type: {:?}", st.records);
        println!(
            "  chunked values {}, subtrees {}, empty pages {}",
            st.chunked_values, st.subtrees, st.empty_pages
        );
        let mut by_kind: std::collections::BTreeMap<u8, Vec<(u16, u64)>> = Default::default();
        for (&(kind, branches), &n) in &st.fanout {
            by_kind.entry(kind).or_default().push((branches, n));
        }
        for (kind, list) in by_kind {
            println!("  router kind {kind}: (branches, nodes) {list:?}");
        }
    }
    Ok(())
}
