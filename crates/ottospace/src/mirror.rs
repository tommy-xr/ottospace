//! A web or app pane's mirror (`web_mirror`, `app_mirror` flags): a device watches it as live H.264
//! over WebRTC, on the page `GET tasks/<id>/mirror/<pane>` gives. A page's frames are its own paint
//! (`web::Pages::latest`), as a recording's; an app's are its pane's stream (`Hosted`), none while the
//! user is in it. The ghost cursor goes beside the video as data, drawn by the device; its taps, moves
//! and scrolling come back the same way (`Touch`), to a page as the user's own, to an app's window behind
//! as it stands (`app_touch`, `Hand`). Each mirror is a thread of its own with one UDP
//! socket, on the address the device asked at; it ends with the device, its pane, the flag,
//! `remote.control` or that address.

use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::{Relaxed, SeqCst};
use std::sync::mpsc::{Sender, SyncSender, sync_channel};
use std::time::{Duration, Instant};

use core_video::pixel_buffer::CVPixelBuffer;
use gpui::MouseButton;
use ottospace_core::act::{self, Mark};
use ottospace_core::model::remote::Mirrored;
use ottospace_core::tasks::TaskId;
use ottospace_core::{PaneId, theme};
use ottospace_mac::{app_touch, ax};
use ottospace_remote::server::Reply;
use serde_json::{Value, json};

use crate::pane_record::{PageFrame, video_size};
use crate::remote::said;
use crate::web::{Picture, Pointer};
use crate::{Workspace, now_ms};

/// Mirrors at once: past it another is refused, and its page asks again.
const MOST: usize = 4;

/// What the device's pointer did, at a point of the page (0 to 1, across and down).
#[derive(Clone, Copy, Debug, PartialEq, serde::Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
enum Touch {
    Tap {
        at: [f32; 2],
    },
    Move {
        at: [f32; 2],
    },
    /// Off the page.
    Leave,
    /// The page moved under it by this much of its size: positive down, as a finger pulls it.
    Scroll {
        at: [f32; 2],
        by: [f32; 2],
    },
}

impl Touch {
    /// A device's message; none if it is not one, or not on the page.
    fn read(text: &[u8]) -> Option<Self> {
        let touch: Self = serde_json::from_slice(text).ok()?;
        let (at, by) = match touch {
            Touch::Tap { at } | Touch::Move { at } => (at, [0.; 2]),
            Touch::Scroll { at, by } => (at, by),
            Touch::Leave => ([0.; 2], [0.; 2]),
        };
        let on = at.iter().all(|at| (0. ..=1.).contains(at)) && by.iter().all(|by| by.abs() <= 10.);
        on.then_some(touch)
    }

    /// `next` told after it, before either is taken: the two as one, if they are one move, or one
    /// scroll at one point.
    fn with(self, next: Self) -> Option<Self> {
        match (self, next) {
            (Touch::Move { .. }, Touch::Move { .. }) => Some(next),
            (Touch::Scroll { at: last, by: a }, Touch::Scroll { at, by: b }) if last == at => {
                Some(Touch::Scroll { at, by: [a[0] + b[0], a[1] + b[1]] })
            }
            _ => None,
        }
    }
}

#[derive(Default)]
pub(crate) struct Mirrors(Vec<Mirror>);

struct Mirror {
    task: TaskId,
    pane: PaneId,
    /// This Mac's address the device asked at.
    here: IpAddr,
    line: wire::Line,
    /// The paint and the act last handed over.
    seq: Picture,
    act: Value,
    /// Whether the device's pointer is over the page, the last it told.
    over: bool,
    hand: Option<Hand>,
    /// The app's window as it last stood, and since when.
    stood: Option<(Stands, Instant)>,
}

/// What reaches an app's window for a device, in order, on a thread of its own: a tap waits for the
/// app. Dropped, or the user in the app (any window of it), nothing more goes.
struct Hand {
    to: SyncSender<(Instant, Reach)>,
    go: Arc<AtomicBool>,
    app: Stands,
}

/// An app's window as the frame its device was last sent shows it: its process and id, the size shown and the title bar cut, in points.
#[derive(Clone, Copy, PartialEq)]
struct Stands {
    pid: i32,
    id: u32,
    size: [f64; 2],
    crop: f64,
}

