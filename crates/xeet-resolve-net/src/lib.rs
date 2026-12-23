//! The native default host for [`xeet_resolve`]: pooled `ureq` for HTTP, the
//! system resolver for DNS, executed concurrently on a bounded worker pool.
//!
//! This is the only crate in the workspace that opens a socket for resolution.
//! It is deliberately separate from `xeet-resolve` so that crate stays pure
//! (and builds for `wasm32-unknown-unknown` with no network deps at all).
//!
//! ```no_run
//! use xeet_resolve::Options;
//! let host = xeet_resolve_net::Host::new();
//! let resolved = xeet_resolve_net::block_on(xeet_resolve::resolve(
//!     "https://t.co/jO01BMGwXr",
//!     Options::default(),
//!     &host,
//!     Some(&host),
//!     None::<&xeet_resolve_net::NoCache>,
//!     Some(&host),
//! ))
//! .unwrap();
//! println!("{}", resolved.unwrap().post.text);
//! ```
//!
//! # Redirects, again
//!
//! `ureq` is configured with `redirects(0)`, so a 3xx comes back as a response
//! with its `location` header and the library follows it. That is not an
//! optimisation: it is what makes the address guard run on every hop.

#![forbid(unsafe_code)]

use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io::Read;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use xeet_resolve::fetch::{
    Cache, CacheEntry, Clock, Fetch, FetchError, Lookup, LookupError, Method, Request, Response,
};

/// Upper bound on concurrent blocking I/O worker threads per [`Host`].
/// Threads are spawned lazily on demand so a single-request resolve spawns one
/// worker while a 20-image carousel + links + DNS lookups run all at once.
const MAX_WORKERS: usize = 32;

thread_local! {
    /// Per-thread flag checked by [`Pinned::resolve`] while executing a
    /// [`Host::fetch`]. When `true`, any private/reserved address is refused
    /// even if another concurrent lookup recorded one for the same hostname.
    static ENFORCE_PUBLIC: Cell<bool> = const { Cell::new(false) };
}

struct EnforceGuard(bool);
impl EnforceGuard {
    fn enter(enforce: bool) -> Self {
        let prev = ENFORCE_PUBLIC.with(|cell| cell.replace(enforce));
        Self(prev)
    }
}
impl Drop for EnforceGuard {
    fn drop(&mut self) {
        ENFORCE_PUBLIC.with(|cell| cell.set(self.0));
    }
}

/// The default native host: one pooled keep-alive `ureq` agent backed by a
/// bounded, lazily grown worker pool so concurrent `fetch` and `lookup` futures
/// from `xeet_resolve` execute in parallel instead of serially.
///
/// The addresses [`Lookup::lookup`] returned for a host are recorded so the
/// agent connects to the validated IP (closing DNS rebinding), and [`Pinned`]
/// also rejects private/reserved addresses whenever `Request::allow_private` is
/// `false` so concurrent lookups can never race a private IP past the guard.
pub struct Host {
    agent: ureq::Agent,
    pinned: Arc<Mutex<HashMap<String, Vec<IpAddr>>>>,
    pool: Arc<Pool>,
}

/// `ureq`'s resolver: the pinned addresses for a host the library has looked
/// up, else the system resolver (a fetch the library did not validate first).
struct Pinned(Arc<Mutex<HashMap<String, Vec<IpAddr>>>>);

impl ureq::Resolver for Pinned {
    fn resolve(&self, netloc: &str) -> std::io::Result<Vec<SocketAddr>> {
        let (host, port) = match netloc.rsplit_once(':') {
            Some((h, p)) => (
                h.trim_start_matches('[').trim_end_matches(']'),
                p.parse::<u16>().map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("bad port in {netloc:?}"),
                    )
                })?,
            ),
            None => (netloc, 443),
        };
        let pinned = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&host.to_ascii_lowercase())
            .cloned();
        let addrs: Vec<SocketAddr> = match pinned {
            Some(addresses) => addresses
                .into_iter()
                .map(|ip| SocketAddr::new(ip, port))
                .collect(),
            None => netloc.to_socket_addrs()?.collect(),
        };
        if ENFORCE_PUBLIC.with(Cell::get) {
            for addr in &addrs {
                if xeet_resolve::urlsafety::is_private_address(addr.ip()) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!("{host} resolves to private address {}", addr.ip()),
                    ));
                }
            }
        }
        Ok(addrs)
    }
}

impl Default for Host {
    fn default() -> Host {
        Host::new()
    }
}

