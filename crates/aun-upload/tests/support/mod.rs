//! A small stand-in for the videos API behind a bad line: it limits the speed, adds a delay, cuts
//! connections and stops answering. HTTP/1.1 on the loopback interface only.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// What an answer does instead of the usual one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// Answers with this status.
    Status(u16),
    /// Does the work, then the connection breaks before the answer.
    LoseAnswer,
    /// Does the work, then finds only this many bytes without a gap, and says so.
    Gap(usize),
    /// The same, but the answer still counts what is behind the gap.
    HiddenGap(usize),
}

#[derive(Default)]
pub struct Host {
    /// Keeps the bytes of a piece whose connection broke (the new server); today's drops them.
    pub keeps_partial: bool,
    /// Bytes per second over all connections; 0 is unlimited.
    pub rate: AtomicU64,
    pub delay_ms: AtomicU64,
    /// Once: this long after the last byte of a file it is handed over, and only then there and answered.
    pub hand_over_ms: AtomicU64,
    /// No connection gets through while set.
    pub down: AtomicBool,
    /// Connections open when this grows neither read nor answer any more; new ones work.
    deaf_before: AtomicUsize,
    pub stored: Mutex<Vec<u8>>,
    pub size: AtomicU64,
    /// Every body byte of a PATCH that crossed the line.
    pub crossed: AtomicU64,
    pub pieces: Mutex<Vec<u64>>,
    pub breaks: AtomicUsize,
    pub initiates: AtomicUsize,
    pub creates: AtomicUsize,
    pub resumes: AtomicUsize,
    pub heads: AtomicUsize,
    pub completes: AtomicUsize,
    /// The last day the server names.
    pub finish_by: Mutex<Option<&'static str>>,
    pub connections: AtomicUsize,
    /// `(method, path part, fault)`: each is used once, in order.
    pub faults: Mutex<Vec<(&'static str, &'static str, Fault)>>,
    /// The token the host takes; empty takes any.
    pub token: Mutex<String>,
    pub receiving: AtomicUsize,
    pub most_receiving: AtomicUsize,
    /// Grows with every HEAD: a piece begun before it is over, as at the new server.
    asked: AtomicUsize,
    next_free: Mutex<Option<Instant>>,
    cut: Mutex<CancellationToken>,
}

impl Host {
    pub fn new(keeps_partial: bool, rate: u64, delay: Duration) -> Arc<Self> {
        let host = Self {
            keeps_partial,
            ..Default::default()
        };
        host.rate.store(rate, Ordering::SeqCst);
        host.delay_ms.store(delay.as_millis() as u64, Ordering::SeqCst);
        Arc::new(host)
    }

