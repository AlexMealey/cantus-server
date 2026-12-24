// Each test file uses a different part of this.
#![allow(dead_code)]

use std::path::{Path, PathBuf};

use axum::{
    Router,
    body::Body,
    http::{Request, header},
    response::Response,
};
use base64ct::{Base64, Encoding};
use cantus_server::{config::Config, server};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tempfile::TempDir;
use tower::ServiceExt;

pub const PASSWORD: &str = "correct horse battery";

pub struct Server {
    pub router: Router,
    pub db: SqlitePool,
    pub setup_token: Option<String>,
    pub state: cantus_server::api::AppState,
    pub data: TempDir,
}

pub struct Device {
    pub access: String,
    pub refresh: String,
    pub id: String,
}

impl Server {
    /// Sends any request; `headers` are name and value pairs.
    pub async fn raw(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Body,
    ) -> Response {
        let mut request = Request::builder().method(method).uri(path);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = request.body(body).unwrap();
        self.router.clone().oneshot(request).await.unwrap()
    }

    pub async fn empty() -> Self {
        let data = TempDir::new().unwrap();
        Self::open(data).await
    }

    /// Starts on an existing data directory, as after a restart.
    pub async fn open(data: TempDir) -> Self {
        Self::open_with(data, &[]).await
    }

    pub async fn open_with(data: TempDir, settings: &[(&str, &str)]) -> Self {
        let config = Config::from_lookup(|key| match key {
            "CANTUS_DATA_DIR" => Some(data.path().to_str().unwrap().into()),
            "CANTUS_MIN_FREE_GB" => Some("0".into()),
            "CANTUS_BEHIND_PROXY" => Some("true".into()),
            _ => settings
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| value.to_string()),
        })
        .unwrap();
        let app = server::build(&config).await.unwrap();
        Self {
            router: app.router,
            db: app.db,
            setup_token: app.setup_token,
            state: app.state,
            data,
        }
    }

    /// A server with the administrator "root".
    pub async fn new() -> (Self, Device) {
        let server = Self::empty().await;
        let input = json!({"setup_token": server.setup_token, "username": "Root",
            "password": PASSWORD, "device_name": "Test"});
        let (status, body) = server.call("POST", "/setup", "", input).await;
        assert_eq!(status, 200, "{body}");
        (server, device(&body))
    }

    pub async fn call_from(
        &self,
        forwarded: &str,
        method: &str,
        path: &str,
        access: &str,
        body: Value,
    ) -> (u16, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(format!("/api/v1{path}"))
            .header("x-forwarded-for", forwarded)
            .header(header::CONTENT_TYPE, "application/json");
        if !access.is_empty() {
            request = request.header(header::AUTHORIZATION, format!("Bearer {access}"));
        }
        let request = request.body(Body::from(body.to_string())).unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let status = response.status().as_u16();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    pub async fn call(&self, method: &str, path: &str, access: &str, body: Value) -> (u16, Value) {
        self.call_from("192.0.2.1", method, path, access, body)
            .await
    }

    /// Asserts a failure and its code.
    pub async fn fails(&self, method: &str, path: &str, access: &str, body: Value, code: &str) {
        let (status, reply) = self.call(method, path, access, body).await;
        assert!(status >= 400, "{method} {path} should fail: {reply}");
        assert_eq!(reply["error"]["code"], code, "{method} {path}: {reply}");
    }

    pub async fn login(&self, username: &str, password: &str) -> (u16, Value) {
        let input = json!({"username": username, "password": password, "device_name": "Phone"});
        self.call("POST", "/auth/login", "", input).await
    }

    pub async fn join(&self, manager: &Device, username: &str, role: &str) -> Device {
        let invite = json!({"role": role, "expires_in_days": 7});
        let (status, link) = self.call("POST", "/invites", &manager.access, invite).await;
        assert_eq!(status, 200, "{link}");
        let (status, body) = self.accept(&link, username).await;
        assert_eq!(status, 200, "{body}");
        device(&body)
    }

    pub async fn accept(&self, link: &Value, username: &str) -> (u16, Value) {
        let input = json!({"token": link["token"], "username": username,
            "password": PASSWORD, "device_name": "Laptop"});
        self.call("POST", "/links/accept", "", input).await
    }

    pub async fn refresh(&self, token: &str) -> (u16, Value) {
        let input = json!({"refresh_token": token});
        self.call("POST", "/auth/refresh", "", input).await
    }

    pub async fn me(&self, access: &str) -> u16 {
        self.call("GET", "/me", access, Value::Null).await.0
    }

    pub async fn update(&self, actor: &Device, target: &Device, change: Value) -> (u16, Value) {
        let path = format!("/users/{}", target.id);
        self.call("PATCH", &path, &actor.access, change).await
    }
}

pub fn device(body: &Value) -> Device {
    let text = |value: &Value| value.as_str().unwrap().to_owned();
    Device {
        access: text(&body["access_token"]),
        refresh: text(&body["refresh_token"]),
        id: text(&body["user"]["id"]),
    }
}

pub const PNG: &[u8] = b"\x89PNG\r\n\x1a\n and some pixels";

pub fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name),
    )
    .unwrap()
}

