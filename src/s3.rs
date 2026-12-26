//! The few S3 requests that Cantus needs, signed with AWS Signature Version 4.
//! Works with every provider that accepts the bucket's name in the path.

use std::{
    fmt,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, bail, ensure};
use futures_util::stream;
use hmac::{Hmac, KeyInit, Mac};
use reqwest::{Body, Client, Method, Response, StatusCode, Url, header};
use sha2::{Digest, Sha256};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncWriteExt},
};

use crate::library::hex;

/// For requests without a file.
const PATIENCE: Duration = Duration::from_secs(30);
/// Bytes per second below which a transfer is given up.
const SLOWEST: u64 = 50_000;
const CHUNK: usize = 256 * 1024;
/// Links stay the same for this long, so that browsers' caches keep working.
const PERIOD: i64 = 12 * 60 * 60;

#[derive(Clone)]
pub struct Settings {
    /// Without a path
    pub endpoint: Url,
    pub region: String,
    pub bucket: String,
    pub access_key: String,
    pub secret_key: String,
}

impl fmt::Debug for Settings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{} ({})", self.endpoint, self.bucket, self.region)
    }
}

#[derive(Debug, PartialEq)]
pub enum Fetched {
    Whole,
    Missing,
    /// Trying again would not help.
    Damaged,
}

pub struct Storage {
    settings: Settings,
    host: String,
    client: Client,
}

impl Storage {
    pub fn new(settings: &Settings) -> anyhow::Result<Self> {
        let host = settings.endpoint.host_str().context("no host")?;
        Ok(Self {
            host: match settings.endpoint.port() {
                Some(port) => format!("{host}:{port}"),
                None => host.to_owned(),
            },
            settings: settings.clone(),
            client: Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
        })
    }

    /// An address that lets anyone read a file for the next 12 to 24 hours.
    ///
    /// Scripts (`cors`) get a different one than players. Otherwise a browser
    /// could give them the player's cached reply, which lacks the CORS headers.
    pub fn link(&self, key: &str, now: i64, cors: bool) -> String {
        let time = stamp(now / PERIOD * PERIOD);
        let lifetime = 2 * PERIOD - i64::from(cors);
        let query = self
            .settings
            .presign(&self.host, &self.path(key), &time, lifetime);
        let origin = self.settings.endpoint.as_str().trim_end_matches('/');
        format!("{origin}{}?{query}", self.path(key))
    }

    /// The size of a file, or `None` if there is no such file.
    pub async fn size(&self, key: &str) -> anyhow::Result<Option<u64>> {
        let request = self.request(Method::HEAD, &self.path(key), "", &hash(b""));
        let response = send(request, PATIENCE).await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let response = check(response).await?;
        let size = response.headers().get(header::CONTENT_LENGTH);
        let size = size.and_then(|value| value.to_str().ok()?.parse().ok());
        Ok(Some(size.context("the bucket did not tell a file's size")?))
    }

    /// The keys that start with `prefix`, at most 1000. They must not need
    /// escaping in XML.
    pub async fn list(&self, prefix: &str) -> anyhow::Result<Vec<String>> {
        let path = format!("/{}", self.settings.bucket);
        let query = format!("list-type=2&prefix={}", escape(prefix));
        let request = self.request(Method::GET, &path, &query, &hash(b""));
        let response = check(send(request, PATIENCE).await?).await?;
        let body = tokio::time::timeout(PATIENCE, response.text()).await;
        let body = body.context("the bucket is too slow")?;
        let body = body.map_err(|error| error.without_url())?;
        ensure!(
            body.contains("<ListBucketResult"),
            "the bucket did not send a list"
        );
        let keys = body.split("<Key>").skip(1);
        let keys = keys.filter_map(|rest| Some(rest.split_once("</Key>")?.0.to_owned()));
        Ok(keys.collect())
    }

    /// Succeeds if there is no such file.
    pub async fn delete(&self, key: &str) -> anyhow::Result<()> {
        let request = self.request(Method::DELETE, &self.path(key), "", &hash(b""));
        let response = send(request, PATIENCE).await?;
        if response.status() != StatusCode::NOT_FOUND {
            check(response).await?;
        }
        Ok(())
    }

