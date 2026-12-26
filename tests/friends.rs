mod common;

use std::{net::SocketAddr, time::Duration};

use common::{Device, PASSWORD, Server};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

struct Socket(WebSocketStream<MaybeTlsStream<TcpStream>>);

impl Socket {
    async fn open(address: SocketAddr, party: &str, token: &str) -> Self {
        let url = format!("ws://{address}/api/v1/parties/{party}/socket");
        let mut socket = Self(connect_async(url).await.unwrap().0);
        socket.send(json!({"type": "hello", "token": token})).await;
        socket
    }

    async fn send(&mut self, message: Value) {
        let message = Message::text(message.to_string());
        self.0.send(message).await.unwrap();
    }

    /// Skips messages until one fits.
    async fn until(&mut self, fits: impl Fn(&Value) -> bool) -> Value {
        loop {
            let next = tokio::time::timeout(Duration::from_secs(5), self.0.next());
            if let Message::Text(text) = next.await.expect("a message arrives").unwrap().unwrap() {
                let message = serde_json::from_str(&text).unwrap();
                if fits(&message) {
                    return message;
                }
            }
        }
    }
}

async fn report(server: &Server, device: &Device, what: Value) {
    let (status, reply) = server
        .call("PUT", "/me/listening", &device.access, what)
        .await;
    assert_eq!(status, 204, "{reply}");
}

async fn share(server: &Server, device: &Device, sharing: bool) {
    let body = json!({"sharing": sharing});
    let (status, _) = server
        .call("PUT", "/me/sharing", &device.access, body)
        .await;
    assert_eq!(status, 204);
}

/// What `viewer` sees of the only other person.
async fn seen(server: &Server, viewer: &Device) -> Value {
    let list = server.get(viewer, "/friends").await;
    assert_eq!(list["friends"].as_array().unwrap().len(), 1);
    list["friends"][0]["listening"].clone()
}

#[tokio::test]
async fn friends_see_what_someone_plays_unless_they_turn_it_off() {
    let (server, root) = Server::new().await;
    let ana = server.join(&root, "ana", "listener").await;
    let (_, songs) = server.album(&root).await;
    assert_eq!(seen(&server, &ana).await, Value::Null);
    let playing = |song: &str| json!({"recording_id": song, "position_ms": 100, "playing": true});

    report(&server, &root, playing(&songs[0])).await;
    let listening = seen(&server, &ana).await;
    assert_eq!(listening["song"]["recording_id"], songs[0]);
    assert_eq!(
        (&listening["playing"], &listening["party"]),
        (&json!(true), &Value::Null)
    );

    // The device that started last counts, and one that only goes on does not take over.
    let (_, phone) = server.login("root", PASSWORD).await;
    let phone = common::device(&phone);
    report(&server, &phone, playing(&songs[1])).await;
    report(&server, &root, playing(&songs[0])).await;
    assert_eq!(seen(&server, &ana).await["song"]["recording_id"], songs[1]);
    // Signing out stops it.
    server
        .call("POST", "/auth/logout", &phone.access, Value::Null)
        .await;
    assert_eq!(seen(&server, &ana).await["song"]["recording_id"], songs[0]);

    share(&server, &root, false).await;
    assert_eq!(server.get(&root, "/friends").await["sharing"], false);
    assert_eq!(seen(&server, &ana).await, Value::Null);
    report(&server, &root, playing(&songs[0])).await;
    assert_eq!(seen(&server, &ana).await, Value::Null);
    let along = format!("/friends/{}/along", root.id);
    server
        .fails("POST", &along, &ana.access, Value::Null, "not_found")
        .await;

    share(&server, &root, true).await;
    report(&server, &root, playing(&songs[0])).await;
    assert_ne!(seen(&server, &ana).await, Value::Null);
    for stopped in [json!({"recording_id": null}), playing("gone")] {
        report(&server, &root, playing(&songs[0])).await;
        report(&server, &root, stopped).await;
        assert_eq!(seen(&server, &ana).await, Value::Null);
    }
}

#[tokio::test]
async fn people_listen_along_until_it_stops() {
    let (server, root) = Server::new().await;
    let ana = server.join(&root, "ana", "listener").await;
    let (_, songs) = server.album(&root).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = server.router.clone();
    tokio::spawn(async move { axum::serve(listener, router).await });

    let along = format!("/friends/{}/along", root.id);
    let now =
        json!({"recording_id": songs[0], "next_id": songs[1], "position_ms": 200, "playing": true});
    report(&server, &root, now).await;
    // Nobody follows themselves, or makes such a party by hand.
    server
        .fails("POST", &along, &root.access, Value::Null, "not_found")
        .await;
    let (status, _) = server
        .call("POST", "/parties", &root.access, json!({"kind": "along"}))
        .await;
    assert_eq!(status, 422);

    let (status, party) = server.call("POST", &along, &ana.access, Value::Null).await;
    assert_eq!(status, 200, "{party}");
    let (_, again) = server.call("POST", &along, &ana.access, Value::Null).await;
    assert_eq!(party, again);
    let mut guest = Socket::open(address, party["id"].as_str().unwrap(), &ana.access).await;
    let queue = guest.until(|message| message["type"] == "queue").await;
    assert_eq!(queue["entries"].as_array().unwrap().len(), 2);
    let state = guest.until(|message| message["type"] == "state").await;
    assert_eq!(state["kind"], "along");
    assert_eq!(state["host"]["username"], "root");
    assert_eq!(state["entry"], queue["entries"][0]["id"]);
    assert_eq!(
        (&state["playing"], &state["waiting"]),
        (&json!(true), &json!(false))
    );
    for command in [
        json!({"type": "pause"}),
        json!({"type": "end"}),
        json!({"type": "enqueue", "recording_ids": [songs[2]], "next": false}),
    ] {
        guest.send(command).await;
        guest.until(|message| message["type"] == "refused").await;
    }

    // Root sees who is there, and Ana shows as listening along. It is no party to join from the list.
    let list = server.get(&root, "/friends").await;
    assert_eq!(list["followers"][0]["username"], "ana");
    let listening = &list["friends"][0]["listening"];
    assert_eq!(listening["party"]["kind"], "along");
    assert_eq!(listening["party"]["host"]["username"], "root");
    assert_eq!(server.get(&ana, "/parties").await, json!([]));

    report(
        &server,
        &root,
        json!({"recording_id": songs[1], "playing": true}),
    )
    .await;
    let next = guest
        .until(|message| message["type"] == "state" && message["entry"] != state["entry"])
        .await;
    assert_eq!(next["entry"], queue["entries"][1]["id"]);
    report(
        &server,
        &root,
        json!({"recording_id": songs[1], "position_ms": 300, "playing": false}),
    )
    .await;
    let paused = guest
        .until(|message| message["type"] == "state" && message["playing"] == false)
        .await;
    assert_eq!(paused["position_ms"], 300);

    share(&server, &root, false).await;
    guest.until(|message| message["type"] == "ended").await;
}
