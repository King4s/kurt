//! Bounded Postgres startup connection retry so reboot races do not crash-loop kurt-api.

use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use std::time::Duration;

const MAX_CONNECT_ATTEMPTS: u32 = 15;
const MIN_RETRY_DELAY_SECS: u64 = 1;
const MAX_RETRY_DELAY_SECS: u64 = 4;

pub(crate) async fn connect_pool_with_retry(database_url: &str, max_connections: u32) -> Result<PgPool, sqlx::Error> {
    let mut attempt: u32 = 1;
    loop {
        match PgPoolOptions::new()
            .max_connections(max_connections)
            .acquire_timeout(Duration::from_secs(5))
            .connect(database_url)
            .await
        {
            Ok(pool) => return Ok(pool),
            Err(err) if attempt < MAX_CONNECT_ATTEMPTS => {
                let delay = Duration::from_secs((attempt as u64).clamp(MIN_RETRY_DELAY_SECS, MAX_RETRY_DELAY_SECS));
                eprintln!(
                    "[kurt-api] Postgres connect attempt {attempt}/{MAX_CONNECT_ATTEMPTS} failed: {err}; retrying in {}s",
                    delay.as_secs()
                );
                tokio::time::sleep(delay).await;
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    }
}
