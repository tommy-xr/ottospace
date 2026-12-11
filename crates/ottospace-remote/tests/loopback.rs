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
    /// Its device may only read.
    read_only: bool,
}

fn answer(shell: &mut Shell, ask: Ask) -> Reply {
    shell.sent.push(ask.clone());
    match ask {
        Ask::Observe => Reply::Digest(vec![("tasks".into(), shell.tasks), ("terminal/5".into(), shell.screen)]),
        Ask::Machine => {
            let can = !shell.read_only;
            Reply::Json(200, json!({ "grants": { "read": true, "answer": can, "start": can, "control": true } }))
        }
        Ask::Tasks => Reply::Json(
            200,
            json!({ "tasks": [{ "id": 1, "title": "Rebase", "version": shell.tasks, "card": 7, "queued": 2 },
                              { "id": 3, "title": "Docs", "queued": 0 }],
                    "repos": ["app"] }),
        ),
        Ask::Cards => Reply::Json(
            200,
            json!({ "cards": [{ "task": 1, "ticket": 7, "questions": [{ "question": "Ours or main's?",
                "options": [{ "label": "Main's" }, { "label": "Ours" }] }] }] }),
        ),
        Ask::Conversation(1) => {
            Reply::Json(200, json!({ "task": 1, "entries": [{ "kind": "assistant", "text": "Two conflicts." }] }))
        }
        Ask::Workspace(1) => Reply::Json(200, json!({ "task": 1, "panes": [] })),
        Ask::Terminal(5) => Reply::Json(200, json!({ "pane": 5, "cols": 80, "rows": 24, "version": shell.screen })),
        Ask::Answer { ticket: 7, .. } => Reply::Json(200, json!({ "answered": true })),
        Ask::Answer { .. } => Reply::Json(409, json!({ "error": "stale" })),
        Ask::Input { pane: 5, .. } => Reply::Json(200, json!({ "typed": true })),
        Ask::Message { task: 1, .. } => Reply::Json(200, json!({ "sent": true })),
        Ask::Message { .. } => Reply::Json(404, json!({ "error": "not found" })),
        Ask::QueueSend { task: 1 } => Reply::Json(200, json!({ "sent": true, "count": 2, "stopped": false })),
        Ask::QueueSend { task: 3 } => Reply::Json(409, json!({ "error": "its queue is empty: nothing to send" })),
        Ask::NewTask { .. } => Reply::Json(200, json!({ "task": 2 })),
        _ => Reply::Json(404, json!({ "error": "Not Found" })),
    }
}

fn start() -> (Server, Client, Arc<Mutex<Shell>>) {
    let (server, client, shell, _) = start_said();
    (server, client, shell)
}

/// Started, with what the secretary was last given.
fn start_said() -> (Server, Client, Arc<Mutex<Shell>>, Arc<Mutex<String>>) {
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
    let given = Arc::new(Mutex::new(String::new()));
    let config = Config {
        addrs: vec![addr],
        token: "s3cret".into(),
        epoch: "e1".into(),
        transcribe: transcriber(),
        secretary: secretary(given.clone()),
    };
    let server = Server::start(config, calls, |_| {}).expect("listens");
    let client = Client::new(&format!("http://{}/v1/s3cret", server.addrs()[0])).unwrap();
    (server, client, shell, given)
}