    /// Stores a file, whose SHA-256 the bucket checks too.
    pub async fn put(
        &self,
        key: &str,
        path: &Path,
        sha256: &str,
        mime: &str,
    ) -> anyhow::Result<()> {
        let file = File::open(path).await?;
        let size = file.metadata().await?.len();
        let chunks = stream::try_unfold(file, |mut file| async move {
            let mut chunk = vec![0; CHUNK];
            let length = file.read(&mut chunk).await?;
            chunk.truncate(length);
            Ok::<_, std::io::Error>((length > 0).then_some((chunk, file)))
        });
        let request = self
            .request(Method::PUT, &self.path(key), "", sha256)
            .header(header::CONTENT_LENGTH, size)
            .header(header::CONTENT_TYPE, mime)
            .header(
                header::CACHE_CONTROL,
                "private, max-age=31536000, immutable",
            )
            .body(Body::wrap_stream(chunks));
        check(send(request, patience(size)).await?).await?;
        let stored = self.size(key).await?;
        ensure!(stored == Some(size), "the bucket did not keep the file");
        Ok(())
    }

    /// Writes a file to `path`.
    pub async fn get(&self, key: &str, path: &Path, sha256: &str) -> anyhow::Result<Fetched> {
        let request = self.request(Method::GET, &self.path(key), "", &hash(b""));
        let response = send(request, PATIENCE).await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(Fetched::Missing);
        }
        let mut response = check(response).await?;
        let limit = patience(response.content_length().unwrap_or(1 << 30));
        let transfer = async {
            let mut file = File::create(path).await?;
            let mut hasher = Sha256::new();
            while let Some(chunk) = response.chunk().await.map_err(|e| e.without_url())? {
                hasher.update(&chunk);
                file.write_all(&chunk).await?;
            }
            file.flush().await?;
            Ok(if hex(&hasher.finalize()) == sha256 {
                Fetched::Whole
            } else {
                Fetched::Damaged
            })
        };
        tokio::time::timeout(limit, transfer)
            .await
            .context("the bucket is too slow")?
    }

    /// Keys need no escaping: they consist of hashes and fixed names.
    fn path(&self, key: &str) -> String {
        format!("/{}/{key}", self.settings.bucket)
    }

    /// `query` is escaped and in alphabetical order.
    fn request(
        &self,
        method: Method,
        path: &str,
        query: &str,
        payload: &str,
    ) -> reqwest::RequestBuilder {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let time = stamp(now.map_or(0, |time| time.as_secs() as i64));
        let headers = [
            ("host", self.host.as_str()),
            ("x-amz-content-sha256", payload),
            ("x-amz-date", &time),
        ];
        let authorization =
            self.settings
                .authorization(method.as_str(), path, query, &headers, payload, &time);
        let mut url = self.settings.endpoint.clone();
        url.set_path(path);
        url.set_query((!query.is_empty()).then_some(query));
        self.client
            .request(method, url)
            .header("x-amz-content-sha256", payload)
            .header("x-amz-date", &time)
            .header(header::AUTHORIZATION, authorization)
    }
}

fn patience(size: u64) -> Duration {
    PATIENCE + Duration::from_secs(size / SLOWEST)
}

async fn send(request: reqwest::RequestBuilder, limit: Duration) -> anyhow::Result<Response> {
    let reply = tokio::time::timeout(limit, request.send());
    let reply = reply.await.context("the bucket does not answer")?;
    reply.map_err(|error| anyhow::Error::new(error.without_url()).context("no reply from bucket"))
}

async fn check(mut response: Response) -> anyhow::Result<Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    // The reason is in an XML document, such as <Code>AccessDenied</Code>.
    let mut body = Vec::new();
    while let Ok(Ok(Some(chunk))) = tokio::time::timeout(PATIENCE, response.chunk()).await {
        body.extend_from_slice(&chunk);
        if body.len() > 4096 {
            break;
        }
    }
    let body = String::from_utf8_lossy(&body);
    let code = body.split_once("<Code>").map_or("", |(_, rest)| rest);
    let code = code.split_once('<').map_or("", |(code, _)| code);
    bail!("the bucket refused: {status} {code}");
}

impl Settings {
    fn scope(&self, time: &str) -> String {
        format!("{}/{}/s3/aws4_request", &time[..8], self.region)
    }

    /// `headers` are in alphabetical order.
    fn sign(
        &self,
        method: &str,
        path: &str,
        query: &str,
        headers: &[(&str, &str)],
        payload: &str,
        time: &str,
    ) -> String {
        let lines: String = headers
            .iter()
            .map(|(name, value)| format!("{name}:{value}\n"))
            .collect();
        let request = format!(
            "{method}\n{path}\n{query}\n{lines}\n{}\n{payload}",
            names(headers)
        );
        let text = format!(
            "AWS4-HMAC-SHA256\n{time}\n{}\n{}",
            self.scope(time),
            hash(request.as_bytes())
        );
        let mut key = format!("AWS4{}", self.secret_key).into_bytes();
        for part in [&time[..8], &self.region, "s3", "aws4_request", &text] {
            let mut mac = Hmac::<Sha256>::new_from_slice(&key).expect("any length works");
            mac.update(part.as_bytes());
            key = mac.finalize().into_bytes().to_vec();
        }
        hex(&key)
    }