impl Host {
    pub fn new() -> Host {
        let pinned: Arc<Mutex<HashMap<String, Vec<IpAddr>>>> = Arc::default();
        let agent = ureq::AgentBuilder::new()
            // The library owns the chain; see the module docs.
            .redirects(0)
            .resolver(Pinned(Arc::clone(&pinned)))
            // Reuse pooled keep-alive TLS sockets across concurrent workers
            // (e.g. 20 images on pbs.twimg.com and batched api.x.com calls).
            .max_idle_connections(64)
            .max_idle_connections_per_host(MAX_WORKERS)
            .timeout(Duration::from_secs(30))
            .user_agent("xeet-resolve")
            .build();
        let max_workers = std::thread::available_parallelism()
            .map(|n| (n.get() * 4).clamp(16, MAX_WORKERS))
            .unwrap_or(16);
        Host {
            agent,
            pinned,
            pool: Arc::new(Pool::new(max_workers)),
        }
    }
}

type Job = Box<dyn FnOnce() + Send + 'static>;

struct PoolState {
    queue: VecDeque<Job>,
    workers: usize,
    idle: usize,
    closed: bool,
}

struct Pool {
    max_workers: usize,
    state: Mutex<PoolState>,
    ready: Condvar,
}

impl Pool {
    fn new(max_workers: usize) -> Self {
        Pool {
            max_workers: max_workers.max(1),
            state: Mutex::new(PoolState {
                queue: VecDeque::new(),
                workers: 0,
                idle: 0,
                closed: false,
            }),
            ready: Condvar::new(),
        }
    }

    fn spawn(self: &Arc<Self>, job: Job) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed {
            return;
        }
        state.queue.push_back(job);
        if state.idle > 0 {
            self.ready.notify_one();
            return;
        }
        if state.workers < self.max_workers {
            state.workers += 1;
            let pool = Arc::clone(self);
            drop(state);
            if std::thread::Builder::new()
                .name("xeet-net".into())
                .spawn(move || pool.worker_loop())
                .is_err()
            {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                state.workers = state.workers.saturating_sub(1);
                if let Some(job) = state.queue.pop_front() {
                    drop(state);
                    job();
                }
            }
        }
    }

    fn worker_loop(&self) {
        loop {
            let job = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                state.idle += 1;
                while state.queue.is_empty() && !state.closed {
                    let (next, wait) = self
                        .ready
                        .wait_timeout(state, Duration::from_secs(30))
                        .unwrap_or_else(|e| e.into_inner());
                    state = next;
                    if wait.timed_out() && state.queue.is_empty() {
                        state.idle = state.idle.saturating_sub(1);
                        state.workers = state.workers.saturating_sub(1);
                        return;
                    }
                }
                state.idle = state.idle.saturating_sub(1);
                if state.closed {
                    state.workers = state.workers.saturating_sub(1);
                    return;
                }
                state.queue.pop_front()
            };
            if let Some(job) = job {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
            }
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let mut state = self.pool.state.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        self.pool.ready.notify_all();
    }
}

struct TaskSlot<T> {
    result: Option<T>,
    waker: Option<Waker>,
}

struct PoolFuture<T> {
    slot: Arc<Mutex<TaskSlot<T>>>,
}

impl<T: Send + 'static> PoolFuture<T> {
    fn submit<F>(pool: &Arc<Pool>, work: F) -> Self
    where
        F: FnOnce() -> T + Send + 'static,
    {
        let slot = Arc::new(Mutex::new(TaskSlot {
            result: None,
            waker: None,
        }));
        let out = Arc::clone(&slot);
        pool.spawn(Box::new(move || {
            let value = work();
            let waker = {
                let mut guard = out.lock().unwrap_or_else(|e| e.into_inner());
                guard.result = Some(value);
                guard.waker.take()
            };
            if let Some(waker) = waker {
                waker.wake();
            }
        }));
        PoolFuture { slot }
    }
}

impl<T> Future for PoolFuture<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        let mut guard = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(value) = guard.result.take() {
            Poll::Ready(value)
        } else {
            guard.waker = Some(cx.waker().clone());
            Poll::Pending
        }
    }
}

