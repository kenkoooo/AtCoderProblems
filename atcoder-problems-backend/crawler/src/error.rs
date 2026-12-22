use thiserror::Error;

/// Errors that can occur during parsing
#[derive(Error, Debug)]
pub enum CrawlerError {
    #[error("Failed to parse HTML: {0}")]
    ParseError(String),

    #[error("Failed to create selector: {0}")]
    SelectorError(String),

    #[error("Failed to make request: {0}")]
    RequestError(#[from] reqwest::Error),

    #[error("HTTP error: {0}")]
    HttpError(String),

    #[error("Resource not found (404)")]
    NotFound,

    /// AtCoder redirected the request to the login page, which means the
    /// session cookie (REVEL_SESSION) is missing or expired. Retrying will not
    /// help, so callers should abort instead of retrying.
    #[error("Redirected to the login page; REVEL_SESSION is missing or expired")]
    Unauthorized,

    #[error("Invalid header value: {0}")]
    InvalidHeaderValue(#[from] reqwest::header::InvalidHeaderValue),

    #[error("Failed to parse JSON: {body}")]
    JsonParseError { body: String },
}
