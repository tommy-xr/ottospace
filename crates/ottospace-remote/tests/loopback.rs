//! The transport over loopback, a made-up shell answering: every route, the change feed, the
//! WebSocket's pushes and messages.

use std::net::SocketAddr;
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use ottospace_remote::client::Client;
use ottospace_remote::server::{Ask, Config, Reply, Server};
use serde_json::{Value, json};

/// What the made-up shell holds: a tasks list's version and a terminal's, and what it was sent.
#[derive(Default)]
struct Shell {
    tasks: u64,
    screen: u64,
    sent: Vec<Ask>,
}

fn answer(shell: &mut Shell, ask: Ask) -> Reply {
    shell.sent.push(ask.clone());
    match ask {
        Ask::Observe => Reply::Digest(vec![("tasks".into(), shell.tasks), ("terminal/5".into(), shell.screen)]),
        Ask::Machine => Reply::Json(200, json!({ "grants": { "read": true, "answer": true, "control": true } })),
        Ask::Tasks => Reply::Json(200, json!({ "tasks": [{ "id": 1, "version": shell.tasks }] })),
        Ask::Cards => Reply::Json(200, json!({ "cards": [] })),
        Ask::Conversation(1) => Reply::Json(200, json!({ "task": 1, "entries": [] })),
        Ask::Workspace(1) => Reply::Json(200, json!({ "task": 1, "panes": [] })),
        Ask::Terminal(5) => Reply::Json(200, json!({ "pane": 5, "cols": 80, "rows": 24, "version": shell.screen })),
        Ask::Answer { ticket: 7, .. } => Reply::Json(200, json!({ "answered": true })),
        Ask::Answer { .. } => Reply::Json(409, json!({ "error": "stale" })),
        Ask::Input { pane: 5, .. } => Reply::Json(200, json!({ "typed": true })),
        _ => Reply::Json(404, json!({ "error": "Not Found" })),
    }
}

fn start() -> (Server, Client, Arc<Mutex<Shell>>) {
    let (calls, asked) = channel::<ottospace_remote::server::Call>();
    let shell = Arc::new(Mutex::new(Shell::default()));
    let answering = shell.clone();
    thread::spawn(move || {
        for call in asked {
            let reply = answer(&mut answering.lock().unwrap(), call.ask);
            let _ = call.reply.send(reply);
        }
    });
    let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let config = Config { addrs: vec![addr], token: "s3cret".into(), epoch: "e1".into() };
    let server = Server::start(config, calls, |_| {}).expect("listens");
    let client = Client::new(&format!("http://{}/v1/s3cret", server.addrs()[0])).unwrap();
    (server, client, shell)
}

#[test]
fn every_route_answers_with_the_shells_json_its_count_and_epoch() {
    let (_server, client, shell) = start();
    let (status, machine) = client.get("machine").unwrap();
    assert_eq!((status, machine["protocol"].as_str(), machine["epoch"].as_str()), (200, Some("dev-1"), Some("e1")));
    assert_eq!(machine["grants"]["answer"], true);
    for (path, key) in
        [("tasks", "tasks"), ("cards", "cards"), ("tasks/1/conversation", "entries"), ("tasks/1/workspace", "panes")]
    {
        let (status, body) = client.get(path).unwrap();
        assert_eq!(status, 200, "{path}");
        assert!(body.get(key).is_some() && body["seq"].is_u64(), "{path}: {body}");
    }
    assert_eq!(client.get("terminals/5").unwrap().1["cols"], 80);
    assert_eq!(client.get("tasks/2/conversation").unwrap().0, 404);
    // Writes: the shell gets what was posted.
    let (status, _) = client.post("cards/1/answer", &json!({ "ticket": 7, "answers": [[0], [1, 2]] })).unwrap();
    assert_eq!(status, 200);
    assert_eq!(client.post("cards/1/answer", &json!({ "ticket": 6, "answers": [[0]] })).unwrap().0, 409);
    assert_eq!(client.post("cards/1/answer", &json!({ "answers": "no" })).unwrap().0, 400);
    assert_eq!(client.post("terminals/5/input", &json!({ "text": "ls\r" })).unwrap().0, 200);
    let sent = shell.lock().unwrap().sent.clone();
    assert!(sent.contains(&Ask::Answer { task: 1, ticket: 7, answers: vec![vec![0], vec![1, 2]] }));
    assert!(sent.contains(&Ask::Input { pane: 5, text: "ls\r".into() }));
    // Another token is no path at all; another method is not allowed.
    let stranger = Client::new(&format!("http://{}/v1/guess", _server.addrs()[0])).unwrap();
    assert_eq!(stranger.get("tasks").unwrap().0, 404);
    assert_eq!(client.post("tasks", &json!({})).unwrap().0, 405);
    assert_eq!(client.get("events").unwrap().0, 426);
}