fn execute_fetch(agent: &ureq::Agent, request: Request) -> Result<Response, FetchError> {
    debug_assert_eq!(request.method, Method::Get);
    let _guard = EnforceGuard::enter(!request.allow_private);
    let mut builder = agent.get(&request.url);
    for (name, value) in &request.headers {
        builder = builder.set(name, value);
    }
    let result = builder.timeout(request.timeout).call();
    let response = match result {
        Ok(response) => response,
        Err(ureq::Error::Status(_status, response)) => response,
        Err(ureq::Error::Transport(transport)) => {
            let message = transport.to_string();
            let lower = message.to_ascii_lowercase();
            return Err(if lower.contains("timed out") {
                FetchError::Timeout
            } else if lower.contains("private address") {
                FetchError::Blocked(message)
            } else {
                FetchError::Transport(message)
            });
        }
    };

    let status = response.status();
    let mut headers: Vec<(String, String)> = Vec::new();
    for name in response.headers_names() {
        if let Some(value) = response.header(&name) {
            headers.push((name.to_ascii_lowercase(), value.to_string()));
        }
    }
    let limit = request.max_bytes.max(1) as u64;
    let initial = response
        .header("content-length")
        .and_then(|v| v.parse::<u64>().ok())
        .map(|n| n.min(limit) as usize)
        .unwrap_or(0);
    let mut body = Vec::with_capacity(initial);
    let mut reader = response.into_reader().take(limit + 1);
    reader
        .read_to_end(&mut body)
        .map_err(|error| FetchError::Transport(error.to_string()))?;
    let truncated = body.len() as u64 > limit;
    if truncated {
        body.truncate(limit as usize);
    }
    Ok(Response {
        status,
        headers,
        body,
        truncated,
        final_url: None,
    })
}

impl Fetch for Host {
    /// Dispatches the HTTP request onto the worker pool so concurrent futures
    /// run in parallel. `ureq`'s non-2xx statuses are lifted back into
    /// `Ok(Response)` so the library handles redirects and status codes itself.
    fn fetch(&self, request: Request) -> impl Future<Output = Result<Response, FetchError>> {
        let agent = self.agent.clone();
        let pool = Arc::clone(&self.pool);
        async move { PoolFuture::submit(&pool, move || execute_fetch(&agent, request)).await }
    }
}

impl Lookup for Host {
    /// Runs the system resolver (`getaddrinfo`) on the worker pool and records
    /// the returned addresses for [`Pinned`].
    fn lookup(&self, host: &str) -> impl Future<Output = Result<Vec<IpAddr>, LookupError>> {
        let host = host.to_string();
        let pinned = Arc::clone(&self.pinned);
        let pool = Arc::clone(&self.pool);
        async move {
            PoolFuture::submit(&pool, move || {
                let addresses = (host.as_str(), 443u16)
                    .to_socket_addrs()
                    .map_err(|_| LookupError::NoSuchHost(host.clone()))?;
                let mut out: Vec<IpAddr> = Vec::new();
                for address in addresses {
                    if !out.contains(&address.ip()) {
                        out.push(address.ip());
                    }
                }
                if out.is_empty() {
                    return Err(LookupError::NoSuchHost(host));
                }
                pinned
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(host.to_ascii_lowercase(), out.clone());
                Ok(out)
            })
            .await
        }
    }
}

impl Clock for Host {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as u64)
            .unwrap_or(0)
    }
}

/// A cache that stores nothing, for a one-shot CLI run.
pub struct NoCache;

impl Cache for NoCache {
    async fn get(&self, _key: &str) -> Option<CacheEntry> {
        None
    }
    async fn set(&self, _key: &str, _entry: CacheEntry) {}
}

/// A cache in a directory: one JSON file per key, hashed, with the same
/// `<sha256>.json` shape the playground's Node cache uses so the two can share a
/// directory if anyone wants to.
pub struct DirCache {
    dir: std::path::PathBuf,
}

impl DirCache {
    pub fn new(dir: impl Into<std::path::PathBuf>) -> DirCache {
        DirCache { dir: dir.into() }
    }

    fn path(&self, key: &str) -> std::path::PathBuf {
        let digest = sha256_hex(key.as_bytes());
        self.dir.join(format!("{digest}.json"))
    }
}

impl Cache for DirCache {
    async fn get(&self, key: &str) -> Option<CacheEntry> {
        let text = std::fs::read_to_string(self.path(key)).ok()?;
        let value: serde_json::Value = serde_json::from_str(&text).ok()?;
        Some(CacheEntry {
            value: value.get("value")?.as_str()?.to_string(),
            stored_at_ms: value.get("storedAt")?.as_u64()?,
        })
    }

    async fn set(&self, key: &str, entry: CacheEntry) {
        let _ = std::fs::create_dir_all(&self.dir);
        let body =
            serde_json::json!({ "key": key, "value": entry.value, "storedAt": entry.stored_at_ms });
        let _ = std::fs::write(self.path(key), body.to_string());
    }
}