    fn authorization(
        &self,
        method: &str,
        path: &str,
        query: &str,
        headers: &[(&str, &str)],
        payload: &str,
        time: &str,
    ) -> String {
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{},SignedHeaders={},Signature={}",
            self.access_key,
            self.scope(time),
            names(headers),
            self.sign(method, path, query, headers, payload, time)
        )
    }

    /// The query of an address that is valid for `lifetime` seconds.
    fn presign(&self, host: &str, path: &str, time: &str, lifetime: i64) -> String {
        let credential = format!("{}/{}", self.access_key, self.scope(time));
        let query = format!(
            "X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential={}&X-Amz-Date={time}\
             &X-Amz-Expires={lifetime}&X-Amz-SignedHeaders=host",
            escape(&credential)
        );
        let headers = [("host", host)];
        let signature = self.sign("GET", path, &query, &headers, "UNSIGNED-PAYLOAD", time);
        format!("{query}&X-Amz-Signature={signature}")
    }
}

fn names(headers: &[(&str, &str)]) -> String {
    let names: Vec<_> = headers.iter().map(|(name, _)| *name).collect();
    names.join(";")
}

fn hash(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn escape(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(byte).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

/// Unix time as `20130524T000000Z`.
fn stamp(time: i64) -> String {
    let (days, seconds) = (time.div_euclid(86400), time.rem_euclid(86400));
    // Counts from March of the year 0, so that leap days come last.
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day = days.rem_euclid(146_097);
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let shifted = (5 * day + 2) / 153;
    let date = day - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 {
        shifted + 3
    } else {
        shifted - 9
    };
    let year = year + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{date:02}T{:02}{:02}{:02}Z",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// From Amazon's documentation of Signature Version 4.
    fn example() -> Settings {
        Settings {
            endpoint: "https://s3.amazonaws.com".parse().unwrap(),
            region: "us-east-1".into(),
            bucket: "examplebucket".into(),
            access_key: "AKIAIOSFODNN7EXAMPLE".into(),
            secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
        }
    }
    const HOST: &str = "examplebucket.s3.amazonaws.com";

    #[test]
    fn links_are_signed_as_documented() {
        let query = example().presign(HOST, "/test.txt", "20130524T000000Z", 86400);
        assert_eq!(
            query,
            "X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20130524\
             %2Fus-east-1%2Fs3%2Faws4_request&X-Amz-Date=20130524T000000Z&X-Amz-Expires=86400\
             &X-Amz-SignedHeaders=host&X-Amz-Signature=\
             aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"
        );
    }

    #[test]
    fn requests_are_signed_as_documented() {
        let (empty, time) = (hash(b""), "20130524T000000Z");
        let headers = [
            ("host", HOST),
            ("range", "bytes=0-9"),
            ("x-amz-content-sha256", &empty),
            ("x-amz-date", time),
        ];
        let signature = example().sign("GET", "/test.txt", "", &headers, &empty, time);
        assert_eq!(
            signature,
            "f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
    }

    #[test]
    fn times_are_written_as_dates() {
        for (time, text) in [
            (0, "19700101T000000Z"),
            (951_782_399, "20000228T235959Z"),
            (951_782_400, "20000229T000000Z"),
            (1_369_353_600, "20130524T000000Z"),
            (1_798_761_599, "20261231T235959Z"),
        ] {
            assert_eq!(stamp(time), text);
        }
    }

    #[test]
    fn links_change_twice_a_day_and_logs_show_no_keys() {
        let client = Storage::new(&example()).unwrap();
        let link = |now| client.link("music/ab/abc.flac", now, false);
        assert!(link(0).starts_with("https://s3.amazonaws.com/examplebucket/music/ab/abc.flac?"));
        assert_eq!(link(0), link(PERIOD - 1));
        assert_ne!(link(0), link(PERIOD));
        assert_ne!(link(0), client.link("music/ab/abc.flac", 0, true));
        let shown = format!("{:?}", example());
        assert!(
            !shown.contains("wJalr") && !shown.contains("AKIA"),
            "{shown}"
        );
    }
}