/// A tap, or a scroll by `by`, at `at`, in points of the window.
struct Reach {
    at: [f64; 2],
    by: Option<[f64; 2]>,
}

impl Hand {
    /// One older (the app was busy) is dropped: what it was meant for may be gone.
    const LATE: Duration = Duration::from_secs(1);
    /// How long the device may still show the window as it stood before.
    const SETTLE: Duration = Duration::from_millis(500);
    const WAITING: usize = 32;

    fn new(app: Stands) -> Option<Self> {
        let ((to, reaches), go) = (sync_channel::<(Instant, Reach)>(Self::WAITING), Arc::new(AtomicBool::new(true)));
        let (may, Stands { pid, id, .. }) = (go.clone(), app);
        let run = move || {
            // What is left of a scroll under a point.
            let mut rest = [0.; 2];
            for (told, Reach { at, by }) in reaches {
                // The app is asked first: what may have changed as it answered, last.
                let go = || ax::is_behind(pid) && may.load(SeqCst) && told.elapsed() < Self::LATE;
                if !may.load(SeqCst) || told.elapsed() >= Self::LATE {
                    continue;
                }
                let done = match by {
                    Some(by) => match whole(&mut rest, by) {
                        [0, 0] => continue,
                        by => app_touch::scroll(pid, id, at, by, go),
                    },
                    None => app_touch::tap(pid, id, at, go),
                };
                if let Err(why) = done {
                    eprintln!("mirror: a device's touch: {why}");
                }
            }
        };
        std::thread::Builder::new().name("mirror-hand".into()).spawn(run).ok()?;
        Some(Self { to, go, app })
    }
}

/// The whole points of `by` and what `rest` had, the rest kept.
fn whole(rest: &mut [f64; 2], by: [f64; 2]) -> [i32; 2] {
    [0, 1].map(|i| {
        let sum = rest[i] + by[i];
        rest[i] = sum.fract();
        sum.trunc() as i32
    })
}

impl Stands {
    /// Where `touch` is in the window; none for the pointer's own moves.
    fn reach(&self, touch: Touch) -> Option<Reach> {
        let points = |part: [f32; 2]| [0, 1].map(|i| f64::from(part[i]) * self.size[i]);
        let (at, by) = match touch {
            Touch::Tap { at } => (at, None),
            Touch::Scroll { at, by } => (at, Some(points(by))),
            Touch::Move { .. } | Touch::Leave => return None,
        };
        let [x, y] = points(at);
        Some(Reach { at: [x, y + self.crop], by })
    }
}

impl Drop for Hand {
    fn drop(&mut self) {
        self.go.store(false, SeqCst);
    }
}

impl Mirror {
    /// The act, or `live` (the user is in the app), once a change.
    fn tell(&mut self, act: Value) {
        if act != self.act {
            self.line.told(act.to_string());
            self.act = act;
        }
    }
}

impl Mirrors {
    /// Whether a device watches `pane`: its page paints on, off screen.
    pub(crate) fn watch(&self, pane: PaneId) -> bool {
        self.0.iter().any(|mirror| mirror.pane == pane)
    }
}

