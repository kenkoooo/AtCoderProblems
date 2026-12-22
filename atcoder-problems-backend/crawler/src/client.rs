use async_trait::async_trait;
use reqwest::Client;
use reqwest::header::{HeaderMap, HeaderValue};
use serde_json::Value;

use crate::error::CrawlerError;
use crate::parser::{
    parse_contests_archive_html, parse_permanent_contests_html, parse_submissions_html,
    parse_tasks_html,
};
use crate::types::{Contest, Problem, Submission};

/// Trait for fetching problems from AtCoder.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait ProblemFetcher: Send + Sync {
    async fn fetch_problems(&self, contest_id: &str) -> Result<Vec<Problem>, CrawlerError>;
}

/// Trait for fetching contests from AtCoder.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait ContestFetcher: Send + Sync {
    /// Fetch contests from the archive page
    async fn fetch_contests(&self, page: u32) -> Result<Vec<Contest>, CrawlerError>;
    /// Fetch contests from a category-filtered archive page
    async fn fetch_contests_in_category(
        &self,
        page: u32,
        category: u32,
    ) -> Result<Vec<Contest>, CrawlerError>;
    /// Fetch permanent contests (e.g., practice, APG4b)
    async fn fetch_permanent_contests(&self) -> Result<Vec<Contest>, CrawlerError>;
}

/// Timeout for a whole request, including reading the body. Without it a
/// stalled connection would block the crawler forever.
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

pub struct CrawlerClient {
    client: Client,
}

impl CrawlerClient {
    pub fn new(session_cookie: String) -> Result<Self, CrawlerError> {
        let mut headers = HeaderMap::new();
        headers.insert(
            "Cookie",
            HeaderValue::from_str(&format!("REVEL_SESSION={}", session_cookie))?,
        );
        Ok(Self {
            client: Client::builder()
                .gzip(true)
                .timeout(REQUEST_TIMEOUT)
                .default_headers(headers)
                .build()?,
        })
    }

    /// Sends a GET request, following redirects.
    ///
    /// AtCoder answers requests that need a valid session with a 302 to
    /// `/login?continue=...`. reqwest follows it and we would receive the
    /// login page with status 200, so detect it from the final URL and fail
    /// with [`CrawlerError::Unauthorized`] instead.
    async fn get(&self, url: &str) -> Result<reqwest::Response, CrawlerError> {
        let response = self.client.get(url).send().await?;
        if is_login_url(response.url()) {
            return Err(CrawlerError::Unauthorized);
        }
        Ok(response)
    }
}

fn is_login_url(url: &reqwest::Url) -> bool {
    url.path() == "/login"
}

#[async_trait]
impl ProblemFetcher for CrawlerClient {
    async fn fetch_problems(&self, contest_id: &str) -> Result<Vec<Problem>, CrawlerError> {
        let url = format!("https://atcoder.jp/contests/{}/tasks", contest_id);
        let response = self.get(&url).await?;
        if response.status() == 404 {
            return Err(CrawlerError::NotFound);
        }
        if !response.status().is_success() {
            return Err(CrawlerError::HttpError(response.text().await?));
        }
        let html = response.text().await?;
        parse_tasks_html(&html, contest_id)
    }
}

#[async_trait]
impl ContestFetcher for CrawlerClient {
    async fn fetch_contests(&self, page: u32) -> Result<Vec<Contest>, CrawlerError> {
        let url = format!("https://atcoder.jp/contests/archive?lang=ja&page={}", page);
        let response = self.get(&url).await?;
        if !response.status().is_success() {
            return Err(CrawlerError::HttpError(response.text().await?));
        }
        let html = response.text().await?;
        parse_contests_archive_html(&html)
    }

    async fn fetch_contests_in_category(
        &self,
        page: u32,
        category: u32,
    ) -> Result<Vec<Contest>, CrawlerError> {
        let url = format!(
            "https://atcoder.jp/contests/archive?lang=ja&category={}&page={}",
            category, page
        );
        let response = self.get(&url).await?;
        if !response.status().is_success() {
            return Err(CrawlerError::HttpError(response.text().await?));
        }
        let html = response.text().await?;
        parse_contests_archive_html(&html)
    }

    async fn fetch_permanent_contests(&self) -> Result<Vec<Contest>, CrawlerError> {
        let url = "https://atcoder.jp/contests/?lang=ja";
        let response = self.get(url).await?;
        if !response.status().is_success() {
            return Err(CrawlerError::HttpError(response.text().await?));
        }
        let html = response.text().await?;
        parse_permanent_contests_html(&html)
    }
}

impl CrawlerClient {
    pub async fn fetch_submissions(
        &self,
        contest_id: &str,
        page: i32,
    ) -> Result<Vec<Submission>, CrawlerError> {
        let url = format!(
            "https://atcoder.jp/contests/{}/submissions?page={}",
            contest_id, page
        );
        let response = self.get(&url).await?;
        if response.status() == 404 {
            return Err(CrawlerError::NotFound);
        }
        if !response.status().is_success() {
            return Err(CrawlerError::HttpError(response.text().await?));
        }
        let html = response.text().await?;
        parse_submissions_html(&html)
    }

    pub async fn fetch_standings(&self, contest_id: &str) -> Result<Option<Value>, CrawlerError> {
        let url = format!("https://atcoder.jp/contests/{}/standings/json", contest_id);
        let response = self.get(&url).await?;
        if response.status() == 404 {
            tracing::warn!("Standings for contest {} not found", contest_id);
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(CrawlerError::HttpError(response.text().await?));
        }
        let text = response.text().await?;
        let value: Value =
            serde_json::from_str(&text).map_err(|_| CrawlerError::JsonParseError { body: text })?;
        Ok(Some(value))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::is_login_url;

    #[test]
    fn detects_login_redirect() {
        let url = reqwest::Url::parse(
            "https://atcoder.jp/login?continue=https%3A%2F%2Fatcoder.jp%2Fcontests%2Fabc300%2Fstandings%2Fjson",
        )
        .unwrap();
        assert!(is_login_url(&url));
    }

    #[test]
    fn ignores_regular_pages() {
        for url in [
            "https://atcoder.jp/contests/abc300/standings/json",
            "https://atcoder.jp/contests/abc300/submissions?page=1",
            "https://atcoder.jp/contests/archive?lang=ja&page=1",
        ] {
            assert!(!is_login_url(&reqwest::Url::parse(url).unwrap()), "{url}");
        }
    }
}
