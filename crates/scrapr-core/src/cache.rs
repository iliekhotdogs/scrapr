//! SQLite result cache keyed by request (URL, mode and options).

use crate::result::FetchResult;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct Cache {
    pool: SqlitePool,
}

impl Cache {
    /// Open (and create if needed) the cache database at `path`.
    pub async fn open(path: &Path) -> Result<Self, sqlx::Error> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(sqlx::Error::Io)?;
        }
        let opts = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(opts)
            .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS cache (
                key        TEXT PRIMARY KEY,
                url        TEXT NOT NULL,
                mode       TEXT NOT NULL,
                stored_at  INTEGER NOT NULL,
                expires_at INTEGER NOT NULL,
                body       TEXT NOT NULL
            )",
        )
        .execute(&pool)
        .await?;
        Ok(Self { pool })
    }

    /// A fresh entry for `key`, if one exists at time `now` (unix seconds).
    pub async fn get(&self, key: &str, now: i64) -> Result<Option<FetchResult>, sqlx::Error> {
        let row: Option<(String,)> =
            sqlx::query_as("SELECT body FROM cache WHERE key = ? AND expires_at > ?")
                .bind(key)
                .bind(now)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.and_then(|(body,)| serde_json::from_str::<FetchResult>(&body).ok()))
    }

    /// Store `result` under `key` for `ttl_secs` seconds from `now`.
    pub async fn put(
        &self,
        key: &str,
        mode: &str,
        result: &FetchResult,
        ttl_secs: u64,
        now: i64,
    ) -> Result<(), sqlx::Error> {
        let body = serde_json::to_string(result).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
        let expires = now.saturating_add(i64::try_from(ttl_secs).unwrap_or(i64::MAX));
        sqlx::query(
            "INSERT INTO cache (key, url, mode, stored_at, expires_at, body)
             VALUES (?, ?, ?, ?, ?, ?)
             ON CONFLICT(key) DO UPDATE SET
                url = excluded.url, mode = excluded.mode, stored_at = excluded.stored_at,
                expires_at = excluded.expires_at, body = excluded.body",
        )
        .bind(key)
        .bind(&result.url)
        .bind(mode)
        .bind(now)
        .bind(expires)
        .bind(body)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Delete entries that expired before `now`. Returns how many.
    pub async fn purge_expired(&self, now: i64) -> Result<u64, sqlx::Error> {
        let done = sqlx::query("DELETE FROM cache WHERE expires_at <= ?")
            .bind(now)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected())
    }

    /// Delete everything. Returns how many entries were removed.
    pub async fn clear(&self) -> Result<u64, sqlx::Error> {
        let done = sqlx::query("DELETE FROM cache").execute(&self.pool).await?;
        Ok(done.rows_affected())
    }

    /// Number of stored entries, fresh or not.
    pub async fn count(&self) -> Result<u64, sqlx::Error> {
        let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM cache")
            .fetch_one(&self.pool)
            .await?;
        Ok(u64::try_from(n).unwrap_or(0))
    }

    pub async fn close(&self) {
        self.pool.close().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::result::{AdapterKind, Method, Status};

    fn sample(url: &str) -> FetchResult {
        let mut r = FetchResult::new(url, Method::Static, AdapterKind::Generic);
        r.status = Status::Ok;
        r.text = "cached body".into();
        r.finalize();
        r
    }

    #[tokio::test]
    async fn stores_and_returns_fresh_entries() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(&dir.path().join("sub").join("cache.db"))
            .await
            .unwrap();
        let r = sample("https://example.com/");
        assert_eq!(cache.get("k", 1000).await.unwrap(), None);
        cache.put("k", "static", &r, 60, 1000).await.unwrap();
        assert_eq!(cache.get("k", 1000).await.unwrap(), Some(r.clone()));
        assert_eq!(cache.get("k", 1059).await.unwrap(), Some(r));
        assert_eq!(cache.get("other", 1000).await.unwrap(), None);
        cache.close().await;
    }

    #[tokio::test]
    async fn entries_expire_after_their_ttl() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(&dir.path().join("cache.db")).await.unwrap();
        cache
            .put("k", "static", &sample("https://example.com/"), 60, 1000)
            .await
            .unwrap();
        assert!(cache.get("k", 1060).await.unwrap().is_none());
        assert_eq!(cache.count().await.unwrap(), 1);
        assert_eq!(cache.purge_expired(1060).await.unwrap(), 1);
        assert_eq!(cache.count().await.unwrap(), 0);
        cache.close().await;
    }

    #[tokio::test]
    async fn put_overwrites_and_clear_empties() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(&dir.path().join("cache.db")).await.unwrap();
        let mut a = sample("https://example.com/");
        cache.put("k", "static", &a, 60, 1000).await.unwrap();
        a.text = "newer".into();
        a.finalize();
        cache.put("k", "static", &a, 60, 1001).await.unwrap();
        assert_eq!(cache.get("k", 1002).await.unwrap().unwrap().text, "newer");
        assert_eq!(cache.count().await.unwrap(), 1);
        assert_eq!(cache.clear().await.unwrap(), 1);
        assert!(cache.get("k", 1002).await.unwrap().is_none());
        cache.close().await;
    }

    #[tokio::test]
    async fn survives_reopening() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.db");
        let cache = Cache::open(&path).await.unwrap();
        cache
            .put("k", "static", &sample("https://example.com/"), 60, 1000)
            .await
            .unwrap();
        cache.close().await;
        let cache = Cache::open(&path).await.unwrap();
        assert!(cache.get("k", 1001).await.unwrap().is_some());
        cache.close().await;
    }
}
