//! Accounts, sessions, links and permissions, through the HTTP API.

use axum::{
    Router,
    body::Body,
    http::{Request, header},
};
use cantus_server::{config::Config, server};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tempfile::TempDir;
use tower::ServiceExt;

const PASSWORD: &str = "correct horse battery";

struct Server {
    router: Router,
    db: SqlitePool,
    setup_token: Option<String>,
    _data: TempDir,
}

struct Device {
    access: String,
    refresh: String,
    id: String,
}

impl Server {
    async fn empty() -> Self {
        let data = TempDir::new().unwrap();
        let config = Config::from_lookup(|key| match key {
            "CANTUS_DATA_DIR" => Some(data.path().to_str().unwrap().into()),
            "CANTUS_BEHIND_PROXY" => Some("true".into()),
            _ => None,
        })
        .unwrap();
        let app = server::build(&config).await.unwrap();
        Self {
            router: app.router,
            db: app.db,
            setup_token: app.setup_token,
            _data: data,
        }
    }

    /// A server with the administrator "root".
    async fn new() -> (Self, Device) {
        let server = Self::empty().await;
        let input = json!({"setup_token": server.setup_token, "username": "Root",
            "password": PASSWORD, "device_name": "Test"});
        let (status, body) = server.call("POST", "/setup", "", input).await;
        assert_eq!(status, 200, "{body}");
        (server, device(&body))
    }

