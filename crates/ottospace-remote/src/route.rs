//! The route table: a closed set. The token is the path's second segment (`/v1/<token>/tasks`):
//! a device's client sends no headers of its own. A wrong token is a path not in the table.

use crate::say::Context;

/// The longest a `changes` request waits for a change, ms.
pub const MAX_WAIT_MS: u64 = 25_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    /// `GET machine`: the protocol, this run's epoch, the device's grants.
    Machine,
    /// `GET tasks`: the inbox.
    Tasks,
    /// `GET cards`: the question cards waiting, in ⌘J's order.
    Cards,
    /// `GET tasks/<id>/conversation`.
    Conversation(u32),
    /// `GET tasks/<id>/workspace`: its panes and their tabs, a terminal's screen in each.
    Workspace(u32),
    /// `GET terminals/<pane>`: one terminal's screen.
    Terminal(u32),
    /// `GET changes?since=<seq>&wait=<ms>&epoch=<epoch>`: the topics changed after `since`, once
    /// one has (or `wait` passed).
    Changes { since: u64, wait_ms: u64, epoch: Option<String> },
    /// `GET events`: a WebSocket of the same changes, a terminal's screen with its own.
    Events,
    /// `POST cards/<task>/answer` `{"ticket": 7, "answers": [[0], [1, 2]]}`.
    Answer { task: u32 },
    /// `POST terminals/<pane>/input` `{"text": "ls\r"}`.
    Input { pane: u32 },
    /// `POST tasks/<id>/message` `{"text": "rebase it"}`: to its agent, as its composer sends.
    Message { task: u32 },
    /// `POST tasks/<id>/queue/send`: its queue's Send now, as on the Mac. No body.
    QueueSend { task: u32 },
    /// `POST tasks` `{"text": "fix the login", "repo": "app"}`: a new task, as the new-task box files it.
    NewTask,
    /// `POST voice?task=<id>`: a spoken clip (WAV), its words then a message to task `id`, or
    /// without one a new task.
    Voice { task: Option<u32> },
    /// `POST say?focus=<id>&pane=<kind>&gaze=<id>&cursor=<id>`: a spoken clip (WAV), its words
    /// routed by the secretary to one action (`say`). Each parameter optional; empty is none.
    Say(Context),
    /// `POST say/<id>/cancel`: a said action held for its cancel window is not carried out.
    SayCancel(u64),
    /// `GET say/<id>`: a said action's state, `waiting`, `cancelled` or `carried_out`, and once
    /// it has an answer, its `result`.
    SaidState(u64),
}

/// `method` on `target`, if `token` is its token. `Err`: 404 (no such path, or another token) or
/// 405 (the path's other method).
pub fn route(method: &str, target: &str, token: &str) -> Result<Route, u16> {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut parts = path.strip_prefix('/').unwrap_or(path).split('/');
    let (Some("v1"), Some(given)) = (parts.next(), parts.next()) else { return Err(404) };
    if token.is_empty() || !same(given.as_bytes(), token.as_bytes()) {
        return Err(404);
    }
    let rest: Vec<&str> = parts.collect();
    let id = |s: &str| s.parse::<u32>().map_err(|_| 404u16);
    let param =
        |name: &str| query.split('&').filter_map(|kv| kv.split_once('=')).find(|(k, _)| *k == name).map(|(_, v)| v);
    let (route, post) = match rest.as_slice() {
        ["machine"] => (Route::Machine, false),
        ["tasks"] if method == "POST" => (Route::NewTask, true),
        ["tasks"] => (Route::Tasks, false),
        ["cards"] => (Route::Cards, false),
        ["tasks", task, "conversation"] => (Route::Conversation(id(task)?), false),
        ["tasks", task, "workspace"] => (Route::Workspace(id(task)?), false),
        ["terminals", pane] => (Route::Terminal(id(pane)?), false),
        ["changes"] => {
            let number = |name: &str| param(name).map_or(Ok(0), |v| v.parse::<u64>().map_err(|_| 400u16));
            let epoch = param("epoch").map(String::from);
            (Route::Changes { since: number("since")?, wait_ms: number("wait")?.min(MAX_WAIT_MS), epoch }, false)
        }
        ["events"] => (Route::Events, false),
        ["cards", task, "answer"] => (Route::Answer { task: id(task)? }, true),
        ["terminals", pane, "input"] => (Route::Input { pane: id(pane)? }, true),
        ["tasks", task, "message"] => (Route::Message { task: id(task)? }, true),
        ["tasks", task, "queue", "send"] => (Route::QueueSend { task: id(task)? }, true),
        ["voice"] => {
            let task = param("task").map(|v| v.parse::<u32>().map_err(|_| 400u16)).transpose()?;
            (Route::Voice { task }, true)
        }
        ["say"] => {
            let task = |name: &str| match param(name) {
                None | Some("") => Ok(None),
                Some(v) => v.parse::<u32>().map(Some).map_err(|_| 400u16),
            };
            // A pane's kind is a plain word (`conversation`, `terminal`): anything else is none.
            let word = |v: &&str| {
                !v.is_empty() && v.len() <= 32 && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            };
            let pane = param("pane").filter(word).map(String::from);
            (Route::Say(Context { focus: task("focus")?, pane, gaze: task("gaze")?, cursor: task("cursor")? }), true)
        }
        ["say", said] => (Route::SaidState(said.parse::<u64>().map_err(|_| 404u16)?), false),
        ["say", said, "cancel"] => (Route::SayCancel(said.parse::<u64>().map_err(|_| 404u16)?), true),
        _ => return Err(404),
    };
    match (method, post) {
        ("GET", false) | ("POST", true) => Ok(route),
        _ => Err(405),
    }
}

