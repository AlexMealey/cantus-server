use std::{net::SocketAddr, path::PathBuf, time::Duration};

use anyhow::{Context, bail, ensure};
use axum::http::{HeaderValue, Uri};
use reqwest::Url;

use crate::s3;

/// Runtime settings, read from `CANTUS_*` environment variables.
#[derive(Debug, Clone)]
pub struct Config {
    pub listen: SocketAddr,
    pub data_dir: PathBuf,
    pub server_name: String,
    /// Exact origins allowed to call the API from a browser.
    pub cors_origins: Vec<HeaderValue>,
    /// Built web app to serve next to the API.
    pub web_dir: Option<PathBuf>,
    /// Bytes of disk space that uploads must leave free.
    pub min_free: u64,
    /// Set when a reverse proxy is the only way to reach the server. Clients
    /// could otherwise forge their address.
    pub behind_proxy: bool,
    /// How long open requests may continue after a shutdown signal. Kept below
    /// Docker's default 10 second kill timeout.
    pub shutdown_grace: Duration,
    pub services: Services,
    /// The program that makes smaller files
    pub ffmpeg: String,
    /// Where originals go. They stay in `data_dir` if unset.
    pub s3: Option<s3::Settings>,
}

/// Where to look up music. Mirrors work too.
#[derive(Debug, Clone)]
pub struct Services {
    pub musicbrainz: Url,
    pub cover_art: Url,
    pub lrclib: Url,
    pub lastfm: Url,
}

impl Config {
    pub fn from_env() -> anyhow::Result<Self> {
        // An unreadable value must fail loudly, not fall back to a default.
        for (key, value) in std::env::vars_os() {
            let key = key.to_string_lossy();
            ensure!(
                !key.starts_with("CANTUS_") || value.to_str().is_some(),
                "{key} is not valid UTF-8"
            );
        }
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Empty values count as unset, so compose files can pass variables through.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let get = |key: &str| {
            lookup(key)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        };

        let service = |key: &str, default: &str| -> anyhow::Result<Url> {
            let url = Url::parse(get(key).as_deref().unwrap_or(default))
                .ok()
                .filter(|url| matches!(url.scheme(), "http" | "https"));
            url.with_context(|| format!("{key} must start with http:// or https://"))
        };

        Ok(Self {
            listen: get("CANTUS_LISTEN")
                .as_deref()
                .unwrap_or("127.0.0.1:9090")
                .parse()
                .context("CANTUS_LISTEN must be an IP address and port, such as 0.0.0.0:9090")?,
            data_dir: get("CANTUS_DATA_DIR")
                .unwrap_or_else(|| "data".into())
                .into(),
            server_name: get("CANTUS_SERVER_NAME").unwrap_or_else(|| "Cantus".into()),
            cors_origins: get("CANTUS_CORS_ORIGINS")
                .unwrap_or_default()
                .split(',')
                .map(str::trim)
                .filter(|origin| !origin.is_empty())
                .map(parse_origin)
                .collect::<Result<_, _>>()
                .context("CANTUS_CORS_ORIGINS is invalid")?,
            web_dir: get("CANTUS_WEB_DIR").map(PathBuf::from),
            min_free: get("CANTUS_MIN_FREE_GB")
                .as_deref()
                .unwrap_or("5")
                .parse::<u32>()
                .map(|gigabytes| u64::from(gigabytes) * 1_000_000_000)
                .context("CANTUS_MIN_FREE_GB must be a whole number")?,
            behind_proxy: match get("CANTUS_BEHIND_PROXY").as_deref() {
                None | Some("false") => false,
                Some("true") => true,
                Some(_) => bail!("CANTUS_BEHIND_PROXY must be true or false"),
            },
            ffmpeg: get("CANTUS_FFMPEG").unwrap_or_else(|| "ffmpeg".into()),
            shutdown_grace: Duration::from_secs(8),
            s3: bucket(get)?,
            services: Services {
                musicbrainz: service("CANTUS_MUSICBRAINZ_URL", "https://musicbrainz.org/ws/2")?,
                cover_art: service("CANTUS_COVER_ART_URL", "https://coverartarchive.org")?,
                lrclib: service("CANTUS_LRCLIB_URL", "https://lrclib.net/api")?,
                lastfm: service("CANTUS_LASTFM_URL", "https://ws.audioscrobbler.com/2.0/")?,
            },
        })
    }
}

const S3: [&str; 5] = [
    "CANTUS_S3_ENDPOINT",
    "CANTUS_S3_REGION",
    "CANTUS_S3_BUCKET",
    "CANTUS_S3_ACCESS_KEY",
    "CANTUS_S3_SECRET_KEY",
];

