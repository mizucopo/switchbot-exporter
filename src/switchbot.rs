use std::{
    collections::HashMap,
    fmt, fs,
    path::Path,
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use hmac::{Hmac, KeyInit, Mac};
use reqwest::{
    Certificate, Client, StatusCode, Url,
    header::{HeaderValue, RETRY_AFTER},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Sha256;
use tokio::time::Instant;

use crate::{
    config::{self, Config, Values},
    metrics::Metrics,
};

pub const BASE_URL: &str = "https://api.switch-bot.com";
pub const DEVICE_TYPES: [&str; 12] = [
    "Bot",
    "Ceiling Light",
    "Color Bulb",
    "Contact Sensor",
    "Curtain",
    "Hub Mini",
    "Indoor Cam",
    "Meter",
    "MeterPro(CO2)",
    "Motion Sensor",
    "Plug Mini (JP)",
    "Remote",
];

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Device {
    pub device_id: String,
    #[serde(default = "unknown_device_type")]
    pub device_type: String,
    pub device_name: String,
}

fn unknown_device_type() -> String {
    "-".to_owned()
}

struct CacheEntry {
    value: Value,
    fetched_at: Instant,
}

// 業務判定に必要な status だけを保持し、URL・理由句・応答値を診断へ渡さない。
#[derive(Debug)]
struct ApiHttpError(StatusCode);

impl fmt::Display for ApiHttpError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "SwitchBot API returned an HTTP error ({})",
            self.0.as_u16()
        )
    }
}

impl std::error::Error for ApiHttpError {}

fn retry_after(header: Option<&HeaderValue>, maximum: Duration) -> Duration {
    let delay = header
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .and_then(|value| {
            if value.bytes().all(|byte| byte.is_ascii_digit()) {
                // u64 に収まらない秒数も上限で切り詰める。
                return Some(Duration::from_secs(value.parse().unwrap_or(u64::MAX)));
            }
            httpdate::parse_http_date(value)
                .ok()?
                .duration_since(SystemTime::now())
                .ok()
        })
        .filter(|delay| !delay.is_zero())
        .unwrap_or(Duration::from_secs(60));
    delay.min(maximum)
}

fn is_rate_limited(value: &Value) -> bool {
    // 190 は一般の端末エラーでも使われるため、番号だけでは制限と判定しない。
    value["statusCode"] == 429
        || value["message"].as_str().is_some_and(|message| {
            [
                "Too Many Requests",
                "Requests reached the daily limit",
                "Rate limit exceeded",
            ]
            .iter()
            .any(|reason| message.trim().eq_ignore_ascii_case(reason))
        })
}

pub struct Switchbot {
    config: Config,
    http: Client,
    base_url: Url,
    cache: HashMap<String, CacheEntry>,
    last_request: Option<Instant>,
    rate_limit: Duration,
    rate_limit_max: Duration,
}

impl Switchbot {
    /// CLI と HTTP サーバーで、環境変数と .env を一度だけ読み込む。
    pub fn load(directory: &Path) -> Result<Self> {
        Self::from_values(&config::load_api_values(directory)?, Url::parse(BASE_URL)?)
    }

    pub fn from_values(values: &Values, base_url: Url) -> Result<Self> {
        let maximum = config::rate_limit_max(values)?;
        let mut client = Self::with_base_url(Config::from_values(values)?, base_url)?;
        client.rate_limit_max = maximum;
        Ok(client)
    }

    pub fn new(config: Config) -> Result<Self> {
        Self::with_base_url(config, Url::parse(BASE_URL)?)
    }

    /// テストではローカルHTTP境界を注入する。CLIから接続先は変更しない。
    pub fn with_base_url(config: Config, base_url: Url) -> Result<Self> {
        let mut builder = Client::builder()
            .timeout(config.api_timeout)
            .redirect(reqwest::redirect::Policy::none());
        if let Some(path) = &config.ca_bundle {
            let pem = fs::read(path).context("Could not read configured CA bundle")?;
            let certificates =
                Certificate::from_pem_bundle(&pem).context("Invalid configured PEM CA bundle")?;
            if certificates.is_empty() {
                bail!("Configured CA bundle contains no certificates");
            }
            // 独自CAが指定された場合は、そのbundleのみを信頼する。
            builder = builder.tls_certs_only(certificates);
        }
        let http = builder
            .build()
            .context("Could not initialize HTTP client")?;
        Ok(Self {
            config,
            http,
            base_url,
            cache: HashMap::new(),
            last_request: None,
            rate_limit: Duration::ZERO,
            rate_limit_max: config::DEFAULT_RATE_LIMIT_MAX,
        })
    }

    pub async fn fetch_devices(&mut self) -> Result<Vec<Device>> {
        let url = self.base_url.join("/v1.1/devices")?;
        let response = self.fetch(url.clone()).await?;
        let devices = response
            .get("body")
            .and_then(|body| body.get("deviceList"))
            .context("SwitchBot response is missing body.deviceList")
            .and_then(|devices| {
                serde_json::from_value(devices.clone())
                    .map_err(|_| anyhow::anyhow!("Invalid SwitchBot device list"))
            });
        if devices.is_err() {
            self.cache.remove(url.as_str());
        }
        devices
    }

    pub async fn fetch_device_status(&mut self, device_id: &str) -> Result<Value> {
        self.fetch(self.device_status_url(device_id)?).await
    }

