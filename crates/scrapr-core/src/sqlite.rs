//! Opening the SQLite files that several scrapr processes share.

use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};
use std::time::{Duration, Instant};

/// How long to go on trying to open a file that others are busy with.
const PATIENCE: Duration = Duration::from_secs(15);

fn is_busy(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .is_some_and(|e| e.message().contains("is locked"))
}

/// Open a database and see to it that its tables are there.
///
/// Turning a new file into a WAL database takes a lock that SQLite does not
/// wait for, whatever the busy timeout says. When several processes make the
/// file at the same moment, all but one of them are told that it is locked,
/// so that answer means "again", not "no".
pub(crate) async fn open(
    pool: SqlitePoolOptions,
    opts: SqliteConnectOptions,
    schema: &[&'static str],
) -> Result<SqlitePool, sqlx::Error> {
    let started = Instant::now();
    loop {
        let tried = async {
            let pool = pool.clone().connect_with(opts.clone()).await?;
            for statement in schema {
                sqlx::query(*statement).execute(&pool).await?;
            }
            Ok(pool)
        };
        match tried.await {
            Err(e) if is_busy(&e) && started.elapsed() < PATIENCE => {
                tokio::time::sleep(Duration::from_millis(fastrand::u64(10..100))).await;
            }
            done => return done,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqliteJournalMode;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn many_can_make_the_same_file_at_once() {
        for _ in 0..10 {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("new.db");
            let mut all = tokio::task::JoinSet::new();
            for _ in 0..16 {
                let opts = SqliteConnectOptions::new()
                    .filename(&file)
                    .create_if_missing(true)
                    .journal_mode(SqliteJournalMode::Wal)
                    .busy_timeout(Duration::from_secs(5));
                all.spawn(async move {
                    let pool = SqlitePoolOptions::new().max_connections(1);
                    open(pool, opts, &["CREATE TABLE IF NOT EXISTS t (x)"]).await
                });
            }
            for pool in all.join_all().await {
                pool.expect("opened").close().await;
            }
        }
    }
}
