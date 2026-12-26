use std::{
    collections::HashMap,
    fs,
    num::NonZeroU32,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail};

pub type Values = HashMap<String, String>;

pub(crate) const DEFAULT_RATE_LIMIT_MAX: Duration = Duration::from_secs(3600);

const API_SETTINGS: [&str; 8] = [
    "SWITCHBOT_API_TOKEN",
    "SWITCHBOT_API_SECRET",
    "CACHE_EXPIRE_SECOND",
    "DELAY_SECOND",
    "RATE_LIMIT_MAX_SECOND",
    "API_TIMEOUT_SECOND",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
];

#[derive(Clone)]
pub struct Config {
    pub api_token: String,
    pub api_secret: String,
    pub cache_enabled: bool,
    pub cache_ttl: Duration,
    pub delay: Duration,
    pub api_timeout: Duration,
    pub ca_bundle: Option<PathBuf>,
}

impl Config {
    pub fn load(directory: &Path) -> Result<Self> {
        Self::from_values(&load_api_values(directory)?)
    }

    pub fn from_values(values: &Values) -> Result<Self> {
        let required = |name: &str| {
            values
                .get(name)
                .cloned()
                .with_context(|| format!("必須の環境変数 '{name}' が設定されていません。"))
        };
        let ttl: i64 = value(values, "CACHE_EXPIRE_SECOND", "600")
            .trim()
            .parse()
            .context("CACHE_EXPIRE_SECOND must be an integer")?;
        let delay = duration(values, "DELAY_SECOND", "1", true)?;
        let api_timeout = duration(values, "API_TIMEOUT_SECOND", "30", false)?;
        Ok(Self {
            api_token: required("SWITCHBOT_API_TOKEN")?,
            api_secret: required("SWITCHBOT_API_SECRET")?,
            cache_enabled: ttl > 0,
            cache_ttl: Duration::from_secs(ttl.max(0) as u64),
            delay,
            api_timeout,
            ca_bundle: values
                .get("REQUESTS_CA_BUNDLE")
                .filter(|path| !path.is_empty())
                .or_else(|| values.get("CURL_CA_BUNDLE").filter(|path| !path.is_empty()))
                .map(PathBuf::from),
        })
    }
}

pub(crate) fn load_api_values(directory: &Path) -> Result<Values> {
    load_values_with_validation(directory, |name, values| {
        API_SETTINGS.contains(&name)
            && (name != "CURL_CA_BUNDLE" || value(values, "REQUESTS_CA_BUNDLE", "").is_empty())
    })
}

// Config の公開フィールドを変えず、同じ設定値から利用制限の上限を読み取る。
pub fn rate_limit_max(values: &Values) -> Result<Duration> {
    let Some(raw) = values.get("RATE_LIMIT_MAX_SECOND") else {
        return Ok(DEFAULT_RATE_LIMIT_MAX);
    };
    let seconds = raw
        .trim()
        .parse::<NonZeroU32>()
        .context("RATE_LIMIT_MAX_SECOND must be an integer between 1 and 4294967295")?;
    Ok(Duration::from_secs(seconds.get().into()))
}

fn value<'a>(values: &'a Values, name: &str, default: &'a str) -> &'a str {
    values.get(name).map(String::as_str).unwrap_or(default)
}

fn duration(values: &Values, name: &str, default: &str, allow_zero: bool) -> Result<Duration> {
    let seconds: f64 = value(values, name, default)
        .trim()
        .parse()
        .with_context(|| format!("{name} must be a number"))?;
    let duration = Duration::try_from_secs_f64(seconds)
        .with_context(|| format!("{name} must be finite and non-negative"))?;
    if !allow_zero && duration.is_zero() {
        bail!("{name} must be greater than zero");
    }
    Ok(duration)
}

pub fn server_port(directory: &Path) -> Result<u16> {
    let values = load_values_with_validation(directory, |name, _| name == "SERVER_PORT")?;
    value(&values, "SERVER_PORT", "9171")
        .trim()
        .parse()
        .context("SERVER_PORT must be an integer between 0 and 65535")
}

pub fn load_values(directory: &Path) -> Result<Values> {
    load_values_with_validation(directory, |name, _| {
        name == "SERVER_PORT" || API_SETTINGS.contains(&name)
    })
}

fn load_values_with_validation(
    directory: &Path,
    is_consumed_setting: impl Fn(&str, &Values) -> bool,
) -> Result<Values> {
    let mut values = Values::new();
    // 作業ディレクトリから親へ探索し、最初に見つかった .env のみを読み込む。
    for ancestor in directory.ancestors() {
        let path = ancestor.join(".env");
        match fs::read_to_string(&path) {
            Ok(contents) => {
                values = parse_env(&contents);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("Could not read .env"),
        }
    }
    let mut invalid_names = Vec::new();
    for (name, value) in std::env::vars_os() {
        let Ok(name) = name.into_string() else {
            continue;
        };
        // Windows のプロセス環境変数名は大文字・小文字を区別しない。
        #[cfg(windows)]
        let name = name.to_ascii_uppercase();
        match value.into_string() {
            Ok(value) => {
                values.insert(name, value);
            }
            Err(_) => invalid_names.push(name),
        }
    }
    // 環境変数の優先順位を確定し、消費する不正値だけを機密値なしで拒否する。
    for name in invalid_names {
        if is_consumed_setting(&name, &values) {
            bail!("Environment variable '{name}' must be valid UTF-8");
        }
    }
    Ok(values)
}

pub fn parse_env(contents: &str) -> Values {
    let mut values = Values::new();
    for line in contents.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((key, raw)) = line.split_once('=') {
            let raw = raw.trim();
            let quoted = raw.len() >= 2
                && ((raw.starts_with('"') && raw.ends_with('"'))
                    || (raw.starts_with('\'') && raw.ends_with('\'')));
            let value = if quoted { &raw[1..raw.len() - 1] } else { raw };
            values.insert(key.trim().to_owned(), value.to_owned());
        }
    }
    values
}