/// SHA-256, hex. A cache filename does not need a dependency.
pub fn sha256_hex(input: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut message = input.to_vec();
    let bit_len = (input.len() as u64) * 8;
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in message.chunks(64) {
        let mut w = [0u32; 64];
        for index in 0..16 {
            w[index] = u32::from_be_bytes([
                chunk[index * 4],
                chunk[index * 4 + 1],
                chunk[index * 4 + 2],
                chunk[index * 4 + 3],
            ]);
        }
        for index in 16..64 {
            let s0 = w[index - 15].rotate_right(7)
                ^ w[index - 15].rotate_right(18)
                ^ (w[index - 15] >> 3);
            let s1 = w[index - 2].rotate_right(17)
                ^ w[index - 2].rotate_right(19)
                ^ (w[index - 2] >> 10);
            w[index] = w[index - 16]
                .wrapping_add(s0)
                .wrapping_add(w[index - 7])
                .wrapping_add(s1);
        }
        let mut a = state;
        for index in 0..64 {
            let s1 = a[4].rotate_right(6) ^ a[4].rotate_right(11) ^ a[4].rotate_right(25);
            let ch = (a[4] & a[5]) ^ (!a[4] & a[6]);
            let temp1 = a[7]
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[index])
                .wrapping_add(w[index]);
            let s0 = a[0].rotate_right(2) ^ a[0].rotate_right(13) ^ a[0].rotate_right(22);
            let maj = (a[0] & a[1]) ^ (a[0] & a[2]) ^ (a[1] & a[2]);
            let temp2 = s0.wrapping_add(maj);
            a[7] = a[6];
            a[6] = a[5];
            a[5] = a[4];
            a[4] = a[3].wrapping_add(temp1);
            a[3] = a[2];
            a[2] = a[1];
            a[1] = a[0];
            a[0] = temp1.wrapping_add(temp2);
        }
        for index in 0..8 {
            state[index] = state[index].wrapping_add(a[index]);
        }
    }
    state.iter().map(|word| format!("{word:08x}")).collect()
}

// ---------------------------------------------------------------------------
// A blocking driver
// ---------------------------------------------------------------------------

/// Drives a future to completion, parking the calling thread on a [`Condvar`]
/// while [`Host`]'s worker pool executes concurrent I/O.
pub fn block_on<F: Future>(future: F) -> Result<F::Output, BlockingHostError> {
    struct Signal {
        notified: Mutex<bool>,
        cond: Condvar,
    }
    impl Wake for Signal {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            let mut flag = self.notified.lock().unwrap_or_else(|e| e.into_inner());
            *flag = true;
            self.cond.notify_one();
        }
    }
    let signal = Arc::new(Signal {
        notified: Mutex::new(false),
        cond: Condvar::new(),
    });
    let waker = Waker::from(Arc::clone(&signal));
    let mut context = Context::from_waker(&waker);
    let mut future = Box::pin(future);
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(value) => return Ok(value),
            Poll::Pending => {
                let mut flag = signal.notified.lock().unwrap_or_else(|e| e.into_inner());
                while !*flag {
                    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                        return Err(BlockingHostError::Stuck);
                    };
                    let (next, timeout) = signal
                        .cond
                        .wait_timeout(flag, remaining)
                        .unwrap_or_else(|e| e.into_inner());
                    flag = next;
                    if timeout.timed_out() && !*flag {
                        return Err(BlockingHostError::Stuck);
                    }
                }
                *flag = false;
            }
        }
    }
}

#[derive(Debug)]
pub enum BlockingHostError {
    /// The future yielded: this host does not implement an executor.
    Stuck,
}

impl std::fmt::Display for BlockingHostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the resolution did not complete without an executor")
    }
}