    /// Serves until the runtime ends; returns the base URL.
    pub async fn serve(self: &Arc<Self>) -> String {
        let socket = TcpSocket::new_v4().unwrap();
        // Little room in the kernel, so that bytes wait on the sender's side as on a real line
        socket.set_recv_buffer_size(16 * 1024).unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        let listener = socket.listen(64).unwrap();
        let host = self.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                if host.down.load(Ordering::SeqCst) {
                    continue; // dropped: the connection ends at once
                }
                let host = host.clone();
                let number = host.connections.fetch_add(1, Ordering::SeqCst) + 1;
                let cut = host.cut.lock().unwrap().clone();
                tokio::spawn(async move {
                    tokio::select! {
                        () = cut.cancelled() => {}
                        _ = host.connection(stream, number) => {}
                    }
                });
            }
        });
        url
    }

    /// Breaks every open connection.
    pub fn cut(&self) {
        self.breaks.fetch_add(1, Ordering::SeqCst);
        let old = std::mem::take(&mut *self.cut.lock().unwrap());
        old.cancel();
    }

    /// Every connection open now stays open and is dead.
    pub fn go_deaf(&self) {
        self.deaf_before
            .store(self.connections.load(Ordering::SeqCst), Ordering::SeqCst);
    }

    pub fn set_down(&self, down: bool) {
        self.down.store(down, Ordering::SeqCst);
        if down {
            self.cut();
        }
    }

    pub fn fault(&self, method: &'static str, path: &'static str, fault: Fault) {
        self.faults.lock().unwrap().push((method, path, fault));
    }

    pub fn len(&self) -> u64 {
        self.stored.lock().unwrap().len() as u64
    }

    /// Only the first `kept` bytes are there without a gap; a piece under way breaks.
    pub fn lose_after(&self, kept: usize) {
        let mut stored = self.stored.lock().unwrap();
        self.asked.fetch_add(1, Ordering::SeqCst);
        stored.truncate(kept);
    }

    async fn deaf(&self, number: usize) {
        while number > self.deaf_before.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn line(&self, bytes: usize) {
        let rate = self.rate.load(Ordering::SeqCst);
        if rate == 0 {
            return;
        }
        let until = {
            let mut next = self.next_free.lock().unwrap();
            let now = Instant::now();
            // A sleep that took too long is made up for within a piece
            let idle = now - Duration::from_millis(50);
            let at = next.filter(|t| *t > idle).unwrap_or(now)
                + Duration::from_secs_f64(bytes as f64 / rate as f64);
            *next = Some(at);
            at
        };
        tokio::time::sleep_until(until).await;
    }

    async fn connection(self: &Arc<Self>, stream: TcpStream, number: usize) -> std::io::Result<()> {
        let requests = std::pin::pin!(self.requests(stream)); // outlives the select: the socket stays open
        let mut requests = requests;
        tokio::select! {
            r = &mut requests => r,
            () = self.deaf(number) => std::future::pending().await,
        }
    }

    async fn requests(self: &Arc<Self>, mut stream: TcpStream) -> std::io::Result<()> {
        let mut buf = Vec::new();
        loop {
            let head_end = loop {
                if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break i + 4;
                }
                let mut chunk = [0; 4096];
                let n = stream.read(&mut chunk).await?;
                if n == 0 {
                    return Ok(());
                }
                buf.extend_from_slice(&chunk[..n]);
            };
            let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
            let rest = buf.split_off(head_end);
            buf.clear();
            let mut first = head.lines().next().unwrap_or_default().split(' ');
            let method = first.next().unwrap_or_default().to_owned();
            let path = first.next().unwrap_or_default().to_owned();
            let field = |name: &str| {
                head.lines().skip(1).find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case(name).then(|| v.trim().to_owned())
                })
            };
            let number = |name: &str| field(name).and_then(|v| v.parse::<u64>().ok());
            let length = number("content-length").unwrap_or(0);
            tokio::time::sleep(Duration::from_millis(self.delay_ms.load(Ordering::SeqCst))).await;

            let token = self.token.lock().unwrap().clone();
            let known = token.is_empty() || field("authorization") == Some(format!("Bearer {token}"));
            let offset = number("upload-offset").unwrap_or(0);
            let patch = method == "PATCH";
            // Before the offset is compared, so that bytes lost in between are noticed
            let begun = self.asked.load(Ordering::SeqCst);
            let takes = patch && known && offset == self.len();
            let answer = {
                let _receiving = patch.then(|| Receiving::new(self));
                let taken = self
                    .body(
                        &mut stream,
                        rest,
                        length,
                        patch.then_some(begun),
                        takes.then_some(offset),
                    )
                    .await?;
                if patch && known && !taken {
                    Self::answer(409, &[("Upload-Offset", self.len().to_string())], "{}")
                } else if known {
                    self.handle(&method, &path, number("upload-length"))
                } else {
                    Self::answer(401, &[], "{}")
                }
            };
            let fault = {
                let mut faults = self.faults.lock().unwrap();
                faults
                    .iter()
                    .position(|(m, p, _)| *m == method && path.contains(p))
                    .map(|i| faults.remove(i).2)
            };
            let answer = match fault {
                Some(Fault::LoseAnswer) => return Ok(()),
                Some(Fault::Status(s)) => Self::answer(s, &[], "{}"),
                Some(Fault::Gap(kept)) => {
                    self.lose_after(kept);
                    Self::answer(204, &[("Upload-Offset", self.len().to_string())], "")
                }
                Some(Fault::HiddenGap(kept)) => {
                    self.lose_after(kept);
                    answer
                }
                None => answer,
            };
            stream.write_all(answer.as_bytes()).await?;
        }
    }

    /// Whether the piece was taken. Two may come for the same place (one of them from a client that has
    /// gone): the offset is compared again with every write, as a server does, and one of them loses.
    async fn body(
        &self,
        stream: &mut TcpStream,
        rest: Vec<u8>,
        length: u64,
        patch: Option<usize>,
        takes: Option<u64>,
    ) -> std::io::Result<bool> {
        if patch.is_some() {
            // Time between pieces is lost for good: the line does not make up for it
            let mut next = self.next_free.lock().unwrap();
            let now = Instant::now();
            *next = Some(next.map_or(now, |t| t.max(now)));
        }
        let mut left = length as usize;
        let mut piece = Vec::new();
        let mut at = takes; // where the next byte goes; none once it is not taken
        let mut part = rest;
        loop {
            part.truncate(left);
            left -= part.len();
            if let Some(begun) = patch {
                let mut stored = self.stored.lock().unwrap();
                if self.asked.load(Ordering::SeqCst) != begun {
                    // The client is elsewhere by now; what the kernel still held is not read
                    return Err(std::io::ErrorKind::ConnectionAborted.into());
                }
                self.crossed.fetch_add(part.len() as u64, Ordering::SeqCst);
                at = at.filter(|at| !self.keeps_partial || *at == stored.len() as u64);
                if let Some(at) = at.as_mut().filter(|_| self.keeps_partial) {
                    stored.extend_from_slice(&part);
                    *at += part.len() as u64;
                } else {
                    piece.extend_from_slice(&part);
                }
            }
            self.line(part.len()).await;
            if left == 0 {
                break;
            }
            part = vec![0; left.min(4096)];
            let n = stream.read(&mut part).await?;
            if n == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            part.truncate(n);
        }
        if takes.is_some_and(|from| from + length == self.size.load(Ordering::SeqCst)) {
            tokio::time::sleep(Duration::from_millis(self.hand_over_ms.swap(0, Ordering::SeqCst))).await;
        }
        let mut stored = self.stored.lock().unwrap();
        let taken = at.is_some_and(|at| at == stored.len() as u64);
        if taken {
            if !self.keeps_partial {
                stored.extend_from_slice(&piece);
            }
            self.pieces.lock().unwrap().push(length);
        }
        Ok(taken)
    }

    fn handle(&self, method: &str, path: &str, length: Option<u64>) -> String {
        let finish_by = (*self.finish_by.lock().unwrap())
            .map(|day| format!(r#""finishBy":"{day}","#))
            .unwrap_or_default();
        let session = |upload: Option<&str>| {
            let id = upload
                .map(|u| format!(r#""tusUploadId":"{u}","#))
                .unwrap_or_default();
            format!(
                r#"{{"success":true,"result":{{"videoId":"v1","tusSessionId":"s1",{id}{finish_by}"expiresAt":"2099-01-01T00:00:00Z","chunkSize":67108864,"resumable":true,"videoMetadata":{{"title":"t","uploadStatus":"uploading"}}}}}}"#
            )
        };
        match method {
            "POST" if path.ends_with("/upload/initiate") => {
                self.initiates.fetch_add(1, Ordering::SeqCst);
                Self::answer(200, &[], &session(None))
            }
            "GET" if path.ends_with("/v1/upload-status") => Self::answer(
                200,
                &[],
                &format!(
                    r#"{{"success":true,"result":{{"videoId":"v1",{finish_by}"status":"uploading","message":"m","metadata":{{}},"timestamps":{{}}}}}}"#
                ),
            ),
            "GET" if path.contains("/upload/resume/") => {
                self.resumes.fetch_add(1, Ordering::SeqCst);
                let size = self.size.load(Ordering::SeqCst);
                if size > 0 && self.len() >= size {
                    return Self::answer(
                        409,
                        &[],
                        r#"{"success":false,"error":"Video upload already completed"}"#,
                    );
                }
                let created = self.creates.load(Ordering::SeqCst) > 0;
                Self::answer(200, &[], &session(created.then_some("up1")))
            }
            "POST" if path.ends_with("/upload/complete") => {
                self.completes.fetch_add(1, Ordering::SeqCst);
                Self::answer(
                    200,
                    &[],
                    r#"{"success":true,"result":{"videoId":"v1","status":"processing","message":"ok"}}"#,
                )
            }
            "POST" => {
                self.creates.fetch_add(1, Ordering::SeqCst);
                self.size.store(length.unwrap_or(0), Ordering::SeqCst);
                self.stored.lock().unwrap().clear();
                Self::answer(201, &[("Location", "/api/videos/tus/up1".into())], "")
            }
            "HEAD" => {
                self.heads.fetch_add(1, Ordering::SeqCst);
                let stored = self.stored.lock().unwrap();
                self.asked.fetch_add(1, Ordering::SeqCst);
                Self::answer(200, &[("Upload-Offset", stored.len().to_string())], "")
            }
            "PATCH" => Self::answer(204, &[("Upload-Offset", self.len().to_string())], ""),
            _ => Self::answer(204, &[], ""),
        }
    }

    fn answer(status: u16, headers: &[(&str, String)], body: &str) -> String {
        let mut out = format!("HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n");
        for (k, v) in headers {
            out += &format!("{k}: {v}\r\n");
        }
        if status != 204 {
            out += &format!("Content-Length: {}\r\n", body.len());
        }
        out + "\r\n" + body
    }
}

/// Counts the pieces being received at once.
struct Receiving<'a>(&'a Host);
impl<'a> Receiving<'a> {
    fn new(host: &'a Host) -> Self {
        let now = host.receiving.fetch_add(1, Ordering::SeqCst) + 1;
        host.most_receiving.fetch_max(now, Ordering::SeqCst);
        Self(host)
    }
}
impl Drop for Receiving<'_> {
    fn drop(&mut self) {
        self.0.receiving.fetch_sub(1, Ordering::SeqCst);
    }
}
