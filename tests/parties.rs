mod common;

use std::{net::SocketAddr, time::Duration};

use common::{Device, Server};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

struct Socket(WebSocketStream<MaybeTlsStream<TcpStream>>);

impl Socket {
    async fn open(address: SocketAddr, party: &str, token: &str) -> Self {
        let mut socket = Self::connect(address, party).await;
        socket.send(json!({"type": "hello", "token": token})).await;
        socket
    }

    async fn connect(address: SocketAddr, party: &str) -> Self {
        let url = format!("ws://{address}/api/v1/parties/{party}/socket");
        Self(connect_async(url).await.unwrap().0)
    }

    async fn send(&mut self, message: Value) {
        let message = Message::text(message.to_string());
        self.0.send(message).await.unwrap();
    }

    async fn next(&mut self) -> Value {
        loop {
            let next = tokio::time::timeout(Duration::from_secs(5), self.0.next());
            match next.await.expect("a message arrives").unwrap().unwrap() {
                Message::Text(text) => return serde_json::from_str(&text).unwrap(),
                Message::Ping(_) => {}
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    /// Skips messages until one fits.
    async fn until(&mut self, fits: impl Fn(&Value) -> bool) -> Value {
        loop {
            let message = self.next().await;
            if fits(&message) {
                return message;
            }
        }
    }

    async fn state(&mut self, fits: impl Fn(&Value) -> bool) -> Value {
        self.until(|message| message["type"] == "state" && fits(message))
            .await
    }

    async fn refused(&mut self, command: Value) {
        self.send(command).await;
        self.until(|message| message["type"] == "refused").await;
    }
}

async fn listen(server: &Server) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = server.router.clone();
    tokio::spawn(async move { axum::serve(listener, router).await });
    address
}

async fn create(server: &Server, device: &Device) -> String {
    create_with(server, device, Value::Null).await
}

async fn create_with(server: &Server, device: &Device, options: Value) -> String {
    let (status, party) = server
        .call("POST", "/parties", &device.access, options)
        .await;
    assert_eq!(status, 200, "{party}");
    party["id"].as_str().unwrap().into()
}

#[tokio::test]
async fn people_listen_together() {
    let (server, root) = Server::new().await;
    let ana = server.join(&root, "ana", "listener").await;
    let (_, songs) = server.album(&root).await;
    let address = listen(&server).await;
    let party = create(&server, &root).await;
    assert_eq!(server.get(&ana, "/parties").await, json!([]));

    let mut host = Socket::open(address, &party, &root.access).await;
    assert_eq!(host.next().await, json!({"type": "queue", "entries": []}));
    let alone = host.next().await;
    assert_eq!(alone["members"].as_array().unwrap().len(), 1);
    assert_eq!(alone["entry"], Value::Null);

    // An unknown song before the chosen one does not change which one starts.
    let ids = json!(["gone", songs[0], songs[1], songs[2]]);
    host.send(json!({"type": "play", "recording_ids": ids, "index": 2, "position_ms": 500}))
        .await;
    let queue = host.until(|message| message["type"] == "queue").await;
    assert_eq!(queue["entries"].as_array().unwrap().len(), 3);
    assert_eq!(queue["entries"][1]["song"]["recording_id"], songs[1]);
    let waiting = host.state(|state| state["playing"] == true).await;
    assert_eq!(waiting["entry"], queue["entries"][1]["id"]);
    assert_eq!(
        (&waiting["waiting"], &waiting["position_ms"]),
        (&json!(true), &json!(500))
    );

    let mut guest = Socket::open(address, &party, &ana.access).await;
    assert_eq!(guest.next().await, queue);
    let state = guest.next().await;
    assert_eq!(state["turn"], waiting["turn"]);
    let ready = json!({"type": "ready", "turn": state["turn"]});
    guest.send(ready.clone()).await;
    host.send(ready).await;
    let started = guest.state(|state| state["waiting"] == false).await;
    host.state(|state| *state == started).await;

    guest.send(json!({"type": "ping", "sent": 1.5})).await;
    let pong = guest.until(|message| message["type"] == "pong").await;
    assert_eq!(pong["sent"], 1.5);
    assert!(pong["time_ms"].as_i64().unwrap() <= started["since_ms"].as_i64().unwrap());

    let list = server.get(&ana, "/parties").await;
    assert_eq!(list[0]["listeners"], 2);
    assert_eq!(list[0]["host"]["username"], "root");
    assert_eq!(list[0]["song"]["recording_id"], songs[1]);

    // The next song follows by itself.
    let next = guest.state(|state| state["turn"] != started["turn"]).await;
    assert_eq!(next["entry"], queue["entries"][2]["id"]);
    assert_eq!(next["waiting"], false);

    // Only the host decides, until they share control.
    guest.refused(json!({"type": "pause"})).await;
    guest
        .refused(json!({"type": "enqueue", "recording_ids": [songs[0]], "next": true}))
        .await;
    guest
        .refused(json!({"type": "allow_everyone", "allowed": true}))
        .await;
    guest.refused(json!({"type": "dance"})).await;
    host.send(json!({"type": "allow", "user_id": ana.id, "allowed": true}))
        .await;
    guest
        .state(|state| state["members"][1]["can_control"] == true)
        .await;
    guest.send(json!({"type": "pause"})).await;
    host.state(|state| state["playing"] == false).await;
    // A change to the queue alone also arrives.
    guest
        .send(json!({"type": "move", "entry": queue["entries"][0]["id"], "to": 2}))
        .await;
    host.until(|message| {
        message["type"] == "queue" && message["entries"][2] == queue["entries"][0]
    })
    .await;

    host.send(json!({"type": "leave"})).await;
    host.until(|message| message["type"] == "ended").await;
    guest
        .state(|state| state["host"]["username"] == "ana")
        .await;
    guest.send(json!({"type": "end"})).await;
    guest.until(|message| message["type"] == "ended").await;
    assert_eq!(server.get(&ana, "/parties").await, json!([]));
    let mut late = Socket::open(address, &party, &root.access).await;
    assert_eq!(late.next().await["type"], "ended");
}

#[tokio::test]
async fn a_party_needs_an_account_and_permission() {
    let (server, root) = Server::new().await;
    let ana = server.join(&root, "ana", "listener").await;
    let address = listen(&server).await;
    let party = create(&server, &root).await;

    let mut stranger = Socket::open(address, &party, "wrong").await;
    assert_eq!(stranger.next().await["type"], "unauthorized");
    server
        .fails("GET", "/parties", "", Value::Null, "unauthorized")
        .await;
    let path = format!("/parties/{party}/socket");
    server
        .fails("GET", &path, "", Value::Null, "invalid_request")
        .await;

    let change = json!({"overrides": {"create_party": false}});
    let (status, body) = server.update(&root, &ana, change).await;
    assert_eq!(status, 200, "{body}");
    server
        .fails("POST", "/parties", &ana.access, Value::Null, "forbidden")
        .await;
    // Joining stays possible.
    let mut guest = Socket::open(address, &party, &ana.access).await;
    assert_eq!(guest.next().await["type"], "queue");

    // A queue has a limit.
    let mut host = Socket::open(address, &party, &root.access).await;
    host.refused(json!({"type": "play", "recording_ids": vec!["x"; 1001]}))
        .await;
}

#[tokio::test]
async fn a_short_interruption_changes_nothing() {
    let (server, root) = Server::new().await;
    let ana = server.join(&root, "ana", "listener").await;
    let address = listen(&server).await;
    let party = create(&server, &root).await;
    let host = Socket::open(address, &party, &root.access).await;
    let mut guest = Socket::open(address, &party, &ana.access).await;
    guest
        .state(|state| state["members"][0]["connected"] == true)
        .await;

    drop(host);
    let state = guest
        .state(|state| state["members"][0]["connected"] == false)
        .await;
    assert_eq!(state["host"]["username"], "root");
    let _host = Socket::open(address, &party, &root.access).await;
    let state = guest
        .state(|state| state["members"][0]["connected"] == true)
        .await;
    assert_eq!(state["members"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn a_private_party_shows_itself_only_to_invited_people() {
    let (server, root) = Server::new().await;
    let ana = server.join(&root, "ana", "listener").await;
    let ben = server.join(&root, "ben", "listener").await;
    let address = listen(&server).await;
    let options = json!({"private": true, "invited": [ana.id, "nobody"]});
    let party = create_with(&server, &root, options).await;
    let mut host = Socket::open(address, &party, &root.access).await;
    let state = host.state(|_| true).await;
    assert_eq!(state["invited"], json!([{"id": ana.id, "username": "ana"}]));
    assert_eq!(server.get(&ben, "/parties").await, json!([]));
    let seen = server.get(&ana, "/parties").await;
    assert_eq!(
        (&seen[0]["invited"], &seen[0]["private"]),
        (&json!(true), &json!(true))
    );
    let mut stranger = Socket::open(address, &party, &ben.access).await;
    assert_eq!(stranger.next().await, json!({"type": "ended"}));

    let mut guest = Socket::open(address, &party, &ana.access).await;
    guest.state(|_| true).await;
    guest
        .refused(json!({"type": "invite", "user_ids": [ben.id]}))
        .await;
    host.send(json!({"type": "invite", "user_ids": [ben.id]}))
        .await;
    host.state(|state| state["invited"].as_array().unwrap().len() == 2)
        .await;
    let mut late = Socket::open(address, &party, &ben.access).await;
    late.state(|_| true).await;
    host.send(json!({"type": "uninvite", "user_id": ben.id}))
        .await;
    late.until(|message| message["type"] == "ended").await;
    host.send(json!({"type": "set_private", "private": false}))
        .await;
    host.state(|state| state["private"] == false).await;
    let seen = server.get(&ben, "/parties").await;
    assert_eq!(seen[0]["invited"], false);
}

#[tokio::test]
async fn a_screen_is_steered_by_its_owner_and_guests() {
    let (server, root) = Server::new().await;
    let ana = server.join(&root, "ana", "listener").await;
    let ben = server.join(&root, "ben", "listener").await;
    let (_, songs) = server.album(&root).await;
    let address = listen(&server).await;
    let bad = json!({"kind": "screen", "name": " "});
    server
        .fails("POST", "/parties", &ana.access, bad, "invalid_request")
        .await;
    let options = json!({"kind": "screen", "name": "TV", "invited": [ben.id]});
    let screen = create_with(&server, &ana, options).await;
    assert_eq!(
        server.get(&ana, "/parties").await,
        json!([]),
        "nothing plays yet"
    );

    let mut tv = Socket::connect(address, &screen).await;
    tv.send(json!({"type": "hello", "token": ana.access, "speaker": true}))
        .await;
    let state = tv.state(|_| true).await;
    assert_eq!(
        (&state["kind"], &state["speaker"]),
        (&json!("screen"), &json!(true))
    );
    assert_eq!(server.get(&ben, "/parties").await[0]["name"], "TV");
    assert_eq!(server.get(&root, "/parties").await, json!([]));

    // A guest adds songs. The first one starts as soon as the screen has it.
    let mut guest = Socket::open(address, &screen, &ben.access).await;
    let add = |song: &String, next: bool| json!({"type": "enqueue", "recording_ids": [song], "next": next});
    guest.send(add(&songs[0], false)).await;
    let state = tv.state(|state| state["waiting"] == true).await;
    tv.send(json!({"type": "ready", "turn": state["turn"]}))
        .await;
    guest
        .state(|state| state["playing"] == true && state["waiting"] == false)
        .await;
    guest.refused(add(&songs[1], true)).await;
    guest.refused(json!({"type": "volume", "level": 0.1})).await;

    let mut phone = Socket::open(address, &screen, &ana.access).await;
    phone.send(json!({"type": "volume", "level": 0.4})).await;
    tv.state(|state| state["volume"] == 0.4).await;
    phone.send(json!({"type": "leave"})).await;
    phone.until(|message| message["type"] == "ended").await;
    assert_eq!(server.get(&ben, "/parties").await[0]["kind"], "screen");
    tv.send(json!({"type": "end"})).await;
    guest.until(|message| message["type"] == "ended").await;
}
