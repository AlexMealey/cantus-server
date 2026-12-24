// Each test file uses a different part of this.
#![allow(dead_code)]

use axum::{
    Router,
    body::Body,
    http::{Request, header},
    response::Response,
};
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
        let config = Config::from_lookup(|key| match key {
            "CANTUS_DATA_DIR" => Some(data.path().to_str().unwrap().into()),
            "CANTUS_MIN_FREE_GB" => Some("0".into()),
            "CANTUS_BEHIND_PROXY" => Some("true".into()),
            _ => None,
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
