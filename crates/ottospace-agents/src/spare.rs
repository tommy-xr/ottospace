//! A spare `claude -p`, started ahead of its prompt so the CLI's start (about 2 s) is paid between
//! requests rather than in one. A request takes the spare; once answered, the next is started. One
//! prompt per process: nothing carries over. Stream-json in and out, as a text-mode `-p` gives up
//! after 3 s with nothing on stdin and a stream-json one waits. The router's (`POST say`, `say`).

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// How long a started spare has to answer before the cold call stands in: it answers in 1 to 2 s.
pub const DEADLINE: Duration = Duration::from_secs(10);
/// How long a spare takes to start (about 2 s, 5 at worst): one younger gets the rest on top of
/// `DEADLINE`, as it answers no sooner than a cold call would.
pub const WARMUP: Duration = Duration::from_secs(5);
/// What is read of a spare's stdout: its opening line lists the user's skills and plugins.
const READ_MAX: u64 = 4 << 20;

/// Spares, kept one at a time. Dropped, its spare is killed; if ottospace dies first, the spare's
/// stdin closes and it exits on its own.
pub struct Spares {
    spare: Option<Spare>,
    deadline: Duration,
    warmup: Duration,
}

impl Spares {
    pub fn new(deadline: Duration, warmup: Duration) -> Self {
        Self { spare: None, deadline, warmup }
    }

    /// `input` answered by the spare, if it runs and `start` would start it the same way now (its
    /// `key`, the arguments), within the deadline and what is left of its warmup, `left` at most
    /// (what its caller still waits); else, or if it fails, by `cold`. Then the next spare is
    /// started from `start`: `(key, command)`, `None` for none.
    pub fn ask(
        &mut self,
        start: impl FnOnce() -> Option<(Vec<String>, Command)>,
        input: &str,
        left: Duration,
        cold: impl FnOnce() -> Result<String, String>,
    ) -> Result<String, String> {
        let next = start();
        let same = |spare: &Spare| next.as_ref().is_some_and(|(key, _)| *key == spare.key);
        // One started under other settings, or ended, is dropped: killed.
        let warm = match self.spare.take() {
            Some(spare) if same(&spare) && spare.running() => {
                let deadline = (self.deadline + self.warmup.saturating_sub(spare.born.elapsed())).min(left);
                Some(spare.ask(input, deadline))
            }
            _ => None,
        };
        let failed = matches!(warm, Some(Err(_)));
        let answer = match warm {
            Some(Ok(answer)) => Ok(answer),
            _ => cold(),
        };
        // After the answer, not before: two CLIs starting at once would slow this one's. None after
        // a failure: a CLI whose spare always hangs costs every other request its deadline, not each.
        if !failed {
            self.spare = next.and_then(|(key, command)| Spare::start(command, key));
        }
        answer
    }
}

/// A started `claude -p` waiting for its prompt, in a session (and process group) of its own.
struct Spare {
    /// Never reaped before its group is killed (`drop`): its id names that group until then.
    child: Child,
    key: Vec<String>,
    lines: Receiver<String>,
    born: Instant,
}

impl Spare {
    fn start(mut command: Command, key: Vec<String>) -> Option<Spare> {
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        // No controlling terminal: an interactive login shell (`zsh -i`) cannot take ottospace's,
        // as `driver::Driver::spawn`'s.
        // SAFETY: `setsid` is async-signal-safe and touches no memory of ours.
        unsafe {
            command.pre_exec(|| if libc::setsid() == -1 { Err(io::Error::last_os_error()) } else { Ok(()) });
        }
        let mut child = command.spawn().ok()?;
        let stdout = child.stdout.take();
        let (send, lines) = mpsc::channel();
        // Read on its own thread, so a wait has a deadline; it ends with stdout.
        thread::spawn(move || {
            let Some(stdout) = stdout else { return };
            for line in BufReader::new(stdout.take(READ_MAX)).lines() {
                if line.ok().is_none_or(|line| send.send(line).is_err()) {
                    return;
                }
            }
        });
        Some(Spare { child, key, lines, born: Instant::now() })
    }

    /// Not exited, looked at without reaping it.
    fn running(&self) -> bool {
        // SAFETY: `info` is a zeroed `siginfo_t` that `waitid` writes into; `WNOWAIT` leaves the
        // child unreaped, `WNOHANG` returns at once (`info` left zeroed while it runs).
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let waited = unsafe {
            libc::waitid(libc::P_PID, self.child.id(), &mut info, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT)
        };
        waited == 0 && info.si_signo == 0
    }

