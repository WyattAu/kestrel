//! Query-plan gate for the QQ1 pending-cursor index (cache migration
//! 0006): the catch-up query must be served from the date-ordered
//! partial index with no temp b-tree sort, on a real migrated schema.
//!
//! The SQL string mirrors the production query verbatim
//! (`ops/messages.rs` `pending_index`); literals stand in for bound
//! parameters, which does not change the plan shape.

#![allow(clippy::unwrap_used, clippy::expect_used, missing_docs)]

use kestrel_storage::db::Databases;
use sqlx::Row;

const PENDING_INDEX_SQL: &str = "SELECT id, folder_id, uid, internal_date, flags, message_id, \
in_reply_to, subject, from_addr, to_addrs, cc_addrs, size, is_read, is_flagged, is_answered, \
has_attachments, thread_id FROM messages WHERE indexed_at IS NULL ORDER BY internal_date DESC \
LIMIT 100";

async fn open() -> (tempfile::TempDir, Databases) {
    let dir = tempfile::tempdir().unwrap();
    let db = Databases::open(
        dir.path().join("cache.db").as_path(),
        dir.path().join("data.db").as_path(),
    )
    .await
    .unwrap();
    (dir, db)
}

/// `EXPLAIN QUERY PLAN` detail lines for the given query SQL. The dynamic
/// prefix goes through `AssertSqlSafe`, warranted because the wrapped SQL
/// is this file's own constants, not user input.
async fn cache_plan(db: &Databases, query_sql: &str) -> Vec<String> {
    let mut conn = db.cache.read.acquire().await.unwrap();
    let explain = format!("EXPLAIN QUERY PLAN {query_sql}");
    let rows = sqlx::query(sqlx::AssertSqlSafe(explain))
        .fetch_all(&mut *conn)
        .await
        .unwrap();
    rows.iter().map(|r| r.get::<String, _>(3)).collect()
}

#[tokio::test]
async fn pending_index_uses_partial_date_index_without_sort() {
    let (_dir, db) = open().await;
    let plan = cache_plan(&db, PENDING_INDEX_SQL).await;
    assert!(
        plan.iter()
            .any(|line| line.contains("idx_messages_pending_date")),
        "pending_index: expected idx_messages_pending_date in plan, got {plan:?}"
    );
    assert!(
        !plan.iter().any(|line| line.contains("TEMP B-TREE")),
        "pending_index: ORDER BY must not require a temp b-tree sort, got {plan:?}"
    );
}