impl Server {
    pub async fn create_upload(&self, device: &Device, name: &str, size: usize) -> (u16, String) {
        let metadata = format!("filename {}", Base64::encode_string(name.as_bytes()));
        let headers = [
            ("authorization", format!("Bearer {}", device.access)),
            ("tus-resumable", "1.0.0".into()),
            ("upload-length", size.to_string()),
            ("upload-metadata", metadata),
        ];
        let headers: Vec<_> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let response = self
            .raw("POST", "/api/v1/uploads", &headers, Body::empty())
            .await;
        let location = response.headers().get("location");
        let location = location
            .map_or("", |value| value.to_str().unwrap())
            .to_owned();
        (response.status().as_u16(), location)
    }

    /// Returns the status and the new offset.
    pub async fn send(
        &self,
        device: &Device,
        location: &str,
        offset: usize,
        body: Body,
    ) -> (u16, usize) {
        let (token, offset) = (format!("Bearer {}", device.access), offset.to_string());
        let headers = [
            ("authorization", token.as_str()),
            ("tus-resumable", "1.0.0"),
            ("upload-offset", &offset),
            ("content-type", "application/offset+octet-stream"),
        ];
        let response = self.raw("PATCH", location, &headers, body).await;
        let status = response.status().as_u16();
        (status, header(&response, "upload-offset"))
    }

    pub async fn offset(&self, device: &Device, location: &str) -> usize {
        let token = format!("Bearer {}", device.access);
        let headers = [
            ("authorization", token.as_str()),
            ("tus-resumable", "1.0.0"),
        ];
        header(
            &self.raw("HEAD", location, &headers, Body::empty()).await,
            "upload-offset",
        )
    }

    /// Uploads a whole fixture and returns what the server says about it.
    pub async fn upload(&self, device: &Device, name: &str) -> Value {
        let bytes = fixture(name);
        let (status, location) = self.create_upload(device, name, bytes.len()).await;
        assert_eq!(status, 201);
        let size = bytes.len();
        assert_eq!(
            self.send(device, &location, 0, bytes.into()).await,
            (204, size)
        );
        self.info(device, &location).await.1
    }

    pub async fn info(&self, device: &Device, location: &str) -> (u16, Value) {
        let path = location.strip_prefix("/api/v1").unwrap();
        self.call("GET", path, &device.access, Value::Null).await
    }

    pub async fn publish(
        &self,
        device: &Device,
        title: &str,
        tracks: &[(&Value, &str)],
    ) -> (u16, Value) {
        let tracks: Vec<_> = tracks
            .iter()
            .enumerate()
            .map(|(index, (upload, title))| {
                json!({"upload_id": upload["id"], "disc": 1, "number": index + 1,
                    "title": title, "artists": ["Test  Artist"]})
            })
            .collect();
        let release = json!({"title": title, "kind": "album", "year": 2024,
            "artists": ["test artist"], "tracks": tracks});
        self.call("POST", "/releases", &device.access, release)
            .await
    }

    pub async fn delete(&self, device: &Device, release: &Value) -> u16 {
        let path = format!("/releases/{}", release["release"]["id"].as_str().unwrap());
        self.call("DELETE", &path, &device.access, Value::Null)
            .await
            .0
    }

    /// As if 30 days had passed.
    pub async fn empty_trash(&self) {
        sqlx::query("UPDATE changes SET created_at = 0")
            .execute(&self.db)
            .await
            .unwrap();
        self.state.clean_up().await;
    }

    pub async fn media_token(&self, device: &Device) -> String {
        let (_, body) = self
            .call("GET", "/me/media-token", &device.access, Value::Null)
            .await;
        body["token"].as_str().unwrap().into()
    }

    /// Stored files below a folder of the data directory.
    pub fn files(&self, folder: &str) -> Vec<PathBuf> {
        fn walk(path: &Path, found: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(path).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, found)
                } else {
                    found.push(path)
                }
            }
        }
        let mut found = Vec::new();
        walk(&self.data.path().join(folder), &mut found);
        found
    }
}

pub fn header(response: &axum::response::Response, name: &str) -> usize {
    let value = response.headers().get(name);
    value.map_or(0, |value| value.to_str().unwrap().parse().unwrap())
}

impl Server {
    pub async fn get(&self, device: &Device, path: &str) -> Value {
        let (status, body) = self.call("GET", path, &device.access, Value::Null).await;
        assert_eq!(status, 200, "{path}: {body}");
        body
    }

    /// An album of three songs; returns it and the songs' IDs.
    pub async fn album(&self, device: &Device) -> (Value, Vec<String>) {
        let mut uploads = Vec::new();
        for name in ["tone.flac", "tone.mp3", "tone.m4a"] {
            uploads.push(self.upload(device, name).await);
        }
        let songs = ["Déjà Vu", "Back in Time", "NOT \"Alone\""];
        let tracks: Vec<_> = uploads.iter().zip(songs).collect();
        let (status, album) = self.publish(device, "First Light", &tracks).await;
        assert_eq!(status, 200, "{album}");
        let ids = album["tracks"].as_array().unwrap().iter();
        let ids = ids.map(|track| track["recording_id"].as_str().unwrap().to_owned());
        let ids = ids.collect();
        (album, ids)
    }
}
