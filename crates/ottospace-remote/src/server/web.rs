//! A task's web pane's page on this machine (`http://localhost:5173/`), for a device's browser: a
//! port of its own on the address the device reached, carrying each request to the page's server.
//! A port, not a path, so the page's own `/src/main.js` and its WebSocket work.
//!
//! The first visit is `/__ottospace/<key>/<path>`: it leaves the key as a cookie, which every
//! later request must bring. Only an open pane's page is carried: the shell is asked again as
//! requests come (`RECHECK`).

use std::io::{BufRead, Read};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::mpsc::RecvTimeoutError::{Disconnected, Timeout};

use super::*;

/// The most pages served at once; one more closes the oldest.
const MAX_PAGES: usize = 8;
/// The most connections to them all: a browser opens six to a page, and a dev server's sockets stay.
const MAX_PAGE_CONNECTIONS: usize = 64;
/// How long the shell's word that a pane still shows its page is good for.
const RECHECK: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long either end may take none of what it is sent before the connection ends.
const STALLED: Duration = Duration::from_secs(30);
/// The most bytes of a page's reply before its body.
const MAX_REPLY_HEAD: u64 = 64 << 10;
/// A first visit's path starts with it, then the key.
const ENTRY: &str = "/__ottospace/";

/// A page's server: `localhost`, 5173.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Target {
    host: String,
    port: u16,
}

pub(super) struct Served {
    /// The listener's address the device reached: gone, so is this.
    pub(super) under: SocketAddr,
    /// Where it is served.
    at: SocketAddr,
    task: u32,
    pane: u32,
    target: Target,
    key: String,
    checked: Instant,
    stop: Arc<AtomicBool>,
}

/// `http://localhost:5173/a` is its server and `/a`. `None`: not plain HTTP on this machine.
fn parse(url: &str) -> Option<(Target, &str)> {
    let rest = url.strip_prefix("http://")?;
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let (host, port) = match authority.rsplit_once(':') {
        // `[::1]`: its last colon is the address's.
        Some((host, port)) if !port.ends_with(']') => (host, port.parse().ok()?),
        _ => (authority, 80),
    };
    let target = Target { host: host.to_ascii_lowercase(), port };
    (!target.addrs().is_empty()).then_some((target, if path.is_empty() { "/" } else { path }))
}

impl Target {
    /// Where to connect, loopback alone: a name is never looked up. `localhost` may be either
    /// (Vite listens on `::1`).
    fn addrs(&self) -> Vec<SocketAddr> {
        let (v4, v6) = (IpAddr::from(Ipv4Addr::LOCALHOST), IpAddr::from(Ipv6Addr::LOCALHOST));
        let ips = match self.host.as_str() {
            "[::1]" => vec![v6],
            // In the order Chromium tries them: the same page as the pane's.
            host if host == "localhost" || host.ends_with(".localhost") => vec![v6, v4],
            host => host.parse::<Ipv4Addr>().ok().filter(Ipv4Addr::is_loopback).map(IpAddr::from).into_iter().collect(),
        };
        ips.into_iter().map(|ip| SocketAddr::new(ip, self.port)).collect()
    }

    fn authority(&self) -> String {
        match self.port {
            80 => self.host.clone(),
            port => format!("{}:{port}", self.host),
        }
    }
}

