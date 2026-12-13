//! A device's `POST say`, routed on the Mac: the core writes the router's input
//! (`Model::remote_say_input`), the router (`claude -p` with no tools, the summarizer's model,
//! `ottospace_agents::say`) answers off the main thread, and the core checks its decision
//! (`remote_say_decide`). From the first `say` on, a spare router is kept started
//! (`ottospace_agents::spare`), so a request skips the CLI's start; it goes with the listener.
//! The transport then carries it out as the device's own request. In a test run, the stand-in
//! `OTTOSPACE_SAY` names answers, or none — unless `OTTOSPACE_VOICE_REAL` asks for the real one (a
//! private instance a person talks to from a headset). Neither words nor answer are logged.

use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::Instant;

use gpui::{Context, Window};
use ottospace_agents::spare::Spares;
use ottospace_core::model::remote_say;
use ottospace_core::{Action, Origin};
use ottospace_remote::server::{Ask, Call, ROUTE_TIMEOUT, Reply};
use serde_json::json;

use crate::Workspace;
use crate::dictate_card::{answer, answer_within, no_tools_command};
use ottospace_core::agents::OneShot;

/// A router runs: another `say` is refused at once, never queued.
static ROUTING: AtomicBool = AtomicBool::new(false);

/// Lets the next `say` route once this one's router is done, however it ends.
struct Routing;

impl Drop for Routing {
    fn drop(&mut self) {
        ROUTING.store(false, SeqCst);
    }
}

/// The router's raw answer to `input`, from the secretary `by`: the spare's, else a cold call's
/// while the device still waits (`gives_up`). Waits: off the main thread.
fn route(
    input: &str,
    by: Result<OneShot, String>,
    spares: &Mutex<Spares>,
    gives_up: Instant,
) -> Result<String, String> {
    let by = by?;
    if std::env::var_os("OTTOSPACE_E2E").is_some() && std::env::var_os("OTTOSPACE_VOICE_REAL").is_none() {
        let stand_in = std::env::var("OTTOSPACE_SAY").map_err(|_| "no router in a test run")?;
        return answer(crate::task_names::stand_in_for(stand_in, &by), input);
    }
    let model = by.model.as_str();
    // The user's own `claude`, never a test run's stand-in (`talk::shell_run`'s); its arguments
    // say whether a spare was started the same way.
    let run = |argv: Option<ottospace_agents::Argv>| -> Result<(Vec<String>, Command), String> {
        let argv = argv.ok_or("the secretary's model is no model")?;
        let (script, args) = ottospace_core::agents::shell_run(argv.program, &argv.args, None);
        Ok((args.clone(), no_tools_command(script, args, None, "ottospace-say")?))
    };
    // Within what the device has left after the spare's try.
    let cold = || {
        let left = gives_up.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("the device stopped waiting".into());
        }
        answer_within(run(ottospace_agents::say::claude(model))?.1, input, left)
    };
    let start = || run(ottospace_agents::say::spare(model)).ok();
    let left = gives_up.saturating_duration_since(Instant::now());
    spares.lock().unwrap_or_else(|e| e.into_inner()).ask(start, input, left, cold)
}

/// `reply` with the words beside it, so the device keeps them: added before the gate, never after.
fn with_words(mut reply: Reply, words: &str) -> Reply {
    if let Reply::Json(_, body) = &mut reply {
        body["text"] = words.into();
    }
    reply
}

impl Workspace {
    /// `Ask::Say`: the router asked off the main thread; its checked decision is the reply.
    pub(super) fn remote_say(&mut self, call: Call, window: &Window, cx: &mut Context<Self>) {
        let grants = self.remote.grants();
        if !grants.answer && !grants.start {
            return self.remote.answer(&call.reply, Reply::Json(403, json!({ "error": "this device may not say" })));
        }
        // The listener's spare goes with it.
        let Some(spares) = self.remote.running.as_ref().map(|running| running.spares.clone()) else {
            return self.remote.answer(&call.reply, Reply::Json(503, json!({ "error": "the listener stopped" })));
        };
        if ROUTING.compare_exchange(false, true, SeqCst, SeqCst).is_err() {
            let busy = json!({ "error": "the router is busy with another say: send it again" });
            // A clip's words are kept: heard once, said again without it.
            let words = if let Ask::Say { text, .. } = &call.ask { text.as_str() } else { "" };
            return self.remote.answer(&call.reply, with_words(Reply::Json(503, busy), words));
        }
        let routing = Routing;
        // The device stops waiting then; a router started later would answer no one.
        let gives_up = Instant::now() + ROUTE_TIMEOUT.saturating_sub(call.age());
        let Ask::Say { text, context, propose } = call.ask else { return };
        let context =
            remote_say::Context { task: context.task, pane: context.pane, repo: context.repo, note: context.note };
        // A repository cloned since the last scan is a candidate, as `remote_file` reads them.
        self.model.update(Action::SetRepos { repos: crate::repos::scan() }.sent_by(Origin::System));
        let token = self.remote.running.as_ref().map_or("", |running| running.token.as_str());
        let input = self.model.remote_say_input(&text, &context, grants, &|row| super::hidden(row, token));
        let reply = call.reply;
        let by = self.model.secretary(false);
        cx.spawn_in(window, async move |this, cx| {
            let answer = cx
                .background_executor()
                .spawn(async move {
                    let _routing = routing;
                    if Instant::now() >= gives_up {
                        return Err("the device stopped waiting".into());
                    }
                    route(&input, by, &spares, gives_up)
                })
                .await;
            let _ = this.update_in(cx, |this, _, _| {
                // Through the replies' one gate: the words may hold a live pass.
                let routed = this.remote_routed(answer, &text, &context, propose);
                this.remote.answer(&reply, with_words(routed, &text));
            });
        })
        .detach();
    }

    /// The router's answer checked against the model as it is now: `{"decision", "line", "apply"}`,
    /// or 403 with the decision when the device may not carry it out, or 503 when the router failed.
    fn remote_routed(
        &self,
        answer: Result<String, String>,
        words: &str,
        context: &remote_say::Context,
        propose: bool,
    ) -> Reply {
        let answer = match answer {
            Ok(answer) => answer,
            Err(why) => return Reply::Json(503, json!({ "error": format!("the router: {why}") })),
        };
        let (decision, apply) = self.model.remote_say_decide(&answer, words, context, self.remote.grants());
        let mut show = self.model.remote_say_shown(&decision, self.remote.grants());
        // A pass in the words is hidden by the gate: a request with `[hidden]` in it is none to send.
        let token = self.remote.running.as_ref().map_or("", |running| running.token.as_str());
        let body = show.body.as_ref().map(|body| body.to_string());
        if body.is_some_and(|body| super::hidden(&body, token) != body) {
            (show.route, show.body) = (None, None);
        }
        if !propose && apply && !decision.allowed(self.remote.grants()) {
            return Reply::Json(
                403,
                json!({ "error": "this device may not do that", "decision": decision, "show": show }),
            );
        }
        Reply::Json(200, json!({ "decision": decision, "line": decision.line(), "apply": apply, "show": show }))
    }
}