/// A made-up model: what it answers by the clip's length (the made-up recogniser's words), its
/// input kept in `given`.
fn secretary(given: Arc<Mutex<String>>) -> ottospace_remote::say::Secretary {
    Arc::new(move |input: &str| {
        *given.lock().unwrap() = input.to_string();
        let samples = input.split("heard ").nth(1).and_then(|rest| rest.split(' ').next()).unwrap_or_default();
        match samples {
            "1600" => Ok(r#"{"action":"message","task":1,"text":"Keep ours"}"#.into()),
            "1700" => Ok(r#"{"action":"new","text":"fix it","repo":"app"}"#.into()),
            "1800" => Ok(r#"{"action":"answer","task":1,"choice":1}"#.into()),
            "1900" => Ok(r#"{"action":"open","task":1}"#.into()),
            "2000" => Ok(r#"{"action":"reply","task":1,"text":"It has two conflicts."}"#.into()),
            "2200" => Ok(r#"{"action":"message","task":42,"text":"made up"}"#.into()),
            "2300" => Ok(r#"{"action":"send","task":1}"#.into()),
            "2400" => Ok(r#"{"action":"send","task":3}"#.into()),
            _ => Err("the model is down".into()),
        }
    })
}

/// A made-up recogniser: a clip of silence is no words, one sample of 1 fails, anything else says
/// how many samples it heard.
fn transcriber() -> ottospace_remote::server::Transcribe {
    Arc::new(|samples: &[i16]| match samples {
        [1] => Err("the speech model is not installed".into()),
        _ if samples.iter().all(|s| *s == 0) => Ok("  ".into()),
        _ => Ok(format!("heard {} samples", samples.len())),
    })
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
    assert_eq!(client.post("tasks", &json!({})).unwrap().0, 400);
    assert_eq!(client.get("tasks/1/message").unwrap().0, 405);
    assert_eq!(client.get("events").unwrap().0, 426);
}

#[test]
fn a_message_and_a_new_task_reach_the_shell() {
    let (_server, client, shell) = start();
    assert_eq!(
        client.post("tasks/1/message", &json!({ "text": "go on" })).unwrap(),
        (200, json!({ "sent": true, "seq": 0, "epoch": "e1" }))
    );
    assert_eq!(client.post("tasks/9/message", &json!({ "text": "go on" })).unwrap().0, 404);
    assert_eq!(client.post("tasks/1/message", &json!({ "words": "go on" })).unwrap().0, 400);
    assert_eq!(client.post("tasks", &json!({ "text": "fix it", "repo": "app" })).unwrap().1["task"], 2);
    assert_eq!(client.post("tasks", &json!({ "text": "fix it", "repo": 3 })).unwrap().0, 400);
    let sent = shell.lock().unwrap().sent.clone();
    assert!(sent.contains(&Ask::Message { task: 1, text: "go on".into() }));
    assert!(sent.contains(&Ask::NewTask { text: "fix it".into(), repo: Some("app".into()) }));
}

#[test]
fn a_queues_send_now_reaches_the_shell_on_its_path_and_the_socket() {
    let (_server, client, shell) = start();
    // No body: the path names it all.
    assert_eq!(
        client.post("tasks/1/queue/send", &json!({})).unwrap(),
        (200, json!({ "sent": true, "count": 2, "stopped": false, "seq": 0, "epoch": "e1" }))
    );
    assert_eq!(client.post_bytes("tasks/1/queue/send", "application/json", b"").unwrap().0, 200);
    let (status, body) = client.post("tasks/3/queue/send", &json!({})).unwrap();
    assert_eq!((status, body["error"].as_str()), (409, Some("its queue is empty: nothing to send")));
    assert_eq!(client.post("tasks/9/queue/send", &json!({})).unwrap().0, 404);
    assert_eq!(client.get("tasks/1/queue/send").unwrap().0, 405);
    let mut events = client.events().unwrap();
    next_of(&mut events, "hello");
    events.send(&json!({ "op": "send", "id": 6, "task": 1 })).unwrap();
    let reply = next_of(&mut events, "reply");
    assert_eq!((&reply["id"], &reply["status"], &reply["body"]["count"]), (&json!(6), &json!(200), &json!(2)));
    let sends = asks(&shell).into_iter().filter(|ask| matches!(ask, Ask::QueueSend { .. })).collect::<Vec<_>>();
    assert_eq!(
        sends,
        [
            Ask::QueueSend { task: 1 },
            Ask::QueueSend { task: 1 },
            Ask::QueueSend { task: 3 },
            Ask::QueueSend { task: 9 },
            Ask::QueueSend { task: 1 }
        ]
    );
}

#[test]
fn a_spoken_clip_is_heard_on_the_mac_then_sent_or_filed() {
    use ottospace_remote::wav;
    let (_server, client, shell) = start();
    let clip = wav::file(&[5; 1600]);
    let voice = |path: &str, kind: &str, bytes: &[u8]| client.post_bytes(path, kind, bytes).unwrap();
    // To a task: its words go as a message.
    let (status, body) = voice("voice?task=1", "audio/wav", &clip);
    assert_eq!(
        (status, &body["text"], &body["task"], &body["created"]),
        (200, &json!("heard 1600 samples"), &json!(1), &json!(false))
    );
    // Without one: a new task of them.
    let (_, body) = voice("voice", "audio/x-wav; codecs=1", &clip);
    assert_eq!((&body["task"], &body["created"]), (&json!(2), &json!(true)));
    let sent = shell.lock().unwrap().sent.clone();
    assert!(sent.contains(&Ask::Message { task: 1, text: "heard 1600 samples".into() }));
    assert!(sent.contains(&Ask::NewTask { text: "heard 1600 samples".into(), repo: None }));
    // Refused once heard: the words come back with the error, so the device keeps them.
    let (status, body) = voice("voice?task=9", "audio/wav", &clip);
    assert_eq!((status, &body["text"]), (404, &json!("heard 1600 samples")));
    // Not WAV, the wrong format, too long, silent, or the recogniser missing: said, nothing sent.
    let before = shell.lock().unwrap().sent.len();
    assert_eq!(voice("voice", "application/json", &clip).0, 415);
    assert_eq!(voice("voice", "audio/wav", b"RIFF....WAVEjunk").0, 400);
    let mut stereo = clip.clone();
    stereo[22] = 2;
    assert_eq!(voice("voice", "audio/wav", &stereo).0, 422);
    assert_eq!(voice("voice", "audio/wav", &wav::file(&vec![5; wav::MAX_SECONDS * 16_000 + 1])).0, 413);
    assert_eq!(voice("voice", "audio/wav", &wav::file(&[0; 100])), (422, json!({ "error": "heard no words" })));
    let (status, body) = voice("voice", "audio/wav", &wav::file(&[1]));
    assert_eq!((status, body["error"].as_str()), (503, Some("the speech model is not installed")));
    let asked = shell.lock().unwrap().sent[before..].iter().filter(|ask| **ask != Ask::Observe).count();
    assert_eq!(asked, 0, "nothing reached the shell");
    // A minute's body is read whole; any other route keeps its small limit.
    let big = vec![b'x'; ottospace_remote::http::MAX_BODY + 1];
    assert_eq!(client.post_bytes("tasks/1/message", "application/json", &big).unwrap().0, 413);
}

/// What the shell was sent but the feed's looks.
fn asks(shell: &Mutex<Shell>) -> Vec<Ask> {
    shell.lock().unwrap().sent.iter().filter(|ask| **ask != Ask::Observe).cloned().collect()
}

/// The writes the shell was sent: what a said action carried out.
fn writes(shell: &Mutex<Shell>) -> Vec<Ask> {
    let read = |ask: &Ask| matches!(ask, Ask::Machine | Ask::Tasks | Ask::Cards | Ask::Conversation(_));
    asks(shell).into_iter().filter(|ask| !read(ask)).collect()
}

#[test]
fn a_said_clip_is_routed_by_the_secretary_and_held_for_its_cancel() {
    use ottospace_remote::wav;
    let (_server, client, shell, given) = start_said();
    let say = |path: &str, samples: usize| client.post_bytes(path, "audio/wav", &wav::file(&vec![5; samples])).unwrap();
    let hold = ottospace_remote::say::HOLD + Duration::from_millis(400);

    // A message: replied at once, held, then sent by the message route's ask.
    let (status, body) = say("say?focus=&pane=list&gaze=1&cursor=1", 1600);
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        (&body["heard"], &body["action"], &body["target"], &body["title"], &body["text"], &body["commitsIn"]),
        (
            &json!("heard 1600 samples"),
            &json!("message"),
            &json!(1),
            &json!("Rebase"),
            &json!("Keep ours"),
            &json!(1.5)
        )
    );
    assert!(body["fallback"].is_null() && body["id"].is_u64(), "{body}");
    let input = given.lock().unwrap().clone();
    assert!(input.starts_with("<words>heard 1600 samples</words>"), "{input}");
    assert!(input.contains(r#""gaze":1"#) && input.contains(r#""pane":"list""#), "the context: {input}");
    assert!(input.contains("Two conflicts.") && input.contains("Ours or main's?"), "what it reads: {input}");
    assert_eq!(writes(&shell), [], "nothing yet: its cancel window");
    let state = |id: &Value| client.get(&format!("say/{id}")).unwrap().1;
    assert_eq!(state(&body["id"])["state"], "waiting");
    thread::sleep(hold);
    assert_eq!(writes(&shell), [Ask::Message { task: 1, text: "Keep ours".into() }]);
    // Too late to cancel: what it answered.
    let (status, late) = client.post(&format!("say/{}/cancel", body["id"]), &json!({})).unwrap();
    assert_eq!((status, &late["result"]["status"]), (409, &json!(200)), "{late}");
    let carried = state(&body["id"]);
    assert_eq!((&carried["state"], &carried["result"]["body"]["sent"]), (&json!("carried_out"), &json!(true)));

    // Cancelled in its window: never carried out.
    let (_, body) = say("say", 1700);
    assert_eq!((&body["action"], &body["text"], &body["repo"]), (&json!("new"), &json!("fix it"), &json!("app")));
    let (status, cancelled) = client.post(&format!("say/{}/cancel", body["id"]), &json!({})).unwrap();
    assert_eq!((status, &cancelled["cancelled"]), (200, &json!(true)));
    thread::sleep(hold);
    assert_eq!(writes(&shell).len(), 1, "the new task was not filed");
    assert_eq!(state(&body["id"])["state"], "cancelled");
    assert_eq!(client.post("say/999/cancel", &json!({})).unwrap().0, 404);
    assert_eq!(client.get("say/999").unwrap().0, 404);

    // An answer: the card's ticket, the option picked.
    let (_, body) = say("say", 1800);
    assert_eq!((&body["action"], &body["text"]), (&json!("answer"), &json!("Ours")));
    thread::sleep(hold);
    assert_eq!(writes(&shell)[1], Ask::Answer { task: 1, ticket: 7, answers: vec![vec![1]] });

    // The device's own actions and a reply: no hold, nothing sent.
    let before = writes(&shell).len();
    let (_, open) = say("say", 1900);
    assert_eq!(
        (&open["action"], &open["target"], &open["commitsIn"], &open["id"]),
        (&json!("open"), &json!(1), &json!(0), &json!(null))
    );
    let (_, reply) = say("say?focus=1", 2000);
    assert_eq!((&reply["action"], &reply["text"]), (&json!("reply"), &json!("It has two conflicts.")));
    thread::sleep(hold);
    assert_eq!(writes(&shell).len(), before);

    // A Send now: held, then carried out by the queue route's ask.
    let (_, body) = say("say?focus=1", 2300);
    assert_eq!(
        (&body["action"], &body["target"], &body["title"], &body["text"], &body["commitsIn"]),
        (&json!("send"), &json!(1), &json!("Rebase"), &json!(null), &json!(1.5))
    );
    assert!(given.lock().unwrap().contains(r#""queued":2"#), "the model sees each queue's size");
    thread::sleep(hold);
    assert_eq!(writes(&shell)[before..], [Ask::QueueSend { task: 1 }]);
    let carried = state(&body["id"]);
    assert_eq!((&carried["state"], &carried["result"]["body"]["count"]), (&json!("carried_out"), &json!(2)));
    // To an empty queue: told so, nothing held or sent.
    let (_, body) = say("say?focus=3", 2400);
    assert_eq!(
        (&body["action"], &body["target"], &body["text"], &body["id"]),
        (&json!("reply"), &json!(3), &json!(ottospace_remote::say::NOTHING_QUEUED), &json!(null))
    );
    thread::sleep(hold);
    assert_eq!(writes(&shell).len(), before + 1);
}

#[test]
fn the_secretary_failing_falls_back_to_voices_rule_and_says_so() {
    use ottospace_remote::wav;
    let (_server, client, shell, _) = start_said();
    let say = |path: &str, samples: usize| client.post_bytes(path, "audio/wav", &wav::file(&vec![5; samples])).unwrap();
    // The model down, focus on a task: a message to it of the words.
    let (_, body) = say("say?focus=1", 2100);
    assert_eq!(
        (&body["action"], &body["target"], &body["text"]),
        (&json!("message"), &json!(1), &json!("heard 2100 samples"))
    );
    assert!(body["fallback"].as_str().is_some_and(|why| why.contains("the model is down")), "{body}");
    // Its answer made up a task, the list focused: a new task of the words.
    let (_, body) = say("say", 2200);
    assert_eq!((&body["action"], &body["text"]), (&json!("new"), &json!("heard 2200 samples")));
    assert!(body["fallback"].as_str().is_some_and(|why| why.contains("task 42 is not listed")), "{body}");
    thread::sleep(ottospace_remote::say::HOLD + Duration::from_millis(400));
    assert_eq!(
        writes(&shell),
        [
            Ask::Message { task: 1, text: "heard 2100 samples".into() },
            Ask::NewTask { text: "heard 2200 samples".into(), repo: None }
        ]
    );
}

#[test]
fn a_said_action_needs_its_routes_grant() {
    use ottospace_remote::wav;
    let (_server, client, shell, _) = start_said();
    shell.lock().unwrap().read_only = true;
    let say = |path: &str, samples: usize| client.post_bytes(path, "audio/wav", &wav::file(&vec![5; samples])).unwrap();
    for samples in [1600, 1700, 1800, 2300] {
        let (status, body) = say("say", samples);
        assert_eq!((status, &body["heard"]), (403, &json!(format!("heard {samples} samples"))), "{body}");
    }
    // Reading needs no more: opening a task and a reply are the device's alone.
    assert_eq!(say("say", 1900).0, 200);
    assert_eq!(say("say", 2000).0, 200);
    // A clip refused before it was heard says so as voice does.
    assert_eq!(client.post_bytes("say", "text/plain", b"hi").unwrap().0, 415);
    assert_eq!(writes(&shell), []);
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
    events.send(&json!({ "op": "message", "id": 4, "task": 1, "text": "go on" })).unwrap();
    assert_eq!(next_of(&mut events, "reply")["body"], json!({ "sent": true }));
    events.send(&json!({ "op": "task", "id": 5, "text": "fix it" })).unwrap();
    assert_eq!(next_of(&mut events, "reply")["body"], json!({ "task": 2 }));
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
    let config = Config {
        addrs: vec![addr],
        token: "s3cret".into(),
        epoch: "e2".into(),
        transcribe: transcriber(),
        secretary: secretary(Arc::default()),
    };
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