impl Workspace {
    /// A device's offer to watch `pane`, checked: `reply` gets the answer once the encoder is up.
    pub(crate) fn mirror_start(
        &mut self,
        (task, pane, shown): (TaskId, PaneId, Mirrored),
        offer: Value,
        here: IpAddr,
        reply: Sender<Reply>,
        seal: impl FnOnce(Reply) -> Reply + Send + 'static,
    ) -> Result<(), &'static str> {
        if self.mirrors.0.iter().filter(|mirror| !mirror.line.ended()).count() >= MOST {
            return Err("too many mirrors are open");
        }
        if self.model.live == Some(pane) {
            return Err("in use on the Mac");
        }
        let (frame, seq) =
            self.mirrored(shown, pane, None).ok_or("the pane has painted nothing yet: show it once on the Mac")?;
        let line = wire::start(offer, here, PageFrame(frame), move |answer| {
            let _ = reply.send(seal(answer));
        })?;
        self.mirrors.0.push(Mirror {
            task,
            pane,
            here,
            line,
            seq,
            act: Value::Null,
            over: false,
            hand: None,
            stood: None,
        });
        // A page off show paints from now on (`Mirrors::watch`).
        self.web.paints(pane, self.web_seen(pane));
        Ok(())
    }

    /// Each mirror given its pane's newest paint and act; one no longer allowed or watched ends.
    pub(crate) fn mirrors_feed(&mut self) {
        if self.mirrors.0.is_empty() {
            return;
        }
        let grants = self.remote.grants();
        let mut mirrors = std::mem::take(&mut self.mirrors.0);
        // Their pages are hidden again, unless seen otherwise.
        let mut ended = Vec::new();
        mirrors.retain_mut(|mirror| {
            let reached = self.remote.on_address(mirror.here);
            let shown = self.model.remote_mirror_check(mirror.task, mirror.pane, grants).ok().filter(|_| reached);
            let Some(shown) = shown.filter(|_| !mirror.line.ended()) else {
                ended.push((mirror.pane, mirror.over));
                return false;
            };
            let touched = mirror.line.touched();
            let seen = self.mirrored(shown, mirror.pane, Some(mirror.seq));
            // The user is in the app: the device is told, and nothing captured meanwhile is sent, then or after.
            if self.model.live == Some(mirror.pane) {
                mirror.hand = None;
                mirror.seq = seen.map_or(mirror.seq, |(_, seq)| seq);
                mirror.tell(json!({ "live": true }));
                return true;
            }
            // Nothing of the page to show (another came, not painted yet): what the device touched is gone.
            let Some((frame, seq)) = seen else {
                mirror.hand = None;
                return true;
            };
            // A click elsewhere captures the pane while the user annotates: none reaches it.
            let touched = if self.model.annotated().is_none() {
                touched
            } else {
                mirror.hand = None;
                Vec::new()
            };
            match shown {
                Mirrored::Page => {
                    for (_, touch) in touched {
                        mirror.over = touch != Touch::Leave;
                        self.mirror_touch(mirror.pane, touch);
                    }
                }
                Mirrored::App { touch: true } => {
                    let app = self.app_stands(mirror.pane);
                    if app != mirror.stood.map(|(stood, _)| stood) {
                        mirror.hand = None;
                        mirror.stood = app.map(|app| (app, Instant::now()));
                    }
                    for (told, touch) in touched {
                        let Some((app, since)) = mirror.stood else { break };
                        let Some(reach) = app.reach(touch).filter(|_| told > since + Hand::SETTLE) else { continue };
                        if mirror.hand.is_none() {
                            mirror.hand = Hand::new(app);
                        }
                        if let Some(hand) = &mirror.hand {
                            let _ = hand.to.try_send((told, reach));
                        }
                    }
                }
                Mirrored::App { touch: false } => mirror.hand = None,
            }
            let act = self.mirror_act(mirror.pane, [frame.get_width(), frame.get_height()]);
            if seq != mirror.seq {
                mirror.seq = seq;
                mirror.line.frame(PageFrame(frame));
            }
            mirror.tell(act);
            true
        });
        self.mirrors.0 = mirrors;
        for (pane, over) in ended {
            // Another device's pointer may be there still.
            if over && !self.mirrors.0.iter().any(|mirror| mirror.pane == pane && mirror.over) {
                self.web.touch(pane, [0.; 2], Pointer::Leave);
            }
            self.web.paints(pane, self.web_seen(pane));
        }
    }

    /// Pane `pane`'s page or window as the user sees it, and what changes when it does (`Pages::seen`).
    fn mirrored(&self, shown: Mirrored, pane: PaneId, had: Option<Picture>) -> Option<(CVPixelBuffer, Picture)> {
        match shown {
            Mirrored::Page => self.web.seen(pane, had),
            // One held from before the user was in the app is `old`, until the stream sends another.
            Mirrored::App { .. } => {
                let app = self.hosted.get(&pane).filter(|app| !app.unstopped && !app.latest.old.load(Relaxed))?;
                app.numbered().map(|(frame, number)| (frame, (number, false)))
            }
        }
    }

    /// After every step: a touch on its way to an app goes no further once the user is in its pane, the
    /// device may no longer touch it, or its window changed.
    pub(crate) fn gate_hands(&mut self) {
        if self.mirrors.0.iter().all(|mirror| mirror.hand.is_none()) {
            return;
        }
        let may = self.model.remote_app_touch(self.remote.grants());
        for i in 0..self.mirrors.0.len() {
            let pane = self.mirrors.0[i].pane;
            let app = self.app_stands(pane).filter(|_| may && self.model.live != Some(pane));
            self.mirrors.0[i].hand.take_if(|hand| Some(hand.app) != app);
        }
    }

    fn app_stands(&self, pane: PaneId) -> Option<Stands> {
        let app = self.hosted.get(&pane)?;
        let shows = app.settled()?;
        Some(Stands { pid: app.pid, id: app.window_id, size: shows.size.into(), crop: shows.crop })
    }

    fn mirror_touch(&self, pane: PaneId, touch: Touch) {
        let (button, clicks) = (MouseButton::Left, 1);
        match touch {
            Touch::Tap { at } => {
                self.web.touch(pane, at, Pointer::Move(None));
                self.web.touch(pane, at, Pointer::Press { button, clicks });
                self.web.touch(pane, at, Pointer::Release { button, clicks });
            }
            Touch::Move { at } => self.web.touch(pane, at, Pointer::Move(None)),
            Touch::Leave => self.web.touch(pane, [0.; 2], Pointer::Leave),
            Touch::Scroll { at, by: [x, y] } => self.web.touch(pane, at, Pointer::Wheel { x, y }),
        }
    }

    /// The agent's act on `pane`, for `mirror.js`: its number, times, box, mark and whether it ended, and
    /// the size of the page (`pixels`) in the box's points. Null: none, or over.
    fn mirror_act(&self, pane: PaneId, pixels: [usize; 2]) -> Value {
        let scale = self.hosted.get(&pane).map_or_else(|| self.web.scale(pane), |app| app.shown_scale as f32);
        let act = self.model.acts.get(&pane).filter(|act| !act.over(now_ms())).map(|act| {
            // The task's own, as its cursor on the Mac; a failure's mark alone is red (`ghost::mark_layer`).
            let task = self.model.tasks.get(act.task);
            let own = theme::identity(task.and_then(|task| task.colour));
            let colour = crate::look::theme().light_on(own).0;
            let mark = if act.mark() == Mark::Cross { crate::look::theme().hex(theme::ERROR) } else { colour };
            json!({
                "id": act.id,
                "at": act.at,
                "used": act.used,
                "target": act.target.map(|r| [r.x, r.y, r.w, r.h]),
                "ended": act.ended.is_some(),
                "mark": act.mark().name(),
                "whole": act.kind.whole(),
                "words": act::words(act.kind),
                "colour": format!("#{colour:06x}"),
                "mark_colour": format!("#{mark:06x}"),
                "size": pixels.map(|side| side as f32 / scale),
            })
        });
        act.unwrap_or(Value::Null)
    }
}