#[test]
fn changes_waits_for_a_change_and_names_its_topics() {
    let (_server, client, shell) = start();
    let (_, first) = client.get("changes?since=0").unwrap();
    let seq = first["seq"].as_u64().unwrap();
    assert_eq!(first["changed"], json!(["tasks", "terminal/5"]));
    // Nothing since: the wait runs out.
    let started = Instant::now();
    let (_, none) = client.get(&format!("changes?since={seq}&wait=300")).unwrap();
    assert!(started.elapsed() >= Duration::from_millis(300));
    assert_eq!((none["changed"].clone(), none["resync"].clone()), (json!([]), json!(false)));
    // A change while it waits ends the wait.
    let changer = shell.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        changer.lock().unwrap().tasks += 1;
    });
    let started = Instant::now();
    let (_, moved) = client.get(&format!("changes?since={seq}&wait=5000")).unwrap();
    assert!(started.elapsed() < Duration::from_secs(4));
    assert_eq!((moved["changed"].clone(), moved["seq"].as_u64()), (json!(["tasks"]), Some(seq + 1)));
    // Another run's epoch, or a count past this one's: read everything again.
    assert_eq!(client.get(&format!("changes?since={seq}&epoch=e0")).unwrap().1["resync"], true);
    assert_eq!(client.get("changes?since=999").unwrap().1["resync"], true);
}

#[test]
fn the_socket_pushes_changes_with_a_terminals_screen_and_takes_input() {
    let (_server, client, shell) = start();
    let mut events = client.events().unwrap();
    events.set_timeout(Some(Duration::from_secs(5))).unwrap();
    let hello = events.receive().unwrap();
    assert_eq!((hello["type"].as_str(), hello["epoch"].as_str()), (Some("hello"), Some("e1")));
    let seq = hello["seq"].as_u64().unwrap();
    shell.lock().unwrap().screen += 1;
    let changes = events.receive().unwrap();
    assert_eq!((changes["type"].as_str(), changes["changed"].clone()), (Some("changes"), json!(["terminal/5"])));
    assert_eq!(changes["seq"].as_u64(), Some(seq + 1));
    let screen = events.receive().unwrap();
    assert_eq!((screen["type"].as_str(), screen["pane"].as_u64()), (Some("terminal"), Some(5)));
    assert_eq!(screen["screen"]["version"], 1);
    // A device's messages, answered by id.
    events.send(&json!({ "op": "input", "id": 1, "pane": 5, "text": "q" })).unwrap();
    let reply = next_of(&mut events, "reply");
    assert_eq!((reply["id"].as_u64(), reply["status"].as_u64()), (Some(1), Some(200)));
    events.send(&json!({ "op": "answer", "id": "a", "task": 1, "ticket": 6, "answers": [[0]] })).unwrap();
    assert_eq!(next_of(&mut events, "reply")["status"], 409);
    events.send(&json!({ "op": "shell", "id": 3 })).unwrap();
    assert_eq!(next_of(&mut events, "reply")["status"], 400);
    assert!(shell.lock().unwrap().sent.contains(&Ask::Input { pane: 5, text: "q".into() }));
}

#[test]
fn a_stopped_server_closes_its_port() {
    let (server, client, _) = start();
    let addr = server.addrs()[0];
    assert_eq!(client.get("tasks").unwrap().0, 200);
    drop(server);
    assert!(std::net::TcpStream::connect(addr).is_err(), "closed once dropped");
    // Its port is free at once: a restart (a setting changed) binds it again.
    let config = Config { addrs: vec![addr], token: "s3cret".into(), epoch: "e2".into() };
    assert!(Server::start(config, channel().0, |_| {}).is_ok());
}

fn next_of(events: &mut ottospace_remote::client::Events, kind: &str) -> Value {
    loop {
        let message = events.receive().unwrap();
        if message["type"] == kind {
            return message;
        }
    }
}