/// Equal, in a time that does not depend on where they differ.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_route_by_its_path_and_method() {
        let r = |method, path: &str| route(method, path, "tok");
        assert_eq!(r("GET", "/v1/tok/machine"), Ok(Route::Machine));
        assert_eq!(r("GET", "/v1/tok/tasks"), Ok(Route::Tasks));
        assert_eq!(r("GET", "/v1/tok/cards"), Ok(Route::Cards));
        assert_eq!(r("GET", "/v1/tok/tasks/3/conversation"), Ok(Route::Conversation(3)));
        assert_eq!(r("GET", "/v1/tok/tasks/3/workspace"), Ok(Route::Workspace(3)));
        assert_eq!(r("GET", "/v1/tok/terminals/5"), Ok(Route::Terminal(5)));
        assert_eq!(r("GET", "/v1/tok/changes"), Ok(Route::Changes { since: 0, wait_ms: 0, epoch: None }));
        assert_eq!(
            r("GET", "/v1/tok/changes?since=12&wait=99999&epoch=e1"),
            Ok(Route::Changes { since: 12, wait_ms: MAX_WAIT_MS, epoch: Some("e1".into()) })
        );
        assert_eq!(r("GET", "/v1/tok/events"), Ok(Route::Events));
        assert_eq!(r("POST", "/v1/tok/cards/3/answer"), Ok(Route::Answer { task: 3 }));
        assert_eq!(r("POST", "/v1/tok/terminals/5/input"), Ok(Route::Input { pane: 5 }));
        assert_eq!(r("POST", "/v1/tok/tasks/3/message"), Ok(Route::Message { task: 3 }));
        assert_eq!(r("POST", "/v1/tok/tasks/3/queue/send"), Ok(Route::QueueSend { task: 3 }));
        assert_eq!(r("POST", "/v1/tok/tasks"), Ok(Route::NewTask));
        assert_eq!(r("POST", "/v1/tok/voice"), Ok(Route::Voice { task: None }));
        assert_eq!(r("POST", "/v1/tok/voice?task=4"), Ok(Route::Voice { task: Some(4) }));
        assert_eq!(r("POST", "/v1/tok/say"), Ok(Route::Say(Context::default())));
        let context = Context { focus: None, pane: Some("list".into()), gaze: Some(5), cursor: Some(2) };
        assert_eq!(r("POST", "/v1/tok/say?focus=&pane=list&gaze=5&cursor=2"), Ok(Route::Say(context)));
        let odd = Context { focus: Some(3), ..Context::default() };
        assert_eq!(r("POST", "/v1/tok/say?focus=3&pane=a%20b"), Ok(Route::Say(odd)), "a pane that is no word is none");
        assert_eq!(r("POST", "/v1/tok/say/12/cancel"), Ok(Route::SayCancel(12)));
        assert_eq!(r("GET", "/v1/tok/say/12"), Ok(Route::SaidState(12)));
    }

    #[test]
    fn another_token_or_path_is_not_found_and_another_method_not_allowed() {
        assert_eq!(route("GET", "/v1/nope/tasks", "tok"), Err(404));
        assert_eq!(route("GET", "/v1/to/tasks", "tok"), Err(404));
        assert_eq!(route("GET", "/v1//tasks", ""), Err(404));
        assert_eq!(route("GET", "/v1/tok/settings", "tok"), Err(404));
        assert_eq!(route("GET", "/v1/tok/tasks/x/conversation", "tok"), Err(404));
        assert_eq!(route("GET", "/v2/tok/tasks", "tok"), Err(404));
        assert_eq!(route("PUT", "/v1/tok/tasks", "tok"), Err(405));
        assert_eq!(route("GET", "/v1/tok/tasks/3/message", "tok"), Err(405));
        assert_eq!(route("GET", "/v1/tok/tasks/3/queue/send", "tok"), Err(405));
        assert_eq!(route("POST", "/v1/tok/tasks/3/queue", "tok"), Err(404));
        assert_eq!(route("POST", "/v1/tok/tasks/x/queue/send", "tok"), Err(404));
        assert_eq!(route("GET", "/v1/tok/voice", "tok"), Err(405));
        assert_eq!(route("POST", "/v1/tok/voice?task=x", "tok"), Err(400));
        assert_eq!(route("GET", "/v1/tok/say", "tok"), Err(405));
        assert_eq!(route("POST", "/v1/tok/say?gaze=x", "tok"), Err(400));
        assert_eq!(route("POST", "/v1/tok/say/x/cancel", "tok"), Err(404));
        assert_eq!(route("GET", "/v1/tok/say/1/cancel", "tok"), Err(405));
        assert_eq!(route("GET", "/v1/tok/cards/3/answer", "tok"), Err(405));
        assert_eq!(route("GET", "/v1/tok/changes?since=x", "tok"), Err(400));
    }
}