    /// `input` as its one prompt: the result's text within `deadline`. Its stdin then closes.
    fn ask(mut self, input: &str, deadline: Duration) -> Result<String, String> {
        let started = Instant::now();
        let mut stdin = self.child.stdin.take().ok_or("no stdin")?;
        let line = format!("{}\n", json!({ "type": "user", "message": { "role": "user", "content": input } }));
        // Written on its own thread: a wedged CLI's full pipe never holds the deadline up.
        thread::spawn(move || stdin.write_all(line.as_bytes()));
        loop {
            let left = deadline.checked_sub(started.elapsed()).ok_or("took too long")?;
            let line = self.lines.recv_timeout(left).map_err(|why| match why {
                RecvTimeoutError::Timeout => "took too long",
                RecvTimeoutError::Disconnected => "ended without an answer",
            })?;
            if let Some(result) = result(&line) {
                return result;
            }
        }
    }
}

impl Drop for Spare {
    fn drop(&mut self) {
        // Its group first, then reaped: what it left behind goes too.
        if let Ok(group) = i32::try_from(self.child.id()) {
            // SAFETY: `killpg` takes plain integers and touches no memory of ours.
            unsafe { libc::killpg(group, libc::SIGKILL) };
        }
        let _ = self.child.wait();
    }
}

