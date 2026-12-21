//! QQ1 pending-cursor index microbench: the catch-up query against a
//! seeded 2000-row unindexed backlog, with vs without the migration-0006
//! date-ordered partial index. The baseline variant drops the composite
//! and recreates the legacy `idx_messages_pending_idx` after migration
//! (reproducing the pre-0006 schema), so both variants share one seeded
//! database and differ only in the index under test.
//!
//! Sibling composites for the per-account drains
//! (`pending_ops`/`push_queue`) were measured here and rejected: at
//! realistic queue sizes the avoided sort is cheaper than walking the
//! wider index (+16-21% wall clock), so only the pending-cursor index
//! landed.

#![allow(clippy::unwrap_used, clippy::expect_used, missing_docs)]
// Fixed row-count constants feed `i64` bind parameters and date math;
// the `as` conversions cannot wrap for these values.
#![allow(clippy::cast_possible_wrap)]

use criterion::{Criterion, criterion_group, criterion_main};
use kestrel_storage::db::Databases;

const MESSAGES: usize = 2000;
const ACCOUNT: &str = "018f0000-0000-7000-8000-000000000001";
const MESSAGES_I64: i64 = MESSAGES as i64;

const PENDING_INDEX_SQL: &str = "SELECT id, folder_id, uid, internal_date, flags, message_id, \
in_reply_to, subject, from_addr, to_addrs, cc_addrs, size, is_read, is_flagged, is_answered, \
has_attachments, thread_id FROM messages WHERE indexed_at IS NULL ORDER BY internal_date DESC \
LIMIT 100";

async fn open_seeded(with_composite: bool) -> (tempfile::TempDir, Databases) {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache.db");
    let data = dir.path().join("data.db");
    let db = Databases::open(&cache, &data).await.unwrap();
    if !with_composite {
        // Pre-0006 baseline: drop the composite and recreate the legacy
        // single-column partial index that 0006 replaced.
        sqlx::query("DROP INDEX IF EXISTS idx_messages_pending_date")
            .execute(&db.cache.write)
            .await
            .unwrap();
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_messages_pending_idx \
             ON messages(indexed_at) WHERE indexed_at IS NULL",
        )
        .execute(&db.cache.write)
        .await
        .unwrap();
    }
    let mut tx = db.cache.write.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO folders (id, account_id, remote_name, attributes, delimiter, uid_validity, \
         highest_modseq, last_seen) VALUES ('f1', ?1, 'INBOX', '[]', '/', 1, 0, 0)",
    )
    .bind(ACCOUNT)
    .execute(&mut *tx)
    .await
    .unwrap();
    for i in 0..MESSAGES_I64 {
        // indexed_at stays NULL (catch-up backlog); internal_date descends
        // so the newest mail is what the cursor picks up first.
        sqlx::query(
            "INSERT INTO messages (id, folder_id, uid, internal_date, flags, thread_id, \
             to_addrs, size) VALUES (?1, 'f1', ?2, ?3, '[]', 't1', '[]', 1024)",
        )
        .bind(format!("m{i:05}"))
        .bind(i + 1)
        .bind((MESSAGES_I64 - i) * 1000)
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();
    (dir, db)
}

async fn run_query(db: &Databases, sql: &'static str) -> usize {
    let mut conn = db.cache.read.acquire().await.unwrap();
    let rows = sqlx::query(sql).fetch_all(&mut *conn).await.unwrap();
    std::hint::black_box(rows.len())
}

fn bench_composite_index(c: &mut Criterion) {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mut group = c.benchmark_group("composite_index");
    group.sample_size(20);
    for (label, with_composite) in [("baseline", false), ("composite", true)] {
        let (_dir, db) = rt.block_on(open_seeded(with_composite));
        group.bench_function(format!("{label}/pending_index_{MESSAGES}"), |b| {
            b.iter(|| rt.block_on(run_query(&db, PENDING_INDEX_SQL)));
        });
    }
    group.finish();
}

criterion_group!(benches, bench_composite_index);
criterion_main!(benches);