/// All or none of these settings are needed.
fn bucket(get: impl Fn(&str) -> Option<String>) -> anyhow::Result<Option<s3::Settings>> {
    let values = S3.map(get);
    if values.iter().all(Option::is_none) {
        return Ok(None);
    }
    for (key, value) in S3.iter().zip(&values) {
        ensure!(value.is_some(), "{key} is missing. A bucket needs it too");
    }
    let [endpoint, region, bucket, access_key, secret_key] = values.map(Option::unwrap_or_default);
    let endpoint = Url::parse(&endpoint)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .filter(|url| url.path() == "/" && url.query().is_none() && url.username().is_empty());
    let named = |byte: u8| byte.is_ascii_alphanumeric() || b".-_".contains(&byte);
    ensure!(
        bucket.bytes().all(named),
        "CANTUS_S3_BUCKET must be only the bucket's name"
    );
    Ok(Some(s3::Settings {
        endpoint: endpoint
            .context("CANTUS_S3_ENDPOINT must be like https://s3.example, without the bucket")?,
        region,
        bucket,
        access_key,
        secret_key,
    }))
}

/// Normalises to the form browsers send in `Origin`, so that a trailing slash
/// or explicit default port does not silently block the web app.
fn parse_origin(input: &str) -> anyhow::Result<HeaderValue> {
    let uri: Uri = input
        .parse()
        .with_context(|| format!("{input:?} is not an origin"))?;
    let scheme = uri.scheme_str().unwrap_or_default();
    let default_port = match scheme {
        "http" => ":80",
        "https" => ":443",
        _ => bail!("{input:?} must start with http:// or https://"),
    };
    let authority = uri.authority().map(|a| a.as_str()).unwrap_or_default();
    ensure!(
        !authority.is_empty() && !authority.contains(['@', '*']),
        "{input:?} must name one exact host"
    );
    ensure!(
        uri.path() == "/" && uri.query().is_none(),
        "{input:?} must not contain a path"
    );
    let authority = authority.strip_suffix(default_port).unwrap_or(authority);
    Ok(format!("{scheme}://{authority}")
        .to_ascii_lowercase()
        .parse()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(vars: &[(&str, &str)]) -> anyhow::Result<Config> {
        Config::from_lookup(|key| {
            vars.iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| value.to_string())
        })
    }

    #[test]
    fn defaults_apply_to_missing_and_empty_values() {
        for vars in [
            &[][..],
            &[("CANTUS_LISTEN", ""), ("CANTUS_WEB_DIR", " ")][..],
        ] {
            let config = config(vars).unwrap();
            assert_eq!(config.listen, "127.0.0.1:9090".parse().unwrap());
            assert_eq!(config.web_dir, None);
            assert!(config.cors_origins.is_empty());
        }
    }

    #[test]
    fn origins_are_normalised() {
        let config = config(&[(
            "CANTUS_CORS_ORIGINS",
            "https://Music.example/, https://a.example:443,http://localhost:5173",
        )])
        .unwrap();
        assert_eq!(
            config.cors_origins,
            [
                "https://music.example",
                "https://a.example",
                "http://localhost:5173"
            ]
        );
    }

    #[test]
    fn a_bucket_needs_all_of_its_settings() {
        let all = [
            ("CANTUS_S3_ENDPOINT", "https://s3.example"),
            ("CANTUS_S3_REGION", "auto"),
            ("CANTUS_S3_BUCKET", "music"),
            ("CANTUS_S3_ACCESS_KEY", "key"),
            ("CANTUS_S3_SECRET_KEY", "secret"),
        ];
        assert!(config(&[]).unwrap().s3.is_none());
        assert_eq!(config(&all).unwrap().s3.unwrap().bucket, "music");
        for index in 0..all.len() {
            let mut some = all;
            some[index].1 = "";
            let error = config(&some).unwrap_err().to_string();
            assert!(error.starts_with(all[index].0), "{error}");
        }
        for (index, value) in [
            (0, "s3.example"),
            (0, "https://s3.example/music"),
            (2, "a/b"),
        ] {
            let mut wrong = all;
            wrong[index].1 = value;
            assert!(config(&wrong).is_err(), "{value}");
        }
    }

    #[test]
    fn invalid_values_are_rejected() {
        for origin in [
            "*",
            "music.example",
            "https://*.example",
            "https://a.example/app",
            "ftp://a.example",
        ] {
            assert!(
                config(&[("CANTUS_CORS_ORIGINS", origin)]).is_err(),
                "{origin}"
            );
        }
        assert!(config(&[("CANTUS_LISTEN", "9090")]).is_err());
        assert!(config(&[("CANTUS_BEHIND_PROXY", "yes")]).is_err());
    }
}
