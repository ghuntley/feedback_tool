//! reqwest (blocking, rustls) implementation of `MessagesClient`.

use super::{ApiError, ApiResponse, MessagesClient};
use serde_json::Value;
use std::time::{Duration, Instant};

pub struct HttpClient {
    client: reqwest::blocking::Client,
    base_url: String,
    api_key: String,
    version: String,
    pub max_attempts: u32,
    pub base_backoff: Duration,
}

impl HttpClient {
    pub fn new(base_url: &str, api_key: &str, version: &str) -> Result<Self, ApiError> {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(600))
            .connect_timeout(Duration::from_secs(20))
            .build()
            .map_err(|e| ApiError::Transport(e.to_string()))?;
        Ok(HttpClient {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key: api_key.to_string(),
            version: version.to_string(),
            max_attempts: 3,
            base_backoff: Duration::from_millis(500),
        })
    }

    fn backoff(&self, attempt: u32, retry_after: Option<u64>) -> Duration {
        if let Some(s) = retry_after {
            return Duration::from_secs(s.min(60));
        }
        let base = self.base_backoff * 2u32.pow(attempt.saturating_sub(1));
        // jitter from the clock's low bits: 0..base/2
        let jitter = (Instant::now().elapsed().as_nanos() as u64
            ^ std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos() as u64)
                .unwrap_or(0))
            % (base.as_millis() as u64 / 2 + 1);
        base + Duration::from_millis(jitter)
    }
}

fn retryable(status: u16) -> bool {
    status == 429 || status == 529 || (500..600).contains(&status)
}

impl MessagesClient for HttpClient {
    fn create(&self, request: &Value) -> Result<ApiResponse, ApiError> {
        let url = format!("{}/v1/messages", self.base_url);
        let started = Instant::now();
        let mut attempt = 0;
        loop {
            attempt += 1;
            let res = self
                .client
                .post(&url)
                .header("x-api-key", &self.api_key)
                .header("anthropic-version", &self.version)
                .header("content-type", "application/json")
                .json(request)
                .send();
            match res {
                Ok(r) => {
                    let status = r.status().as_u16();
                    let retry_after = r
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.parse::<u64>().ok());
                    let text = r.text().unwrap_or_default();
                    if status == 200 {
                        let body: Value = serde_json::from_str(&text)
                            .map_err(|e| ApiError::Other(format!("bad JSON from API: {e}")))?;
                        return Ok(ApiResponse {
                            body,
                            http_status: status,
                            latency_ms: started.elapsed().as_millis() as u64,
                            attempts: attempt,
                        });
                    }
                    if retryable(status) && attempt < self.max_attempts {
                        std::thread::sleep(self.backoff(attempt, retry_after));
                        continue;
                    }
                    return Err(ApiError::Http { status, body: text });
                }
                Err(e) => {
                    if (e.is_connect() || e.is_timeout()) && attempt < self.max_attempts {
                        std::thread::sleep(self.backoff(attempt, None));
                        continue;
                    }
                    return Err(ApiError::Transport(e.to_string()));
                }
            }
        }
    }
}
