//! SLA benchmark: search latency at scale (engineering-standards §5).
//! Gates: 100k → fail > 50 ms / warn > 15 ms; 500k → fail > 30 ms first-50.
//!
//! Per size: fresh storage + index services on a fresh temp dir, so each
//! size measures exactly its own doc count (previously the 500k group
//! searched 600k docs because both groups shared one store).
//!
//! Index build is setup, not measured. After the build's final commit, a
//! settle loop runs the real query until latency plateaus: tantivy's
//! `commit()` returns before its background merge threads finish, and
//! completed merges publish new commit points that reload readers
//! mid-measurement. Settling freezes the segment layout (and warms the
//! query path) before any timed iteration.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    missing_docs,
    clippy::cast_possible_truncation
)]

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use criterion::{Criterion, criterion_group, criterion_main};
use kestrel_core::{
    clock::SystemClock,
    protocol::SearchQuery,
    testkit::{SequentialIds, temp_paths},
};
use kestrel_storage::{
    IndexDoc, IndexHandle, IndexService, SearchHandle, SearchService, StorageService,
};

/// Hard cap on the merge-drain settle loop.
const SETTLE_CAP: Duration = Duration::from_secs(180);
/// Minimum settle time so page cache warms even if merges finish instantly.
const SETTLE_FLOOR: Duration = Duration::from_secs(30);

fn bench_search(c: &mut Criterion) {
    let rt = tokio::runtime::Runtime::new().unwrap();
    for (name, count) in [("search_100k", 100_000u64), ("search_500k", 500_000)] {
        // Fresh fixture per size: no cross-size accumulation, no shared
        // mutable index state between groups.
        let (search, index, _dir) = rt.block_on(async {
            let (dir, paths) = temp_paths();
            paths.ensure().unwrap();
            let ids = Arc::new(SequentialIds::new());
            let clock = Arc::new(SystemClock);
            let (storage, _cancel) = StorageService::spawn(paths.clone(), ids, clock.clone());
            storage.list_accounts().await.unwrap();
            let index = IndexService::spawn(&paths.index_dir(), storage.clone(), clock).unwrap();
            let search = SearchService::from_index(&index, storage.clone());
            (search, index, dir)
        });

        let folder = kestrel_core::ids::FolderId::from_uuid(uuid::Uuid::now_v7());
        let account = kestrel_core::ids::AccountId::from_uuid(uuid::Uuid::now_v7());
        rt.block_on(build_index(&index, count, folder, account));
        settle(&rt, &search);

        let mut group = c.benchmark_group(name);
        group.sample_size(20);
        group.bench_function("text_query_first_50", |b| {
            b.iter(|| {
                rt.block_on(async {
                    run_query(&search).await;
                });
            });
        });
        group.finish();
    }
}

async fn run_query(search: &SearchHandle) {
    search
        .search(&SearchQuery {
            text: Some("budget quarterly".into()),
            limit: Some(50),
            ..SearchQuery::default()
        })
        .await
        .unwrap();
}

/// Runs the benchmark query until its latency plateaus (or the cap hits),
/// draining tantivy's background segment merges and warming the query
/// path outside the timed section.
fn settle(rt: &tokio::runtime::Runtime, search: &SearchHandle) {
    let start = Instant::now();
    let mut min = Duration::MAX;
    let mut last: Option<Duration> = None;
    let mut stable = 0u32;
    while start.elapsed() < SETTLE_CAP {
        let dt = rt.block_on(async {
            let t = Instant::now();
            run_query(search).await;
            t.elapsed()
        });
        min = min.min(dt);
        let steady = last.is_some_and(|l| {
            let ratio = dt.as_secs_f64() / l.as_secs_f64();
            (0.85..=1.18).contains(&ratio)
        });
        // A merge in flight produces latency that is stable but elevated,
        // so require proximity to the fastest observed iteration too.
        let near_min = dt.as_secs_f64() <= 1.25 * min.as_secs_f64();
        stable = if steady && near_min { stable + 1 } else { 0 };
        last = Some(dt);
        if start.elapsed() >= SETTLE_FLOOR && stable >= 20 {
            return;
        }
    }
}

/// Benches are 64-bit-hosted; `u64` counters are bounded by `count`.
async fn build_index(
    index: &IndexHandle,
    count: u64,
    folder: kestrel_core::ids::FolderId,
    account: kestrel_core::ids::AccountId,
) {
    // Direct doc adds (storage round-trip per message would dominate setup).
    const CHUNK: u64 = 5_000;
    for base in (0..count).step_by(CHUNK as usize) {
        let mut docs = Vec::with_capacity(CHUNK as usize);
        for i in base..(base + CHUNK).min(count) {
            docs.push(IndexDoc {
                id: kestrel_core::ids::MessageId::from_uuid(uuid::Uuid::now_v7()),
                folder,
                account,
                subject: Some(format!("quarterly budget report {i}")),
                body: format!(
                    "the quarterly budget for team {i} includes travel and lunch line items"
                ),
                from: vec![format!("sender{}@example.org", i % 97)],
                to: vec!["rcpt@example.net".to_string()],
                cc: vec![],
                attachment_names: if i % 10 == 0 {
                    vec!["spreadsheet.xlsx".to_string()]
                } else {
                    vec![]
                },
                date: 1_700_000_000_000 + (i % 100_000).cast_signed(),
                has_attachment: i % 10 == 0,
            });
        }
        index.add_fire_and_forget(docs).await;
    }
    index.commit().await.unwrap();
}

criterion_group!(benches, bench_search);
criterion_main!(benches);