    fn device_status_url(&self, device_id: &str) -> Result<Url> {
        let mut url = self.base_url.clone();
        url.path_segments_mut()
            .map_err(|()| anyhow::anyhow!("Invalid SwitchBot base URL"))?
            .clear()
            .extend(["v1.1", "devices", device_id, "status"]);
        Ok(url)
    }

    pub async fn fetch_metrics(&mut self) -> Result<Metrics> {
        let devices = self.fetch_devices().await?;
        let mut metrics = Metrics::default();
        let mut successful_devices = 0;
        let mut failed_devices = 0;
        for device in &devices {
            if DEVICE_TYPES.contains(&device.device_type.as_str()) {
                let url = self.device_status_url(&device.device_id)?;
                let result = self.fetch(url.clone()).await.and_then(|response| {
                    let status = response
                        .get("body")
                        .and_then(Value::as_object)
                        .context("SwitchBot status response is missing body")?;
                    metrics.add(device, status)
                });
                match result {
                    Ok(()) => successful_devices += 1,
                    Err(error) => {
                        // 形式・値の検証に失敗した response も次回取得で再試行する。
                        self.cache.remove(url.as_str());
                        // 認証・権限異常は端末の欠測として隠さない。
                        if error.downcast_ref::<ApiHttpError>().is_some_and(|error| {
                            error.0 == StatusCode::UNAUTHORIZED || error.0 == StatusCode::FORBIDDEN
                        }) {
                            return Err(error);
                        }
                        failed_devices += 1;
                    }
                }
            }
        }
        if failed_devices > 0 {
            // 端末名・認証値・upstream の生本文はログにも含めない。
            eprintln!("metrics scrape omitted {failed_devices} target device(s)");
            if successful_devices == 0 {
                bail!("All target device statuses failed");
            }
        }
        metrics.set_scrape_counts(successful_devices, failed_devices);
        Ok(metrics)
    }

    async fn fetch(&mut self, url: Url) -> Result<Value> {
        if self.config.cache_enabled {
            // 期限切れのデバイスを保持し続けない。
            self.cache
                .retain(|_, entry| entry.fetched_at.elapsed() <= self.config.cache_ttl);
            if let Some(entry) = self.cache.get(url.as_str()) {
                return Ok(entry.value.clone());
            }
        }
        // 制限中は scrape を止めずに欠測とし、後続の cache hit も利用する。
        if let Some(last) = self.last_request {
            let elapsed = last.elapsed();
            if elapsed < self.rate_limit {
                bail!("SwitchBot API rate limit is active");
            }
            if elapsed < self.config.delay {
                tokio::time::sleep(self.config.delay - elapsed).await;
            }
        }

        self.rate_limit = Duration::ZERO;
        // 取得中に scrape がキャンセルされても、送信開始からの間隔は確保する。
        self.last_request = Some(Instant::now());
        let result = self.request(url.clone()).await;
        let fetched_at = Instant::now();
        self.last_request = Some(fetched_at);
        let value = result?;
        if self.config.cache_enabled {
            self.cache.insert(
                url.to_string(),
                CacheEntry {
                    value: value.clone(),
                    fetched_at,
                },
            );
        }
        Ok(value)
    }

    async fn request(&mut self, url: Url) -> Result<Value> {
        let timestamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_millis()
            .to_string();
        let sign = signature(&self.config.api_token, &self.config.api_secret, &timestamp);
        let mut authorization = HeaderValue::from_str(&self.config.api_token)
            .map_err(|_| anyhow::anyhow!("Invalid SwitchBot API token header"))?;
        authorization.set_sensitive(true);
        let response = self
            .http
            .get(url)
            .header("Authorization", authorization)
            .header("sign", sign)
            .header("t", timestamp)
            .header("nonce", "")
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("SwitchBot API request failed"))?;
        let status = response.status();
        let retry_header = response.headers().get(RETRY_AFTER).cloned();
        if status.is_client_error() || status.is_server_error() {
            // 認証エラーとヘッダーだけで確定する制限は本文を待たない。
            // その他の HTTP エラーも JSON が制限を明示する場合がある。
            let limited = match status {
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => false,
                StatusCode::TOO_MANY_REQUESTS => true,
                StatusCode::SERVICE_UNAVAILABLE if retry_header.is_some() => true,
                _ => response
                    .json::<Value>()
                    .await
                    .is_ok_and(|value| is_rate_limited(&value)),
            };
            if limited {
                self.rate_limit = retry_after(retry_header.as_ref(), self.rate_limit_max);
            }
            return Err(ApiHttpError(status).into());
        }
        let body = response
            .bytes()
            .await
            .map_err(|_| anyhow::anyhow!("Could not read SwitchBot response"))?;
        let value: Value =
            serde_json::from_slice(&body).context("Invalid SwitchBot JSON response")?;
        if is_rate_limited(&value) {
            self.rate_limit = retry_after(retry_header.as_ref(), self.rate_limit_max);
            bail!("SwitchBot API rate limit reached");
        }
        if let Some(code) = value.get("statusCode")
            && code.as_i64() != Some(100)
        {
            bail!("SwitchBot API returned an unsuccessful statusCode");
        }
        Ok(value)
    }
}

pub fn signature(token: &str, secret: &str, timestamp: &str) -> String {
    let mut hmac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC accepts keys of any length");
    hmac.update(token.as_bytes());
    hmac.update(timestamp.as_bytes());
    // 現行の空nonceを維持する。
    STANDARD.encode(hmac.finalize().into_bytes())
}