impl std::error::Error for BlockingHostError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_the_known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"The quick brown fox jumps over the lazy dog"),
            "d7a8fbb307d7809469ca9abcb0082e4f8d5651e46d3cdb762d02d0bf37c9e592"
        );
    }

    #[test]
    fn the_agent_connects_to_the_addresses_lookup_returned() {
        // A listener on the loopback address stands in for the public address
        // `lookup` validated. The name does not resolve anywhere (`.test` is
        // reserved), so the only way the agent reaches the listener is through
        // the addresses `lookup` recorded.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut socket, _)) = listener.accept() {
                let mut request = [0u8; 1024];
                let _ = socket.read(&mut request);
                let _ = std::io::Write::write_all(
                    &mut socket,
                    b"HTTP/1.1 204 No Content\r\nconnection: close\r\ncontent-length: 0\r\n\r\n",
                );
            }
        });
        let host = Host::new();
        // `lookup` on a name the system resolves records what it returned.
        let looked_up = block_on(host.lookup("localhost")).unwrap().unwrap();
        assert_eq!(
            host.pinned
                .lock()
                .unwrap()
                .get("localhost")
                .map(Vec::as_slice),
            Some(looked_up.as_slice()),
            "lookup records its addresses for the agent"
        );
        let resolver = Pinned(Arc::clone(&host.pinned));
        let got = ureq::Resolver::resolve(&resolver, "localhost:80").unwrap();
        assert_eq!(
            got,
            looked_up
                .iter()
                .map(|ip| SocketAddr::new(*ip, 80))
                .collect::<Vec<_>>()
        );
        // The agent itself honours the pin: an unresolvable name with a pinned
        // loopback address reaches the listener.
        host.pinned
            .lock()
            .unwrap()
            .insert("pinned.test".into(), vec!["127.0.0.1".parse().unwrap()]);
        let response = host
            .agent
            .get(&format!("http://pinned.test:{port}/"))
            .call()
            .unwrap();
        assert_eq!(response.status(), 204);
        // A bad port is an error, not a silent 443.
        assert!(ureq::Resolver::resolve(&resolver, "localhost:port").is_err());
    }

    #[test]
    fn a_ready_future_completes() {
        let value = block_on(async { 41 + 1 }).unwrap();
        assert_eq!(value, 42);
    }

    #[test]
    fn concurrent_fetches_run_in_parallel() {
        use std::io::Write;
        use std::sync::atomic::{AtomicUsize, Ordering};

        const N: usize = 6;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(std::sync::Barrier::new(N));

        let accept_in_flight = Arc::clone(&in_flight);
        let accept_max = Arc::clone(&max_in_flight);
        let accept_barrier = Arc::clone(&barrier);
        let server = std::thread::spawn(move || {
            let mut handlers = Vec::new();
            for _ in 0..N {
                if let Ok((mut socket, _)) = listener.accept() {
                    let cur = Arc::clone(&accept_in_flight);
                    let peak = Arc::clone(&accept_max);
                    let bar = Arc::clone(&accept_barrier);
                    handlers.push(std::thread::spawn(move || {
                        let mut buf = [0u8; 512];
                        let _ = socket.read(&mut buf);
                        let now = cur.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(now, Ordering::SeqCst);
                        // All N requests must arrive concurrently before any answers.
                        bar.wait();
                        let _ = socket.write_all(
                            b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                        );
                        cur.fetch_sub(1, Ordering::SeqCst);
                    }));
                }
            }
            for h in handlers {
                let _ = h.join();
            }
        });

        let host = Host::new();
        let results = block_on(async {
            let mut futs: Vec<_> = (0..N)
                .map(|i| {
                    Box::pin(host.fetch(Request {
                        url: format!("http://127.0.0.1:{port}/{i}"),
                        method: Method::Get,
                        headers: Vec::new(),
                        redirect: xeet_resolve::Redirect::Manual,
                        max_bytes: 1024,
                        timeout: Duration::from_secs(5),
                        allow_private: true,
                    }))
                })
                .collect();
            let mut out = vec![None; N];
            std::future::poll_fn(|cx| {
                let mut pending = false;
                for (fut, slot) in futs.iter_mut().zip(out.iter_mut()) {
                    if slot.is_none() {
                        match fut.as_mut().poll(cx) {
                            Poll::Ready(res) => *slot = Some(res),
                            Poll::Pending => pending = true,
                        }
                    }
                }
                if pending {
                    Poll::Pending
                } else {
                    Poll::Ready(
                        out.iter_mut()
                            .map(|slot| slot.take().unwrap())
                            .collect::<Vec<_>>(),
                    )
                }
            })
            .await
        })
        .unwrap();
        let _ = server.join();
        assert_eq!(max_in_flight.load(Ordering::SeqCst), N);
        for res in results {
            let resp = res.unwrap();
            assert_eq!(resp.status, 200);
            assert_eq!(resp.body, b"ok");
        }
    }

    #[test]
    fn fetch_rejects_private_pinned_ip_when_not_allowed() {
        let host = Host::new();
        host.pinned
            .lock()
            .unwrap()
            .insert("rebind.test".into(), vec!["127.0.0.1".parse().unwrap()]);
        let err = block_on(host.fetch(Request {
            url: "http://rebind.test:80/".into(),
            method: Method::Get,
            headers: Vec::new(),
            redirect: xeet_resolve::Redirect::Manual,
            max_bytes: 1024,
            timeout: Duration::from_secs(2),
            allow_private: false,
        }))
        .unwrap()
        .unwrap_err();
        assert!(matches!(err, FetchError::Blocked(_)), "got {err:?}");
    }
}