    async fn call_from(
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

    async fn call(&self, method: &str, path: &str, access: &str, body: Value) -> (u16, Value) {
        self.call_from("192.0.2.1", method, path, access, body)
            .await
    }

    /// Asserts a failure and its code.
    async fn fails(&self, method: &str, path: &str, access: &str, body: Value, code: &str) {
        let (status, reply) = self.call(method, path, access, body).await;
        assert!(status >= 400, "{method} {path} should fail: {reply}");
        assert_eq!(reply["error"]["code"], code, "{method} {path}: {reply}");
    }

    async fn login(&self, username: &str, password: &str) -> (u16, Value) {
        let input = json!({"username": username, "password": password, "device_name": "Phone"});
        self.call("POST", "/auth/login", "", input).await
    }

    async fn join(&self, manager: &Device, username: &str, role: &str) -> Device {
        let invite = json!({"role": role, "expires_in_days": 7});
        let (status, link) = self.call("POST", "/invites", &manager.access, invite).await;
        assert_eq!(status, 200, "{link}");
        let (status, body) = self.accept(&link, username).await;
        assert_eq!(status, 200, "{body}");
        device(&body)
    }

    async fn accept(&self, link: &Value, username: &str) -> (u16, Value) {
        let input = json!({"token": link["token"], "username": username,
            "password": PASSWORD, "device_name": "Laptop"});
        self.call("POST", "/links/accept", "", input).await
    }

    async fn refresh(&self, token: &str) -> (u16, Value) {
        let input = json!({"refresh_token": token});
        self.call("POST", "/auth/refresh", "", input).await
    }

    async fn me(&self, access: &str) -> u16 {
        self.call("GET", "/me", access, Value::Null).await.0
    }

    async fn update(&self, actor: &Device, target: &Device, change: Value) -> (u16, Value) {
        let path = format!("/users/{}", target.id);
        self.call("PATCH", &path, &actor.access, change).await
    }
}

fn device(body: &Value) -> Device {
    let text = |value: &Value| value.as_str().unwrap().to_owned();
    Device {
        access: text(&body["access_token"]),
        refresh: text(&body["refresh_token"]),
        id: text(&body["user"]["id"]),
    }
}

#[tokio::test]
async fn setup_works_once_and_needs_the_token() {
    let server = Server::empty().await;
    let (_, info) = server.call("GET", "/server", "", Value::Null).await;
    assert_eq!(info["setup_required"], true);

    let input = |token: &str| {
        json!({"setup_token": token, "username": "root",
        "password": PASSWORD, "device_name": "Test"})
    };
    let token = server.setup_token.clone().unwrap();
    server
        .fails("POST", "/setup", "", input("guess"), "link_invalid")
        .await;
    let mut short = input(&token);
    short["password"] = "short".into();
    server
        .fails("POST", "/setup", "", short, "invalid_request")
        .await;

    let (first, second) = tokio::join!(
        server.call("POST", "/setup", "", input(&token)),
        server.call("POST", "/setup", "", input(&token)),
    );
    let mut statuses = [first.0, second.0];
    statuses.sort();
    assert_eq!(
        statuses,
        [200, 409],
        "only one administrator may be created"
    );
    let (_, info) = server.call("GET", "/server", "", Value::Null).await;
    assert_eq!(info["setup_required"], false);
}

#[tokio::test]
async fn login_checks_credentials_and_limits_guesses() {
    let (server, _) = Server::new().await;
    assert_eq!(server.login(" ROOT ", PASSWORD).await.0, 200);

    let (_, wrong) = server.login("root", "wrong password").await;
    let (_, unknown) = server.login("nobody", "wrong password").await;
    assert_eq!(
        wrong, unknown,
        "replies must not reveal which accounts exist"
    );

    for _ in 0..7 {
        assert_eq!(server.login("root", "wrong password").await.0, 403);
    }
    assert_eq!(server.login("root", PASSWORD).await.0, 429);

    // Forged entries before the proxy's own must not help; another person must not suffer.
    let input = json!({"username": "root", "password": PASSWORD, "device_name": "x"});
    for (forwarded, expected) in [("203.0.113.9, 192.0.2.1", 429), ("203.0.113.9", 200)] {
        let (status, _) = server
            .call_from(forwarded, "POST", "/auth/login", "", input.clone())
            .await;
        assert_eq!(status, expected, "{forwarded}");
    }
}

#[tokio::test]
async fn requests_without_a_valid_token_are_refused() {
    let (server, root) = Server::new().await;
    for (method, path) in [
        ("GET", "/me"),
        ("PUT", "/me/password"),
        ("GET", "/me/devices"),
        ("DELETE", "/me/devices/x"),
        ("POST", "/auth/logout"),
        ("GET", "/users"),
        ("PATCH", "/users/x"),
        ("POST", "/users/x/reset-link"),
        ("GET", "/invites"),
        ("POST", "/invites"),
        ("DELETE", "/invites/x"),
    ] {
        for token in ["", "nonsense", &root.refresh] {
            server
                .fails(method, path, token, json!({}), "unauthorized")
                .await;
        }
    }
    sqlx::query("UPDATE sessions SET access_expires_at = unixepoch()")
        .execute(&server.db)
        .await
        .unwrap();
    assert_eq!(server.me(&root.access).await, 401);
    assert_eq!(server.refresh(&root.refresh).await.0, 200);
}

#[tokio::test]
async fn tokens_are_not_stored_in_readable_form() {
    let (server, root) = Server::new().await;
    server.db.close().await;
    for entry in std::fs::read_dir(server._data.path()).unwrap() {
        let bytes = std::fs::read(entry.unwrap().path()).unwrap();
        for secret in [&root.access, &root.refresh, PASSWORD] {
            let found = bytes.windows(secret.len()).any(|w| w == secret.as_bytes());
            assert!(!found, "a secret is readable in the database");
        }
    }
}

#[tokio::test]
async fn refresh_survives_lost_replies_but_not_theft() {
    let (server, root) = Server::new().await;
    let (_, lost) = server.refresh(&root.refresh).await;
    assert_eq!(
        server.me(&root.access).await,
        401,
        "old access token must stop"
    );

    // The reply got lost, so the device repeats its token.
    let (status, body) = server.refresh(&root.refresh).await;
    assert_eq!(status, 200);
    assert_eq!(server.me(&device(&lost).access).await, 401);
    let current = device(&body);
    assert_eq!(server.me(&current.access).await, 200);

    // Now the new tokens are in use, so the old one can only be a copy.
    assert_eq!(server.refresh(&root.refresh).await.0, 401);
    assert_eq!(server.me(&current.access).await, 401);
    assert_eq!(server.refresh(&current.refresh).await.0, 401);
}

#[tokio::test]
async fn devices_can_be_listed_and_signed_out() {
    let (server, root) = Server::new().await;
    let ana = server.join(&root, "ana", "listener").await;
    let phone = device(&server.login("root", PASSWORD).await.1);

    let (_, devices) = server
        .call("GET", "/me/devices", &phone.access, Value::Null)
        .await;
    let devices = devices.as_array().unwrap();
    assert_eq!(devices.len(), 2);
    let other = devices.iter().find(|d| d["current"] == false).unwrap();
    assert_eq!(other["device_name"], "Test");
    let path = format!("/me/devices/{}", other["id"].as_str().unwrap());

    server
        .fails("DELETE", &path, &ana.access, Value::Null, "not_found")
        .await;
    assert_eq!(
        server
            .call("DELETE", &path, &phone.access, Value::Null)
            .await
            .0,
        204
    );
    assert_eq!(server.me(&root.access).await, 401);
    assert_eq!(
        server
            .call("POST", "/auth/logout", &phone.access, Value::Null)
            .await
            .0,
        204
    );
    assert_eq!(server.me(&phone.access).await, 401);
    assert_eq!(server.refresh(&phone.refresh).await.0, 401);
}

#[tokio::test]
async fn changing_the_password_signs_out_other_devices() {
    let (server, root) = Server::new().await;
    let phone = device(&server.login("root", PASSWORD).await.1);
    let change =
        |current: &str| json!({"current_password": current, "new_password": "another long one"});

    server
        .fails(
            "PUT",
            "/me/password",
            &phone.access,
            change("wrong"),
            "invalid_credentials",
        )
        .await;
    let (status, _) = server
        .call("PUT", "/me/password", &phone.access, change(PASSWORD))
        .await;
    assert_eq!(status, 204);
    assert_eq!(server.me(&phone.access).await, 200);
    assert_eq!(server.me(&root.access).await, 401);
    assert_eq!(server.login("root", PASSWORD).await.0, 403);
    assert_eq!(server.login("root", "another long one").await.0, 200);
}

#[tokio::test]
async fn invites_work_once() {
    let (server, root) = Server::new().await;
    let invite = json!({"role": "contributor", "note": "Ana", "expires_in_days": 7});
    let (_, link) = server
        .call("POST", "/invites", &root.access, invite.clone())
        .await;
    let token = json!({"token": link["token"]});
    let (_, info) = server
        .call("POST", "/links/inspect", "", token.clone())
        .await;
    assert_eq!(info, json!({"kind": "invite", "role": "contributor"}));

    // A failed attempt must not use the link up.
    assert_eq!(
        server.accept(&link, "ROOT").await.1["error"]["code"],
        "username_taken"
    );
    assert_eq!(server.accept(&link, "no spaces").await.0, 422);
    let (first, second) = tokio::join!(server.accept(&link, "ana"), server.accept(&link, "ben"));
    let mut statuses = [first.0, second.0];
    statuses.sort();
    assert_eq!(statuses, [200, 404], "one link must create one account");
    server
        .fails("POST", "/links/inspect", "", token, "link_invalid")
        .await;

    // Cancelled and expired links fail too, and lists never contain tokens.
    let (_, cancelled) = server
        .call("POST", "/invites", &root.access, invite.clone())
        .await;
    let (_, list) = server
        .call("GET", "/invites", &root.access, Value::Null)
        .await;
    assert_eq!(
        (list[0]["note"].as_str(), list[0]["created_by"].as_str()),
        (Some("Ana"), Some("root"))
    );
    assert!(list[0].get("token").is_none());
    let path = format!("/invites/{}", cancelled["id"].as_str().unwrap());
    assert_eq!(
        server
            .call("DELETE", &path, &root.access, Value::Null)
            .await
            .0,
        204
    );
    assert_eq!(server.accept(&cancelled, "cat").await.0, 404);
    let (_, expired) = server.call("POST", "/invites", &root.access, invite).await;
    sqlx::query("UPDATE links SET expires_at = unixepoch()")
        .execute(&server.db)
        .await
        .unwrap();
    assert_eq!(server.accept(&expired, "cat").await.0, 404);
}

#[tokio::test]
async fn reset_links_replace_the_password_and_sessions() {
    let (server, root) = Server::new().await;
    let ana = server.join(&root, "ana", "listener").await;
    let path = format!("/users/{}/reset-link", ana.id);
    let (_, old) = server.call("POST", &path, &root.access, Value::Null).await;
    let (_, link) = server.call("POST", &path, &root.access, Value::Null).await;
    assert_eq!(server.accept(&old, "").await.0, 404);

    let input =
        json!({"token": link["token"], "password": "a whole new password", "device_name": "x"});
    let (status, body) = server.call("POST", "/links/accept", "", input).await;
    assert_eq!((status, &body["user"]["username"]), (200, &json!("ana")));
    assert_eq!(server.me(&ana.access).await, 401);
    assert_eq!(server.login("ana", PASSWORD).await.0, 403);
}

#[tokio::test]
async fn only_managers_can_manage() {
    let (server, root) = Server::new().await;
    let ana = server.join(&root, "ana", "listener").await;
    let ben = server.join(&root, "ben", "contributor").await;
    for person in [&ana, &ben] {
        server
            .fails("GET", "/users", &person.access, Value::Null, "forbidden")
            .await;
        server
            .fails("GET", "/invites", &person.access, Value::Null, "forbidden")
            .await;
        let invite = json!({"role": "listener", "expires_in_days": 1});
        server
            .fails("POST", "/invites", &person.access, invite, "forbidden")
            .await;
        assert_eq!(
            server
                .update(person, &root, json!({"disabled": true}))
                .await
                .0,
            403
        );
        let path = format!("/users/{}/reset-link", root.id);
        server
            .fails("POST", &path, &person.access, Value::Null, "forbidden")
            .await;
    }
}

#[tokio::test]
async fn managers_cannot_exceed_their_own_permissions() {
    let (server, root) = Server::new().await;
    let manager = server.join(&root, "manager", "listener").await;
    let ben = server.join(&root, "ben", "contributor").await;
    let cat = server.join(&root, "cat", "listener").await;
    let (status, body) = server
        .update(
            &root,
            &manager,
            json!({"overrides": {"manage_users": true}}),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        body["permissions"],
        json!(["download_offline", "create_party", "manage_users"])
    );

    // Allowed: people with no more than the manager's own permissions.
    let limit = json!({"overrides": {"create_party": false}});
    assert_eq!(server.update(&manager, &cat, limit).await.0, 200);
    server.join(&manager, "dan", "listener").await;

    // Refused: raising anyone above that, touching people above it, or themselves.
    for (target, change) in [
        (&cat, json!({"role": "admin"})),
        (&cat, json!({"role": "contributor"})),
        (&cat, json!({"overrides": {"edit_any": true}})),
        (&ben, json!({"disabled": true})),
        (&root, json!({"role": "listener"})),
        (
            &manager,
            json!({"overrides": {"manage_users": true, "upload": true}}),
        ),
    ] {
        let (status, _) = server.update(&manager, target, change.clone()).await;
        assert!(status == 403 || status == 422, "{change}");
    }
    for role in ["admin", "contributor"] {
        let invite = json!({"role": role, "expires_in_days": 1});
        server
            .fails("POST", "/invites", &manager.access, invite, "forbidden")
            .await;
    }
    for target in [&root, &ben] {
        let path = format!("/users/{}/reset-link", target.id);
        server
            .fails("POST", &path, &manager.access, Value::Null, "forbidden")
            .await;
    }

    // Losing the permission also ends invites that were already sent.
    let invite = json!({"role": "listener", "expires_in_days": 1});
    let (_, link) = server
        .call("POST", "/invites", &manager.access, invite)
        .await;
    server
        .update(&root, &manager, json!({"overrides": {}}))
        .await;
    assert_eq!(server.accept(&link, "eve").await.0, 404);
}

#[tokio::test]
async fn disabled_people_are_locked_out() {
    let (server, root) = Server::new().await;
    let ana = server.join(&root, "ana", "listener").await;
    let path = format!("/users/{}/reset-link", ana.id);
    let (_, link) = server.call("POST", &path, &root.access, Value::Null).await;
    let (status, body) = server.update(&root, &ana, json!({"disabled": true})).await;
    assert_eq!((status, &body["disabled"]), (200, &json!(true)));

    assert_eq!(server.me(&ana.access).await, 401);
    assert_eq!(server.refresh(&ana.refresh).await.0, 401);
    assert_eq!(server.login("ana", PASSWORD).await.0, 403);
    assert_eq!(server.accept(&link, "").await.0, 404);

    server.update(&root, &ana, json!({"disabled": false})).await;
    assert_eq!(server.login("ana", PASSWORD).await.0, 200);
}

#[tokio::test]
async fn one_administrator_always_remains() {
    let (server, root) = Server::new().await;
    let second = server.join(&root, "second", "admin").await;
    let demote = json!({"role": "listener"});
    let (a, b) = tokio::join!(
        server.update(&root, &second, demote.clone()),
        server.update(&second, &root, demote.clone()),
    );
    assert!(a.0 == 200 || b.0 == 200);
    let admins: i64 = sqlx::query_scalar("SELECT count(*) FROM users WHERE role = 'admin'")
        .fetch_one(&server.db)
        .await
        .unwrap();
    assert_eq!(admins, 1);
}
