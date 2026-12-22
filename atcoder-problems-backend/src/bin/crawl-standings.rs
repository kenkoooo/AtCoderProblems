use std::path::PathBuf;
use std::time::Duration;

use crawler::{CrawlerClient, CrawlerError};
use s3::S3Client;
use sea_orm::{Database, DatabaseConnection, EntityTrait};
use serde_json::Value;
use sql_entities::contests::Model as Contest;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Upper bound for a single run. The task is scheduled every hour and runs
/// must not pile up even when AtCoder is slow or failing. Standings are saved
/// one contest at a time and saved contests are skipped next time, so cutting
/// a run short loses no work.
const TIME_BUDGET: Duration = Duration::from_secs(3 * 60);

/// Attempts per contest. Kept small so that one failing contest can't use up
/// the whole time budget.
const MAX_ATTEMPTS: u32 = 3;
const INITIAL_RETRY_DELAY: Duration = Duration::from_secs(2);

/// Pause after every standings request to AtCoder. Most contests checked are
/// not fixed yet, and requesting them back to back got about 1 in 7 requests
/// rate-limited (429).
const REQUEST_INTERVAL: Duration = Duration::from_millis(500);

/// Only contests that ended within this period are checked. Standings of
/// rated contests become fixed within days of the end, while some contests
/// (e.g. AtCoder Daily Training since 2023-11) never become fixed and would
/// otherwise be requested every hour forever.
const LOOKBACK: Duration = Duration::from_secs(30 * 24 * 60 * 60);

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .json()
        .init();

    let mut checked = 0;
    let result = tokio::time::timeout(TIME_BUDGET, run(&mut checked)).await;
    match result {
        Ok(result) => {
            tracing::info!("Checked all {} recently ended contests", checked);
            result
        }
        Err(_) => {
            tracing::info!(
                "Reached the time budget of {:?} after checking {} contests, stopping",
                TIME_BUDGET,
                checked
            );
            Ok(())
        }
    }
}

async fn run(checked: &mut usize) -> Result<()> {
    let db = setup_db().await?;
    let crawler = setup_crawler()?;
    let s3 = setup_s3().await?;

    let now = chrono::Utc::now().timestamp();
    let contests = recently_ended_contests_newest_first(
        sql_entities::contests::Entity::find().all(&db).await?,
        now,
    );
    tracing::info!("Found {} recently ended contests", contests.len());

    for contest in contests {
        *checked += 1;
        tracing::info!("Fetching standings for contest: {}", contest.id);
        let key = standings_key(&contest)?;
        if s3.exists(&key).await? {
            tracing::info!("Standings for contest {} already exists", contest.id);
            continue;
        }
        let fetched = fetch_standings_with_retry(&crawler, &contest.id).await?;
        tokio::time::sleep(REQUEST_INTERVAL).await;
        let standings = match fetched {
            Some(standings) => standings,
            None => {
                continue;
            }
        };

        let fixed = standings["Fixed"].as_bool().unwrap_or(false);
        if !fixed {
            tracing::warn!("Standings for contest {} is not fixed", contest.id);
            continue;
        }

        let json = serde_json::to_vec(&standings)?;
        s3.put_object(&key, json).await?;
    }
    Ok(())
}

/// Returns the contests that ended within [`LOOKBACK`], most recently ended
/// first.
///
/// Standings can only become fixed after a contest ends, and recently ended
/// contests are the ones whose standings may have just become fixed. Checking
/// them first spends the time budget where it matters.
fn recently_ended_contests_newest_first(mut contests: Vec<Contest>, now: i64) -> Vec<Contest> {
    let oldest_end = now.saturating_sub(LOOKBACK.as_secs() as i64);
    contests.retain(|contest| (oldest_end..=now).contains(&end_epoch_second(contest)));
    contests.sort_by_key(|contest| std::cmp::Reverse(end_epoch_second(contest)));
    contests
}

