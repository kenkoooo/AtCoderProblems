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
            tracing::info!("Checked all {} ended contests", checked);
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
    let contests =
        ended_contests_newest_first(sql_entities::contests::Entity::find().all(&db).await?, now);
    tracing::info!("Found {} ended contests", contests.len());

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

/// Returns the contests that have ended, most recently ended first.
///
/// Standings can only become fixed after a contest ends, and recently ended
/// contests are the ones whose standings may have just become fixed. Checking
/// them first spends the time budget where it matters.
fn ended_contests_newest_first(mut contests: Vec<Contest>, now: i64) -> Vec<Contest> {
    contests.retain(|contest| end_epoch_second(contest) <= now);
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

    #[test]
    fn checks_ended_contests_newest_first() {
        let now = 10_000;
        let contests = vec![
            contest("old", 1_000, 100),
            contest("running", 9_000, 2_000),
            contest("recent", 8_000, 1_000),
            contest("upcoming", 20_000, 100),
            contest("middle", 5_000, 100),
            contest("just_ended", 9_900, 100),
        ];

        let ids: Vec<_> = ended_contests_newest_first(contests, now)
            .into_iter()
            .map(|contest| contest.id)
            .collect();

        assert_eq!(ids, ["just_ended", "recent", "middle", "old"]);
    }

    #[test]
    fn end_time_does_not_overflow() {
        let contests = vec![contest("permanent", i64::MAX - 1, 100)];
        assert!(ended_contests_newest_first(contests, 10_000).is_empty());
    }
}