/// The thread, its socket and its encoder.
mod wire {
    use std::io::{self, ErrorKind};
    use std::net::{IpAddr, SocketAddr, UdpSocket};
    use std::sync::mpsc::{Receiver, channel};
    use std::sync::{Arc, Mutex, MutexGuard};
    use std::thread;
    use std::time::{Duration, Instant};

    use core_foundation::base::TCFType;
    use ottospace_mac::h264::{Coded, Encoder};
    use ottospace_remote::server::Reply;
    use serde_json::Value;
    use str0m::change::SdpOffer;
    use str0m::channel::ChannelId;
    use str0m::format::Codec;
    use str0m::media::{MediaTime, Mid};
    use str0m::net::{Protocol, Receive};
    use str0m::rtp::Extension;
    use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig, RtcError};

    use super::{PageFrame, Touch, said, video_size};

    const FPS: i32 = 60;
    /// The High profile, as an SDP names it.
    const HIGH: &str = "profile-level-id=64";
    const BITS_A_SECOND: i32 = 20_000_000;
    /// The video's longer side at most, in pixels: what a headset decodes at full rate.
    const LONGEST: f64 = 2048.;
    /// A page gone still is sent again this often, this many times: each pass sharpens it.
    const AGAIN: Duration = Duration::from_millis(50);
    const PASSES: u8 = 6;
    /// The longest the loop sleeps (it looks whether it was let go), and waits for a device to connect.
    const LOOK: Duration = Duration::from_millis(500);
    const CONNECT: Duration = Duration::from_secs(15);

    /// Touches waiting for the app at most: past it they are dropped.
    const TOUCHES: usize = 64;
    /// One waiting longer (the app was busy) is dropped: the page it was meant for may be gone.
    const LATE: Duration = Duration::from_secs(1);

    /// What the thread has yet to take: the newest of each, so a slow one skips frames. And the
    /// device's touches, which the app has yet to.
    #[derive(Default)]
    struct Slot {
        frame: Option<PageFrame>,
        told: Option<String>,
        touched: Vec<(Instant, Touch)>,
    }

    /// The app's end. Dropped, the thread ends; the thread gone, `ended`: each sees the other by
    /// the slot's count.
    pub(super) struct Line {
        slot: Arc<Mutex<Slot>>,
        waker: Waker,
    }

    /// Wakes the loop from its socket's read, by a packet of one byte (no protocol's).
    struct Waker(UdpSocket, SocketAddr);

    impl Waker {
        fn wake(&self) {
            let _ = self.0.send_to(&[0], self.1);
        }
    }

    impl Line {
        pub(super) fn ended(&self) -> bool {
            Arc::strong_count(&self.slot) == 1
        }

        pub(super) fn frame(&self, frame: PageFrame) {
            lock(&self.slot).frame = Some(frame);
            self.waker.wake();
        }

        pub(super) fn touched(&self) -> Vec<(Instant, Touch)> {
            let touched = std::mem::take(&mut lock(&self.slot).touched);
            touched.into_iter().filter(|(at, touch)| at.elapsed() < LATE || *touch == Touch::Leave).collect()
        }

        pub(super) fn told(&self, told: String) {
            lock(&self.slot).told = Some(told);
            self.waker.wake();
        }
    }

    impl Slot {
        fn touch(&mut self, touch: Touch) {
            if let Some((at, last)) = self.touched.last_mut()
                && let Some(both) = last.with(touch)
            {
                // As old as its first. Onto one too late, only what is new.
                if at.elapsed() < LATE {
                    *last = both;
                } else {
                    (*last, *at) = (touch, Instant::now());
                }
            } else if self.touched.len() < TOUCHES {
                self.touched.push((Instant::now(), touch));
            }
        }
    }

    fn lock(slot: &Mutex<Slot>) -> MutexGuard<'_, Slot> {
        slot.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `offer` answered from a socket on `here`, on a thread (an encoder takes half a second to start).
    pub(super) fn start(
        offer: Value,
        here: IpAddr,
        first: PageFrame,
        answer: impl FnOnce(Reply) + Send + 'static,
    ) -> Result<Line, &'static str> {
        let open = || -> io::Result<_> {
            let (socket, waker) = (UdpSocket::bind((here, 0))?, UdpSocket::bind((here, 0))?);
            let at = socket.local_addr()?;
            // The app's own thread wakes by it: a wake that would wait is let go.
            waker.set_nonblocking(true)?;
            Ok((socket, Waker(waker.try_clone()?, at), Waker(waker, at)))
        };
        let (socket, waker, coded) = open().map_err(|_| "no socket for the video")?;
        let slot = Arc::new(Mutex::new(Slot::default()));
        let line = Line { slot: slot.clone(), waker };
        let run = move || match Sender::new(offer, socket, coded, first) {
            Ok((mut sender, said)) => {
                answer(Reply::Json(200, said));
                if let Err(err) = sender.run(&slot) {
                    eprintln!("mirror: ended: {err}");
                }
            }
            Err((status, why)) => answer(said(status, &why)),
        };
        thread::Builder::new().name("mirror".into()).spawn(run).map_err(|_| "no thread for the video")?;
        Ok(line)
    }

    fn size_of(frame: &PageFrame) -> (i32, i32) {
        let (wide, high) = video_size(frame.0.get_width(), frame.0.get_height(), LONGEST);
        (wide as i32, high as i32)
    }

    /// `offer` without the addresses in it: the device's is learnt from its first packet, so an
    /// offer sends nothing anywhere else.
    fn plain(mut offer: Value) -> Option<SdpOffer> {
        offer["sdp"] = unaddressed(offer["sdp"].as_str()?).into();
        serde_json::from_value(offer).ok()
    }

    fn unaddressed(sdp: &str) -> String {
        sdp.split_inclusive('\n').filter(|line| !line.starts_with("a=candidate:")).collect()
    }

    struct Sender {
        rtc: Rtc,
        socket: UdpSocket,
        here: SocketAddr,
        begun: Instant,
        waker: Arc<Waker>,
        encoder: Encoder,
        size: (i32, i32),
        /// The device takes the High profile.
        high: bool,
        /// When the last frame was encoded, in microseconds: the next is later.
        at: i64,
        coded: Receiver<Result<Coded, i32>>,
        /// The newest paint, when it is sent again and how many times more.
        last: PageFrame,
        again: Instant,
        passes: u8,
        /// A key frame is asked for.
        key: bool,
        connected: bool,
        video: Option<Mid>,
        channel: Option<ChannelId>,
        told: Option<String>,
    }

    fn encoder(
        size: (i32, i32),
        high: bool,
        waker: &Arc<Waker>,
    ) -> Result<(Encoder, Receiver<Result<Coded, i32>>), String> {
        let ((done, coded), waker) = (channel(), waker.clone());
        let sink = move |frame| {
            let _ = done.send(frame);
            waker.wake();
        };
        let encoder = Encoder::new(size.0, size.1, FPS, BITS_A_SECOND, high, sink);
        Ok((encoder.map_err(|status| format!("no video encoder ({status})"))?, coded))
    }

    impl Sender {
        /// The mirror and the answer to `offer`, or the refusal.
        fn new(offer: Value, socket: UdpSocket, waker: Waker, last: PageFrame) -> Result<(Self, Value), (u16, String)> {
            let offer = plain(offer).ok_or((400, "not a WebRTC offer".to_string()))?;
            let failed = |err: &dyn std::fmt::Display| (503, err.to_string());
            str0m::crypto::from_feature_flags().install_process_default();
            let begun = Instant::now();
            // The device shows each frame as it comes: no buffer against jitter. No bandwidth estimate:
            // its pacer, slowed while a page is still, holds the frames after by a second and more.
            let mut rtc = RtcConfig::new()
                .clear_codecs()
                .enable_h264(true)
                .set_extension(12, Extension::PlayoutDelay)
                .build(begun);
            let here = socket.local_addr().map_err(|e| failed(&e))?;
            rtc.add_local_candidate(Candidate::host(here, "udp").map_err(|e| failed(&e))?);
            let answer = rtc.sdp_api().accept_offer(offer).map_err(|e| (400, e.to_string()))?;
            // What `send_coded` sends: a device that takes no such video would show nothing.
            let formats = answer.to_sdp_string();
            if !formats.contains("packetization-mode=1") {
                return Err((422, "the device takes no H.264".into()));
            }
            let high = formats.lines().any(|line| line.contains("packetization-mode=1") && line.contains(HIGH));
            let answer = serde_json::to_value(&answer).map_err(|e| failed(&e))?;
            let (waker, size) = (Arc::new(waker), size_of(&last));
            let (encoder, coded) = encoder(size, high, &waker).map_err(|why| (503, why))?;
            let sender = Self {
                rtc,
                socket,
                here,
                begun,
                waker,
                encoder,
                size,
                high,
                at: 0,
                coded,
                last,
                again: begun,
                passes: PASSES,
                key: true,
                connected: false,
                video: None,
                channel: None,
                told: None,
            };
            Ok((sender, answer))
        }

        /// Until the device goes or the app lets go.
        fn run(&mut self, slot: &Arc<Mutex<Slot>>) -> Result<(), Box<dyn std::error::Error>> {
            let mut packet = vec![0; 2000];
            let opened = Instant::now();
            while Arc::strong_count(slot) > 1 && self.rtc.is_alive() && (self.connected || opened.elapsed() < CONNECT) {
                let until = match self.rtc.poll_output()? {
                    Output::Timeout(at) => at,
                    Output::Transmit(out) => {
                        // A packet the network refuses is a lost one: the device asks again.
                        let _ = self.socket.send_to(&out.contents, out.destination);
                        continue;
                    }
                    // Gone without a word, or closed.
                    Output::Event(
                        Event::IceConnectionStateChange(IceConnectionState::Disconnected) | Event::Closed,
                    ) => return Ok(()),
                    Output::Event(Event::ChannelData(data)) => {
                        if let Some(touch) = Touch::read(&data.data) {
                            lock(slot).touch(touch);
                            ottospace_mac::wake::post();
                        }
                        continue;
                    }
                    Output::Event(event) => {
                        self.heard(event);
                        continue;
                    }
                };
                let (frame, told) = {
                    let mut slot = lock(slot);
                    (slot.frame.take(), slot.told.take())
                };
                self.told = told.or(self.told.take());
                self.paint(frame)?;
                if self.send_coded()? || self.tell()? {
                    continue;
                }
                let still = self.connected && self.passes > 0;
                let until = if still { until.min(self.again) } else { until };
                let wait = until.saturating_duration_since(Instant::now()).min(LOOK);
                if wait.is_zero() {
                    self.rtc.handle_input(Input::Timeout(Instant::now()))?;
                    continue;
                }
                self.socket.set_read_timeout(Some(wait.max(Duration::from_micros(100))))?;
                self.receive(&mut packet)?;
            }
            Ok(())
        }

        fn heard(&mut self, event: Event) {
            match event {
                Event::Connected => self.connected = true,
                Event::MediaAdded(media) if media.kind.is_video() => self.video = self.video.or(Some(media.mid)),
                Event::KeyframeRequest(_) => self.key = true,
                Event::ChannelOpen(channel, _) => self.channel = Some(channel),
                _ => {}
            }
        }

        /// The next encoded frame sent, if one waits.
        fn send_coded(&mut self) -> Result<bool, Box<dyn std::error::Error>> {
            let (Some(video), Ok(frame)) = (self.video, self.coded.try_recv()) else { return Ok(false) };
            let frame = frame.map_err(|status| format!("the video encoder failed ({status})"))?;
            let Some(writer) = self.rtc.writer(video) else { return Ok(false) };
            let h264 = |p: &&str0m::format::PayloadParams| {
                let format = &p.spec().format;
                let high = format.profile_level_id.is_some_and(|id| id >> 16 == 0x64);
                p.spec().codec == Codec::H264 && format.packetization_mode == Some(1) && high == self.high
            };
            let Some(kind) = writer.payload_params().find(h264).map(|p| p.pt()) else { return Ok(false) };
            let at = MediaTime::from_micros(frame.begun.saturating_duration_since(self.begun).as_micros() as u64);
            let now = MediaTime::from_millis(0);
            writer.playout_delay(now, now).write(kind, frame.begun, at, frame.data)?;
            Ok(true)
        }

        /// What the app last told the device sent, once its channel is open.
        fn tell(&mut self) -> Result<bool, RtcError> {
            let Some(mut channel) = self.channel.and_then(|id| self.rtc.channel(id)) else { return Ok(false) };
            let Some(told) = &self.told else { return Ok(false) };
            // Kept while the channel is full.
            let taken = channel.write(false, told.as_bytes())?;
            if taken {
                self.told = None;
            }
            Ok(taken)
        }

        /// A `new` paint encoded; else the last again, for a key frame asked or to sharpen a still page.
        fn paint(&mut self, new: Option<PageFrame>) -> Result<(), String> {
            let came = new.is_some();
            if let Some(frame) = new {
                (self.last, self.passes) = (frame, PASSES);
            }
            let due = self.passes > 0 && Instant::now() >= self.again;
            if !self.connected || !(came || self.key || due) {
                return Ok(());
            }
            let size = size_of(&self.last);
            if size != self.size {
                (self.encoder, self.coded) = encoder(size, self.high, &self.waker)?;
                (self.size, self.key) = (size, true);
            }
            self.at = (self.begun.elapsed().as_micros() as i64).max(self.at + 1);
            // SAFETY: our copy of the page's paint, kept in `last`; nothing writes it.
            let taken = unsafe { self.encoder.encode(self.last.0.as_concrete_TypeRef() as *mut _, self.at, self.key) };
            if !taken {
                return Err("the video encoder refused a frame".into());
            }
            self.key = false;
            self.passes -= u8::from(!came && self.passes > 0);
            self.again = Instant::now() + AGAIN;
            Ok(())
        }

        fn receive(&mut self, packet: &mut [u8]) -> Result<(), Box<dyn std::error::Error>> {
            match self.socket.recv_from(packet) {
                Ok((1, _)) => {}
                Ok((n, source)) => {
                    // One of no protocol of ours, or not from the device, is a stray's: left.
                    if let Ok(contents) = packet[..n].try_into() {
                        let packet = Receive { proto: Protocol::Udp, source, destination: self.here, contents };
                        let input = Input::Receive(Instant::now(), packet);
                        if self.rtc.accepts(&input) {
                            self.rtc.handle_input(input)?;
                        }
                    }
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    self.rtc.handle_input(Input::Timeout(Instant::now()))?;
                }
                Err(e) => return Err(e.into()),
            }
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use serde_json::json;

        use super::*;

        /// Even sides, a large page's scaled to what a headset decodes, its shape kept.
        #[test]
        fn a_videos_size() {
            assert_eq!(video_size(1601, 1001, LONGEST), (1600, 1000));
            assert_eq!(video_size(4096, 2048, LONGEST), (2048, 1024));
            assert_eq!(video_size(1000, 4000, LONGEST), (512, 2048));
            assert_eq!(video_size(1, 1, LONGEST), (2, 2));
        }

        /// Moves in a row are the last, scrolls at one point their sum, a tap itself; past `TOUCHES`, dropped.
        #[test]
        fn a_devices_touches() {
            let at = [0.5, 0.25];
            let mut slot = Slot::default();
            let said = [
                r#"{"kind":"move","at":[0.1,0.1]}"#,
                r#"{"kind":"move","at":[0.5,0.25]}"#,
                r#"{"kind":"tap","at":[0.5,0.25]}"#,
                r#"{"kind":"scroll","at":[0.5,0.25],"by":[0,0.25]}"#,
                r#"{"kind":"scroll","at":[0.5,0.25],"by":[0,-0.5]}"#,
                r#"{"kind":"scroll","at":[0,0],"by":[0,1]}"#,
                r#"{"kind":"leave"}"#,
            ];
            said.iter().filter_map(|text| Touch::read(text.as_bytes())).for_each(|touch| slot.touch(touch));
            let kept: Vec<Touch> = slot.touched.iter().map(|(_, touch)| *touch).collect();
            let (one, other) = (Touch::Scroll { at, by: [0., -0.25] }, Touch::Scroll { at: [0., 0.], by: [0., 1.] });
            assert_eq!(kept, [Touch::Move { at }, Touch::Tap { at }, one, other, Touch::Leave]);
            // Merged with one too late, the new one stands alone, in time.
            slot.touch(one);
            slot.touched.last_mut().unwrap().0 -= LATE;
            slot.touch(one);
            assert!(matches!(slot.touched.last(), Some((told, last)) if told.elapsed() < LATE && *last == one));
            (0..100).for_each(|_| slot.touch(Touch::Tap { at }));
            assert_eq!(slot.touched.len(), TOUCHES);
            for not in [
                r#"{"kind":"tap","at":[1.5,0]}"#,
                r#"{"kind":"tap"}"#,
                r#"{"kind":"scroll","at":[0,0],"by":[0,1e9]}"#,
                "7",
            ] {
                assert_eq!(Touch::read(not.as_bytes()), None, "{not}");
            }
        }

        /// Its addresses go, hidden or not; what is no offer is refused.
        #[test]
        fn an_offers_addresses() {
            let sdp = "a=candidate:1 1 udp 1 4d2.local 5 typ host\r\na=candidate:2 1 udp 1 10.0.0.9 5 typ host\r\na=mid:0\r\n";
            assert_eq!(unaddressed(sdp), "a=mid:0\r\n");
            assert!(plain(json!({ "type": "offer" })).is_none());
            assert!(plain(json!([1])).is_none());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A touch's part of the picture in the window's points, under its cut title bar.
    #[test]
    fn a_touch_in_the_window() {
        let app = Stands { pid: 1, id: 2, size: [800., 400.], crop: 28. };
        let at = [0.5, 0.25];
        assert!(matches!(app.reach(Touch::Tap { at }), Some(Reach { at: [400., 128.], by: None })));
        let pulled = app.reach(Touch::Scroll { at, by: [0., -0.5] });
        assert!(matches!(pulled, Some(Reach { at: [400., 128.], by: Some([0., -200.]) })));
        assert!(app.reach(Touch::Move { at }).is_none() && app.reach(Touch::Leave).is_none());
    }

    /// A slow scroll moves once it comes to a point, either way.
    #[test]
    fn a_slow_scroll() {
        let mut rest = [0.; 2];
        let went = [[0., 0.4], [0., 0.4], [0., 0.4], [0., -1.4]].map(|by| whole(&mut rest, by));
        assert_eq!(went, [[0, 0], [0, 0], [0, 1], [0, -1]]);
    }
}