/// A stream-json line's result, if it is the result: its text, or `Err` if it says it failed.
fn result(line: &str) -> Option<Result<String, String>> {
    let event: Value = serde_json::from_str(line).ok()?;
    (event["type"] == "result").then(|| match (event["is_error"].as_bool(), event["result"].as_str()) {
        (Some(false), Some(text)) => Ok(text.to_string()),
        _ => Err("the agent CLI failed".into()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::path::{Path, PathBuf};

    /// Longer than any test waits: no caller's limit.
    const LONG: Duration = Duration::from_secs(60);

    /// Answers its prompt with its own pid, after an opening line, as `claude` answers.
    const ANSWERS: &str = r#"echo $$ >> "$0"; IFS= read -r line
printf '{"type":"system","subtype":"init"}\n{"type":"result","is_error":false,"result":"%s"}\n' $$"#;

    fn log(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("ottospace-spare-{name}-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }

    fn sh(script: &str, log: &Path) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]).arg(log);
        command
    }

    /// The pids started, once `n` have written theirs.
    fn started(log: &Path, n: usize) -> Vec<String> {
        let at = Instant::now();
        loop {
            let pids: Vec<String> =
                std::fs::read_to_string(log).unwrap_or_default().lines().map(String::from).collect();
            if pids.len() >= n || at.elapsed() > Duration::from_secs(5) {
                return pids;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn gone(pid: &str) -> bool {
        let pid: i32 = pid.parse().unwrap();
        let at = Instant::now();
        // SAFETY: signal 0 only asks whether the process is there.
        while unsafe { libc::kill(pid, 0) } == 0 {
            if at.elapsed() > Duration::from_secs(5) {
                return false;
            }
            thread::sleep(Duration::from_millis(20));
        }
        true
    }

    #[test]
    fn a_spare_answers_the_next_request_and_another_is_started() {
        let log = log("reuse");
        let mut spares = Spares::new(Duration::from_secs(5), Duration::ZERO);
        let colds = Cell::new(0);
        let cold = || {
            colds.set(colds.get() + 1);
            Ok("cold".to_string())
        };
        let start = || Some((vec!["a".to_string()], sh(ANSWERS, &log)));
        assert_eq!(spares.ask(start, "hi", LONG, cold), Ok("cold".into()), "none yet: the first is cold");
        let first = started(&log, 1)[0].clone();
        assert_eq!(spares.ask(start, "hi", LONG, cold), Ok(first.clone()), "the spare answers");
        assert!(gone(&first), "used once");
        let second = started(&log, 2)[1].clone();
        assert_ne!(first, second);
        assert_eq!(spares.ask(start, "hi", LONG, cold), Ok(second), "the next one answers the next");
        assert_eq!(colds.get(), 1);
        drop(spares);
        let _ = std::fs::remove_file(log);
    }

    #[test]
    fn a_spare_of_other_settings_ended_or_failing_is_not_used() {
        let log = log("stale");
        let mut spares = Spares::new(Duration::from_secs(5), Duration::ZERO);
        let cold = || Ok("cold".to_string());
        let with = |key: &'static str, script: &'static str| {
            let command = sh(script, &log);
            move || Some((vec![key.to_string()], command))
        };
        assert_eq!(spares.ask(with("haiku", ANSWERS), "hi", LONG, cold), Ok("cold".into()));
        let haiku = started(&log, 1)[0].clone();
        // The model changed: the spare is killed, unused, and one of the new model started.
        assert_eq!(spares.ask(with("sonnet", "echo $$ >> \"$0\"; exit 0"), "hi", LONG, cold), Ok("cold".into()));
        assert!(gone(&haiku));
        started(&log, 2);
        thread::sleep(Duration::from_millis(300));
        let failing = r#"echo $$ >> "$0"; read -r line; echo '{"type":"result","is_error":true,"result":"x"}'"#;
        assert_eq!(spares.ask(with("sonnet", failing), "hi", LONG, cold), Ok("cold".into()), "it had ended");
        started(&log, 3);
        assert_eq!(spares.ask(with("sonnet", ANSWERS), "hi", LONG, cold), Ok("cold".into()), "it said it failed");
        assert!(spares.spare.is_none(), "after a failure, none started in its place");
        drop(spares);
        let _ = std::fs::remove_file(log);
    }

    #[test]
    fn a_wedged_spare_is_killed_and_the_cold_call_answers() {
        let log = log("wedged");
        let mut spares = Spares::new(Duration::from_millis(300), Duration::ZERO);
        let wedged = || Some((vec![], sh("echo $$ >> \"$0\"; sleep 100", &log)));
        spares.ask(wedged, "hi", LONG, || Ok("cold".into())).unwrap();
        let pid = started(&log, 1)[0].clone();
        let at = Instant::now();
        assert_eq!(spares.ask(wedged, "hi", LONG, || Ok("cold".into())), Ok("cold".into()));
        assert!(at.elapsed() < Duration::from_secs(2), "its deadline, then the cold call");
        assert!(gone(&pid));
        assert!(spares.spare.is_none(), "after a failure, none started in its place");
        let _ = std::fs::remove_file(log);
    }

    #[test]
    fn a_spare_waits_no_longer_than_its_caller() {
        let log = log("left");
        let mut spares = Spares::new(Duration::from_secs(10), Duration::ZERO);
        let wedged = || Some((vec![], sh("echo $$ >> \"$0\"; sleep 100", &log)));
        spares.ask(wedged, "hi", LONG, || Ok("cold".into())).unwrap();
        started(&log, 1);
        let at = Instant::now();
        assert_eq!(spares.ask(wedged, "hi", Duration::from_millis(300), || Ok("cold".into())), Ok("cold".into()));
        assert!(at.elapsed() < Duration::from_secs(2), "the caller's limit, not the deadline");
        let _ = std::fs::remove_file(log);
    }

    #[test]
    fn a_young_spare_gets_the_rest_of_its_warmup() {
        let log = log("young");
        let mut spares = Spares::new(Duration::from_millis(100), Duration::from_secs(3));
        // Starts slowly, as the CLI does; asked at once, past the deadline but within its warmup.
        let slow = format!("sleep 0.5; {ANSWERS}");
        let start = || Some((vec![], sh(&slow, &log)));
        spares.ask(start, "hi", LONG, || Ok("cold".into())).unwrap();
        let pid = started(&log, 1)[0].clone();
        assert_eq!(spares.ask(start, "hi", LONG, || Ok("cold".into())), Ok(pid));
        drop(spares);
        let _ = std::fs::remove_file(log);
    }

    #[test]
    fn dropped_spares_leave_no_process() {
        let log = log("drop");
        let mut spares = Spares::new(Duration::from_secs(5), Duration::ZERO);
        // It and a process it started, as the CLI's own children would be.
        let script = "echo $$ >> \"$0\"; sleep 100 & echo $! >> \"$0\"; wait";
        spares.ask(|| Some((vec![], sh(script, &log))), "hi", LONG, || Ok("cold".into())).unwrap();
        let pids = started(&log, 2);
        drop(spares);
        assert!(pids.iter().all(|pid| gone(pid)), "{pids:?}");
        let _ = std::fs::remove_file(log);
    }

    #[test]
    fn a_spare_that_ended_leaves_no_process() {
        let log = log("ended");
        let mut spares = Spares::new(Duration::from_secs(5), Duration::ZERO);
        // It exits, a process it started living on in its group.
        let script = "echo $$ >> \"$0\"; sleep 100 & echo $! >> \"$0\"; exit 0";
        let start = || Some((vec![], sh(script, &log)));
        spares.ask(start, "hi", LONG, || Ok("cold".into())).unwrap();
        let pids = started(&log, 2);
        thread::sleep(Duration::from_millis(300));
        assert_eq!(spares.ask(start, "hi", LONG, || Ok("cold".into())), Ok("cold".into()), "not asked");
        assert!(pids.iter().all(|pid| gone(pid)), "{pids:?}");
        let pids = started(&log, 4);
        drop(spares);
        assert!(pids.iter().all(|pid| gone(pid)), "{pids:?}");
        let _ = std::fs::remove_file(log);
    }

    #[test]
    fn only_the_result_line_is_the_answer() {
        assert_eq!(result(r#"{"type":"system","subtype":"init"}"#), None);
        assert_eq!(result("not json"), None);
        assert_eq!(result(r#"{"type":"result","is_error":false,"result":"{}"}"#), Some(Ok("{}".into())));
        assert!(result(r#"{"type":"result","is_error":true,"result":"x"}"#).unwrap().is_err());
    }
}