/// Serves `pane`'s page to a device that reached `local` (`under`, as bound). `{"port": 52011,
/// "path": "/__ottospace/<key>/"}`: the device opens it on the host it already has. `gone`: that
/// listener's address was dropped.
pub(super) fn open(
    task: u32,
    pane: u32,
    under: SocketAddr,
    local: SocketAddr,
    gone: &AtomicBool,
    shared: &Arc<Shared>,
) -> Vec<u8> {
    let revoked = shared.revoked.load(SeqCst);
    let body = match shared.ask(Ask::WebPage { task, pane }) {
        Some(Reply::Json(200, body)) => body,
        Some(Reply::Json(status, body)) => return http::response(status, &body.to_string()),
        _ => return http::error(503),
    };
    let Some((target, path)) = body["url"].as_str().and_then(parse) else {
        return said(422, "only an http:// page on this machine is served");
    };
    let Some(key) = body["key"].as_str().filter(|key| !key.is_empty()) else { return http::error(503) };
    let reply = |port: u16, key: &str| {
        http::response(200, &json!({ "port": port, "path": format!("{ENTRY}{key}{path}") }).to_string())
    };
    let mut pages = shared.pages.lock().unwrap_or_else(|e| e.into_inner());
    // Under the lock `close` takes: none is opened after it, nor on a word from before `revoke`.
    if shared.stop.load(SeqCst) || gone.load(SeqCst) || shared.revoked.load(SeqCst) != revoked {
        return http::error(503);
    }
    let same = |page: &Served| {
        (page.task, page.pane, page.under, page.at.ip()) == (task, pane, under, local.ip()) && page.target == target
    };
    if let Some(at) = pages.iter().position(same) {
        // The newest again: the last to make room.
        let mut page = pages.remove(at);
        page.checked = Instant::now();
        let said = reply(page.at.port(), &page.key);
        pages.push(page);
        return said;
    }
    let mut at = local;
    at.set_port(0);
    let bound = TcpListener::bind(at).and_then(|listener| {
        listener.set_nonblocking(true)?;
        Ok((listener.local_addr()?, listener))
    });
    let Ok((at, listener)) = bound else { return http::error(503) };
    let stop = Arc::new(AtomicBool::new(false));
    if pages.len() >= MAX_PAGES {
        let oldest = pages.remove(0);
        end(&oldest, shared);
    }
    let made = Served { under, at, task, pane, target, key: key.into(), checked: Instant::now(), stop: stop.clone() };
    pages.push(made);
    let shared = shared.clone();
    thread::spawn(move || accept(listener, at, shared, stop));
    reply(at.port(), key)
}

/// Every page stops, one the shell has just allowed too.
pub(super) fn revoke(shared: &Shared) {
    shared.revoked.fetch_add(1, SeqCst);
    close(shared, |_| true);
}

/// The pages `which` says stop, their connections closed, to the device and to their servers.
pub(super) fn close(shared: &Shared, which: impl Fn(&Served) -> bool) {
    let mut pages = shared.pages.lock().unwrap_or_else(|e| e.into_inner());
    pages.retain(|page| {
        let ends = which(page);
        if ends {
            end(page, shared);
        }
        !ends
    });
}