fn end_epoch_second(contest: &Contest) -> i64 {
    contest
        .start_epoch_second
        .saturating_add(contest.duration_second)
}

fn standings_key(contest: &Contest) -> Result<String> {
    let path = PathBuf::from("standings")
        .join(&contest.id)
        .with_extension("json");
    path.to_str()
        .map(str::to_string)
        .ok_or_else(|| format!("Failed to convert path to str: {}", path.display()).into())
}

async fn fetch_standings_with_retry(
    crawler: &CrawlerClient,
    contest_id: &str,
) -> std::result::Result<Option<Value>, CrawlerError> {
    let mut retry_delay = INITIAL_RETRY_DELAY;

    for attempt in 1..=MAX_ATTEMPTS {
        match crawler.fetch_standings(contest_id).await {
            Ok(Some(standings)) => return Ok(Some(standings)),
            Ok(None) => {
                tracing::warn!("Standings for contest {} not found", contest_id);
                return Ok(None);
            }
            // An expired session can't be fixed by retrying: give up right away.
            Err(CrawlerError::Unauthorized) => return Err(CrawlerError::Unauthorized),
            Err(e) => {
                tracing::warn!(
                    "Failed to fetch standings for {} (attempt {}/{}): {}",
                    contest_id,
                    attempt,
                    MAX_ATTEMPTS,
                    e
                );
                if attempt < MAX_ATTEMPTS {
                    tokio::time::sleep(retry_delay).await;
                    retry_delay *= 2;
                }
            }
        }
    }

    tracing::error!(
        "Failed to fetch standings for {} after {} attempts, skipping",
        contest_id,
        MAX_ATTEMPTS
    );
    Ok(None)
}

async fn setup_db() -> Result<DatabaseConnection> {
    let database_url = std::env::var("DATABASE_URL").map_err(|_| "DATABASE_URL must be set")?;
    let db = Database::connect(&database_url).await?;
    Ok(db)
}

fn setup_crawler() -> Result<CrawlerClient> {
    let revel_session = std::env::var("REVEL_SESSION").map_err(|_| "REVEL_SESSION must be set")?;
    let crawler = CrawlerClient::new(revel_session)?;
    Ok(crawler)
}

async fn setup_s3() -> Result<S3Client> {
    let bucket_name = std::env::var("S3_BUCKET_NAME").map_err(|_| "S3_BUCKET_NAME must be set")?;
    Ok(S3Client::new(&bucket_name).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contest(id: &str, start_epoch_second: i64, duration_second: i64) -> Contest {
        Contest {
            id: id.to_string(),
            start_epoch_second,
            duration_second,
            title: id.to_string(),
            rate_change: "-".to_string(),
        }
    }

    const DAY: i64 = 24 * 60 * 60;

    #[test]
    fn checks_recently_ended_contests_newest_first() {
        let now = 100 * DAY;
        let contests = vec![
            contest("ended_29_days_ago", now - 29 * DAY - 100, 100),
            contest("running", now - 100, 200),
            contest("ended_1_day_ago", now - DAY - 100, 100),
            contest("upcoming", now + DAY, 100),
            contest("ended_31_days_ago", now - 31 * DAY - 100, 100),
            contest("ended_10_days_ago", now - 10 * DAY - 100, 100),
            contest("just_ended", now - 100, 100),
        ];

        let ids: Vec<_> = recently_ended_contests_newest_first(contests, now)
            .into_iter()
            .map(|contest| contest.id)
            .collect();

        assert_eq!(
            ids,
            [
                "just_ended",
                "ended_1_day_ago",
                "ended_10_days_ago",
                "ended_29_days_ago"
            ]
        );
    }

    #[test]
    fn end_time_does_not_overflow() {
        let contests = vec![contest("permanent", i64::MAX - 1, 100)];
        assert!(recently_ended_contests_newest_first(contests, 100 * DAY).is_empty());
    }
}