fn end(page: &Served, shared: &Shared) {
    page.stop.store(true, SeqCst);
    for (_, at, stream) in shared.open.lock().unwrap_or_else(|e| e.into_inner()).iter() {
        if *at == page.at {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

fn accept(listener: TcpListener, at: SocketAddr, shared: Arc<Shared>, stop: Arc<AtomicBool>) {
    while !shared.stop.load(SeqCst) && !stop.load(SeqCst) {
        let Ok((stream, _)) = listener.accept() else {
            thread::sleep(Duration::from_millis(50));
            continue;
        };
        if shared.page_connections.fetch_add(1, SeqCst) >= MAX_PAGE_CONNECTIONS {
            shared.page_connections.fetch_sub(1, SeqCst);
            let _ = (&stream).write_all(&http::error(503));
            continue;
        }
        let number = shared.opened.fetch_add(1, SeqCst);
        keep(&stream, number, at, &shared);
        let shared = shared.clone();
        thread::spawn(move || {
            let _ = stream.set_nonblocking(false);
            probed(&stream);
            serve(stream, number, at, &shared);
            shared.open.lock().unwrap_or_else(|e| e.into_inner()).retain(|(n, _, _)| *n != number);
            shared.page_connections.fetch_sub(1, SeqCst);
        });
    }
}

/// `stream` closed with its page (`end`), under its connection's `number`.
fn keep(stream: &TcpStream, number: u64, at: SocketAddr, shared: &Shared) {
    if let Ok(kept) = stream.try_clone() {
        shared.open.lock().unwrap_or_else(|e| e.into_inner()).push((number, at, kept));
    }
}

/// Nothing serves a page on Windows yet.
#[cfg(not(unix))]
fn probed(_: &TcpStream) {}

#[cfg(target_vendor = "apple")]
const IDLE: libc::c_int = libc::TCP_KEEPALIVE;
#[cfg(all(unix, not(target_vendor = "apple")))]
const IDLE: libc::c_int = libc::TCP_KEEPIDLE;

/// The system asks a device silent for half a minute whether it is there, and lets one that does
/// not answer go: a headset asleep closes nothing, and its page's sockets would hold their places.
#[cfg(unix)]
fn probed(stream: &TcpStream) {
    use std::os::fd::AsRawFd;
    let options = [
        (libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1),
        (libc::IPPROTO_TCP, IDLE, 30),
        (libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, 10),
        (libc::IPPROTO_TCP, libc::TCP_KEEPCNT, 2),
    ];
    for (level, name, value) in options {
        let size = size_of_val(&value) as libc::socklen_t;
        // SAFETY: our open socket, and an int it only reads, of the size told.
        unsafe { libc::setsockopt(stream.as_raw_fd(), level, name, (&raw const value).cast(), size) };
    }
}

/// One request to the page served at `at`, carried to its server and its reply back; a WebSocket
/// for as long as both ends hold it.
fn serve(stream: TcpStream, number: u64, at: SocketAddr, shared: &Shared) {
    let Ok(out) = stream.try_clone() else { return };
    let mut reader = BufReader::new(Timed { stream, until: Some(Instant::now() + READ_TIMEOUT) });
    let refuse = |status: u16| drop(write_reply(&out, &http::error(status)));
    let request = match http::head(&mut reader) {
        Ok(request) => request,
        Err(status) => return refuse(status),
    };
    // No browser sends one over HTTP/1.1, and its end would have to be read for.
    if request.header("transfer-encoding").is_some() {
        return refuse(400);
    }
    let page = |pages: &[Served]| pages.iter().find(|p| p.at == at).map(|p| (p.target.clone(), p.key.clone()));
    let Some((target, key)) = page(&shared.pages.lock().unwrap_or_else(|e| e.into_inner())) else { return refuse(404) };
    let cookie = format!("ottospace_page_{}", at.port());
    if let Some(path) = entered(&request.target, &key) {
        // `Lax`: another site's page brings no key with a request it makes here.
        let reply = format!(
            "HTTP/1.1 302 Found\r\nLocation: {path}\r\nSet-Cookie: {cookie}={key}; Path=/; HttpOnly; SameSite=Lax\r\n\
             Referrer-Policy: no-referrer\r\nCache-Control: no-store\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        return drop(write_reply(&out, reply.as_bytes()));
    }
    // Another site's page, or one served on another port here (`SameSite` is by host): no writes.
    let foreign = request.header("origin").is_some_and(|origin| Some(origin) != ours(&request).as_deref());
    let safe = matches!(request.method.as_str(), "GET" | "HEAD" | "OPTIONS") && request.header("upgrade").is_none();
    if foreign && !safe {
        return refuse(403);
    }
    let brought = cookies(&request).any(|(name, value)| name == cookie && same(value.as_bytes(), key.as_bytes()));
    if !brought {
        return refuse(403);
    }
    if let Err(status) = still_open(at, shared) {
        return refuse(status);
    }
    let connect = |addr: &SocketAddr| TcpStream::connect_timeout(addr, CONNECT_TIMEOUT).ok();
    let Some(server) = target.addrs().iter().find_map(connect) else { return refuse(502) };
    // Kept, then looked: a page closed since takes the server's end too, or is seen gone here.
    keep(&server, number, at, shared);
    if page(&shared.pages.lock().unwrap_or_else(|e| e.into_inner())).is_none() {
        return refuse(404);
    }
    if write_reply(&server, &carried(&request, &target)).is_err() {
        return refuse(502);
    }
    reader.get_mut().until = None;
    let _ = reader.get_ref().stream.set_read_timeout(None);
    let _ = out.set_write_timeout(Some(STALLED));
    let _ = server.set_write_timeout(Some(STALLED));
    let (Ok(mut to_server), Ok(ends)) = (server.try_clone(), out.try_clone()) else { return refuse(502) };
    // This request's body alone, then a socket's messages once its server made it one: a second
    // request would go unchecked.
    let (switched, socket) = channel::<()>();
    let upgrade = request.header("upgrade").is_some();
    let length = request.header("content-length").and_then(|n| n.parse().ok()).unwrap_or(0);
    let sending = thread::spawn(move || {
        if io::copy(&mut (&mut reader).take(length), &mut to_server).is_ok_and(|sent| sent == length) {
            // Read on, whatever its server does: its end is how the device going is seen.
            let more = reader.fill_buf().is_ok_and(|more| !more.is_empty());
            let made = if more && upgrade { socket.recv_timeout(STALLED) } else { Err(Disconnected) };
            let _ = match made {
                Ok(()) => io::copy(&mut reader, &mut to_server),
                Err(Disconnected) => io::copy(&mut reader, &mut io::sink()),
                Err(Timeout) => Ok(0),
            };
        }
        // The device is gone: a browser never ends its side alone.
        let _ = to_server.shutdown(std::net::Shutdown::Both);
    });
    let mut from_server = BufReader::new(server);
    let _ = reply_head(&mut from_server, &target)
        .and_then(|(head, made)| {
            if made {
                let _ = switched.send(());
            }
            drop(switched);
            (&out).write_all(&head)
        })
        .and_then(|()| io::copy(&mut from_server, &mut &out));
    let _ = ends.shutdown(std::net::Shutdown::Both);
    let _ = sending.join();
}

/// The page still shows in its pane, or the status that refuses. Asked of the shell when its last
/// word is old; no: the port closes.
fn still_open(at: SocketAddr, shared: &Shared) -> Result<(), u16> {
    let (task, pane, target) = {
        let pages = shared.pages.lock().unwrap_or_else(|e| e.into_inner());
        let Some(page) = pages.iter().find(|page| page.at == at) else { return Err(404) };
        if page.checked.elapsed() < RECHECK {
            return Ok(());
        }
        (page.task, page.pane, page.target.clone())
    };
    match shared.ask(Ask::WebPage { task, pane }) {
        Some(Reply::Json(200, body)) if body["url"].as_str().and_then(parse).is_some_and(|(now, _)| now == target) => {
            let mut pages = shared.pages.lock().unwrap_or_else(|e| e.into_inner());
            pages.iter_mut().filter(|page| page.at == at).for_each(|page| page.checked = Instant::now());
            Ok(())
        }
        // A busy shell: the next request asks again.
        None => Err(503),
        Some(_) => {
            // This connection too: its refusal may not arrive.
            close(shared, |page| page.at == at);
            Err(404)
        }
    }
}

/// `/__ottospace/<key>/a?b` with the page's key: `/a?b`. One leading slash: `//host/` is another site.
fn entered(target: &str, key: &str) -> Option<String> {
    let rest = target.strip_prefix(ENTRY)?;
    let (given, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    same(given.as_bytes(), key.as_bytes()).then(|| format!("/{}", path.trim_start_matches(['/', '\\'])))
}

/// This port as the device's browser names it.
fn ours(request: &http::Request) -> Option<String> {
    request.header("host").map(|host| format!("http://{host}"))
}

fn cookies(request: &http::Request) -> impl Iterator<Item = (&str, &str)> {
    let all = request.headers.iter().filter(|(name, _)| name == "cookie").flat_map(|(_, value)| value.split(';'));
    all.filter_map(|pair| pair.trim().split_once('='))
}

/// The request as its server would get it from a browser here: `Host`, `Origin` and `Referer` its
/// own (dev servers refuse another), no key, one request a connection.
fn carried(request: &http::Request, target: &Target) -> Vec<u8> {
    let own = format!("http://{}", target.authority());
    let ours = ours(request);
    let mut head = format!("{} {} HTTP/1.1\r\nhost: {}\r\n", request.method, request.target, target.authority());
    for (name, value) in &request.headers {
        let value = match name.as_str() {
            "host" | "connection" | "keep-alive" | "proxy-connection" | "cookie" => continue,
            "origin" | "referer" => match ours.as_ref().and_then(|ours| value.strip_prefix(ours.as_str())) {
                Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("{own}{rest}"),
                _ => value.clone(),
            },
            _ => value.clone(),
        };
        head += &format!("{name}: {value}\r\n");
    }
    let kept: Vec<String> = cookies(request)
        .filter(|(name, _)| !name.starts_with("ottospace_page_"))
        .map(|(name, value)| format!("{name}={value}"))
        .collect();
    if !kept.is_empty() {
        head += &format!("cookie: {}\r\n", kept.join("; "));
    }
    head +=
        if request.header("upgrade").is_some() { "connection: Upgrade\r\n\r\n" } else { "connection: close\r\n\r\n" };
    head.into_bytes()
}

/// A reply's lines and headers (interim ones too), a redirect to its own server made one to its
/// path: the device has no `localhost:5173`. The connection ends with it, unless it is a socket's (`true`).
fn reply_head(from: &mut impl BufRead, target: &Target) -> io::Result<(Vec<u8>, bool)> {
    let own = format!("http://{}", target.authority());
    let (mut head, mut from) = (Vec::new(), from.take(MAX_REPLY_HEAD));
    let mut line = || -> io::Result<Vec<u8>> {
        let mut line = Vec::new();
        match from.read_until(b'\n', &mut line)? {
            0 => Err(io::ErrorKind::UnexpectedEof.into()),
            _ => Ok(line),
        }
    };
    loop {
        let first = line()?;
        let code = String::from_utf8_lossy(&first).split(' ').nth(1).and_then(|code| code.trim().parse::<u16>().ok());
        head.extend(&first);
        let last = !matches!(code, Some(100 | 102..=199));
        loop {
            let line = line()?;
            if line == b"\r\n" || line == b"\n" {
                break;
            }
            let text = String::from_utf8_lossy(&line);
            let (name, value) = text.split_once(':').unwrap_or((&text, ""));
            let path = value.trim().strip_prefix(own.as_str()).filter(|rest| rest.is_empty() || rest.starts_with('/'));
            match (name.to_ascii_lowercase().as_str(), path) {
                ("location", Some(path)) => {
                    head.extend(format!("Location: /{}\r\n", path.trim_start_matches('/')).bytes());
                }
                ("connection" | "keep-alive", _) if code != Some(101) => {}
                _ => head.extend(&line),
            }
        }
        if last && code != Some(101) {
            head.extend(b"Connection: close\r\n");
        }
        head.extend(b"\r\n");
        if last {
            return Ok((head, code == Some(101)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(url: &str) -> Option<(String, u16, String)> {
        parse(url).map(|(t, path)| (t.host, t.port, path.to_string()))
    }

    #[test]
    fn only_plain_http_on_this_machine_is_served() {
        assert_eq!(target("http://localhost:5173/a/b"), Some(("localhost".into(), 5173, "/a/b".into())));
        assert_eq!(target("http://127.0.0.1"), Some(("127.0.0.1".into(), 80, "/".into())));
        assert_eq!(target("http://[::1]:80/"), Some(("[::1]".into(), 80, "/".into())));
        assert_eq!(target("http://[::1]/"), Some(("[::1]".into(), 80, "/".into())));
        for other in
            ["https://localhost:5173/", "http://10.0.0.5/", "http://localhost.made.up/", "http://0.0.0.0/", "x"]
        {
            assert_eq!(target(other), None, "{other}");
        }
    }

    #[test]
    fn localhost_is_tried_as_chromium_does() {
        let (target, _) = parse("http://localhost:5173/").unwrap();
        assert_eq!(target.addrs(), ["[::1]:5173".parse().unwrap(), "127.0.0.1:5173".parse().unwrap()]);
    }

    #[cfg(unix)]
    #[test]
    fn a_silent_device_is_probed() {
        use std::os::fd::AsRawFd;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let set = |level, name| {
            let (mut value, mut size) = (0i32, 4);
            // SAFETY: our open socket, and an int of the size told to write to.
            unsafe { libc::getsockopt(stream.as_raw_fd(), level, name, (&raw mut value).cast(), &mut size) };
            value
        };
        assert_eq!(set(libc::SOL_SOCKET, libc::SO_KEEPALIVE), 0);
        probed(&stream);
        assert_ne!(set(libc::SOL_SOCKET, libc::SO_KEEPALIVE), 0);
        assert_eq!(
            [IDLE, libc::TCP_KEEPINTVL, libc::TCP_KEEPCNT].map(|name| set(libc::IPPROTO_TCP, name)),
            [30, 10, 2]
        );
    }

    #[test]
    fn a_first_visit_goes_to_the_pages_path_and_no_other_site() {
        assert_eq!(entered("/__ottospace/k1/a?b=1", "k1").as_deref(), Some("/a?b=1"));
        assert_eq!(entered("/__ottospace/k1", "k1").as_deref(), Some("/"));
        assert_eq!(entered("/__ottospace/k1//evil.example/", "k1").as_deref(), Some("/evil.example/"));
        assert_eq!(entered("/__ottospace/k1/\\evil.example/", "k1").as_deref(), Some("/evil.example/"));
        assert_eq!(entered("/__ottospace/k2/", "k1"), None);
        assert_eq!(entered("/a", "k1"), None);
    }

    #[test]
    fn a_request_is_carried_as_its_servers_own_without_the_key() {
        let head = "GET /a HTTP/1.1\r\nHost: 10.0.0.2:5000\r\nOrigin: http://10.0.0.2:5000\r\n\
                    Referer: http://10.0.0.2:50001/x\r\nCookie: a=1; ottospace_page_5000=k1; b=2\r\n\
                    Connection: keep-alive, Upgrade\r\nUpgrade: websocket\r\n\r\n";
        let request = http::head(&mut head.as_bytes()).unwrap();
        let (target, _) = parse("http://localhost:5173/").unwrap();
        assert_eq!(
            String::from_utf8(carried(&request, &target)).unwrap(),
            "GET /a HTTP/1.1\r\nhost: localhost:5173\r\norigin: http://localhost:5173\r\n\
             referer: http://10.0.0.2:50001/x\r\nupgrade: websocket\r\ncookie: a=1; b=2\r\nconnection: Upgrade\r\n\r\n"
        );
    }

    #[test]
    fn a_redirect_to_its_own_server_is_to_its_path() {
        let (target, _) = parse("http://localhost:5173/").unwrap();
        let head = |location: &str| {
            let reply = format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\n\r\nbody");
            String::from_utf8(reply_head(&mut reply.as_bytes(), &target).unwrap().0).unwrap()
        };
        let found = |to: &str| format!("HTTP/1.1 302 Found\r\nLocation: {to}\r\nConnection: close\r\n\r\n");
        assert_eq!(head("http://localhost:5173/login"), found("/login"));
        assert_eq!(head("http://localhost:51730/x"), found("http://localhost:51730/x"));
    }

    /// Its browser would send a next request down a kept connection, unchecked.
    #[test]
    fn a_reply_ends_its_connection_after_interim_ones_a_sockets_stays() {
        let (target, _) = parse("http://localhost:5173/").unwrap();
        let head = |reply: &str| String::from_utf8(reply_head(&mut reply.as_bytes(), &target).unwrap().0).unwrap();
        let hints = "HTTP/1.1 103 Early Hints\r\nLink: </a.css>\r\n\r\n";
        assert_eq!(
            head(&format!("{hints}HTTP/1.1 200 OK\r\nConnection: keep-alive\r\nKeep-Alive: timeout=5\r\n\r\nbody")),
            format!("{hints}HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
        );
        let socket = "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\n\r\n";
        assert_eq!(head(socket), socket);
    }
}
