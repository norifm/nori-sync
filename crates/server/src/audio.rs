//! Optional private relay for short-lived Jam audio chunks. Separate from room traffic.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Bytes, to_bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use nori_sync_room::Access;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::{Instant, sleep_until, timeout};

use crate::config::Config;

const CHUNK: usize = 263_168;
const CAPACITY: usize = 32 * 1024 * 1024;
const LIFETIME: Duration = Duration::from_secs(45);
const BINARY: &str = "application/octet-stream";
const VERSION: &str = "nori-jam-audio-v1";

pub fn routes(config: &Config) -> Router {
    if !config.jam_audio || !matches!(config.access, Access::Key(_)) {
        return Router::new();
    }
    let relay = Relay { music: config.music.clone(), access: config.access.clone(), cache: Mutex::new(Cache::new(CAPACITY)) };
    Router::new().route("/jam-audio", any(handle)).with_state(Arc::new(relay))
}

struct Relay {
    music: Option<Arc<crate::music::Music>>,
    access: Access,
    cache: Mutex<Cache>,
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let value = values.next()?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    (values.next().is_none() && scheme.eq_ignore_ascii_case("bearer")).then_some(token)
}

async fn handle(State(relay): State<Arc<Relay>>, request: Request) -> Response {
    let response = match *request.method() {
        Method::OPTIONS => StatusCode::NO_CONTENT.into_response(),
        Method::GET if !request.headers().contains_key(header::AUTHORIZATION) => {
            let mut probe = VERSION.into_response();
            if relay.music.is_some() {
                probe.headers_mut().insert("x-nori-jam-source", "fetch-v1".parse().unwrap());
                probe.headers_mut().insert(header::ACCESS_CONTROL_EXPOSE_HEADERS, "X-Nori-Jam-Source".parse().unwrap());
            }
            probe
        }
        Method::GET => {
            let ticket = bearer(request.headers());
            let bytes = ticket.and_then(|ticket| relay.cache.lock().unwrap().get(ticket, Instant::now()));
            match bytes {
                Some(bytes) => ([(header::CONTENT_TYPE, BINARY)], bytes).into_response(),
                None => StatusCode::NOT_FOUND.into_response(),
            }
        }
        Method::POST if !relay.access.admits(bearer(request.headers())) => (StatusCode::UNAUTHORIZED, [(header::WWW_AUTHENTICATE, "Bearer")]).into_response(),
        Method::POST if request.headers().get(header::CONTENT_TYPE).is_some_and(|v| v == "application/json") => fetch(relay, request).await.into_response(),
        Method::POST => upload(relay, request).await.into_response(),
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    };
    (
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
            (header::ACCESS_CONTROL_ALLOW_METHODS, "GET, POST, OPTIONS"),
            (header::ACCESS_CONTROL_ALLOW_HEADERS, "Authorization, Content-Type"),
        ],
        response,
    )
        .into_response()
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Fetch {
    kind: String,
    servers: Vec<String>,
    id: String,
    start: u64,
}

// Only a private writer can name a track. The supplied profile addresses are for
// matching only. The operator fixes every outbound destination at startup.
async fn fetch(relay: Arc<Relay>, request: Request) -> Result<impl IntoResponse, StatusCode> {
    let music = relay.music.as_ref().ok_or(StatusCode::UNSUPPORTED_MEDIA_TYPE)?;
    let body = timeout(Duration::from_secs(5), to_bytes(request.into_body(), 8192))
        .await
        .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
    let fetch: Fetch = serde_json::from_slice(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    if !(1..=2).contains(&fetch.servers.len()) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let budget = relay.cache.lock().unwrap().reserve(CHUNK).ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let (bytes, total) = music.fetch(&fetch.kind, &fetch.servers, &fetch.id, fetch.start).await.ok_or(StatusCode::BAD_GATEWAY)?;
    let ticket = store(&relay, &bytes, budget)?;
    Ok((StatusCode::CREATED, [(header::CONTENT_TYPE, "application/json")], serde_json::json!({ "ticket": ticket, "total": total }).to_string()))
}

async fn upload(relay: Arc<Relay>, request: Request) -> Result<(StatusCode, String), StatusCode> {
    if !request.headers().get(header::CONTENT_TYPE).is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(BINARY.as_bytes())) {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    let max = request.headers().get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()?.parse::<usize>().ok()).unwrap_or(CHUNK);
    if max == 0 {
        return Err(StatusCode::BAD_REQUEST);
    }
    if max > CHUNK {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    // Reserve before reading so even simultaneous uploads stay within the budget.
    let budget = relay.cache.lock().unwrap().reserve(max).ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let body = timeout(Duration::from_secs(15), to_bytes(request.into_body(), max))
        .await
        .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
    if body.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok((StatusCode::CREATED, store(&relay, &body, budget)?))
}

fn store(relay: &Arc<Relay>, body: &[u8], mut budget: OwnedSemaphorePermit) -> Result<String, StatusCode> {
    // Short reads and chunked uploads may have reserved more than they used.
    drop(budget.split(budget.num_permits() - charge(body.len())));
    let bytes = Bytes::from_owner(Stored { bytes: body.into(), _budget: budget });
    let mut random = [0; 32];
    getrandom::fill(&mut random).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let ticket: String = random.iter().map(|b| format!("{b:02x}")).collect();
    let mut cache = relay.cache.lock().unwrap();
    cache.chunks.push_back(Chunk { ticket: ticket.clone(), bytes, expires: Instant::now() + LIFETIME });
    if !cache.expiring {
        cache.expiring = true;
        tokio::spawn(expire(relay.clone()));
    }
    Ok(ticket)
}

// Charge even a one-byte chunk a slot so a private writer cannot fill memory with ticket metadata.
fn charge(len: usize) -> usize {
    len.max(16 * 1024)
}

// Slow downloads retain their charge until the response and cache have both let go.
struct Stored {
    bytes: Box<[u8]>,
    _budget: OwnedSemaphorePermit,
}

impl AsRef<[u8]> for Stored {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

struct Chunk {
    ticket: String,
    bytes: Bytes,
    expires: Instant,
}

struct Cache {
    chunks: VecDeque<Chunk>,
    budget: Arc<Semaphore>,
    expiring: bool,
}

impl Cache {
    fn new(capacity: usize) -> Self {
        Self { chunks: VecDeque::new(), budget: Arc::new(Semaphore::new(capacity)), expiring: false }
    }

    fn reserve(&mut self, len: usize) -> Option<OwnedSemaphorePermit> {
        loop {
            if let Ok(permit) = self.budget.clone().try_acquire_many_owned(charge(len) as u32) {
                return Some(permit);
            }
            self.chunks.pop_front()?;
        }
    }

    fn get(&self, ticket: &str, now: Instant) -> Option<Bytes> {
        self.chunks.iter().find(|c| c.expires > now && c.ticket == ticket).map(|c| c.bytes.clone())
    }

    fn expire(&mut self, now: Instant) -> Option<Instant> {
        while self.chunks.front().is_some_and(|c| c.expires <= now) {
            self.chunks.pop_front();
        }
        self.expiring = !self.chunks.is_empty();
        self.chunks.front().map(|c| c.expires)
    }
}

/// Sleep until the oldest chunk expires. Stop entirely when there is nothing to expire.
async fn expire(relay: Arc<Relay>) {
    loop {
        let next = relay.cache.lock().unwrap().expire(Instant::now());
        let Some(next) = next else { return };
        sleep_until(next).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nori_sync_room::AuthKey;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    fn private(enabled: bool) -> (Config, String) {
        let key = AuthKey::new(|| 5);
        let config = Config::from_env(|name| match name {
            "NORI_SYNC_AUTH_HASH" => Some(key.setting().split_once('=').unwrap().1.into()),
            "NORI_SYNC_JAM_AUDIO" if enabled => Some("true".into()),
            _ => None,
        })
        .unwrap();
        (config, key.access())
    }

    /// Exercise actual routing and response headers, including the absence of the route.
    async fn listen(config: &Config) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let app = routes(config);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (addr, server)
    }

    async fn exchange(addr: std::net::SocketAddr, method: &str, headers: &str, body: &[u8]) -> (u16, String, Vec<u8>) {
        let mut connection = TcpStream::connect(addr).await.unwrap();
        let head = format!("{method} /jam-audio HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n", body.len());
        // An oversized Content-Length must be rejected before the client sends the body.
        let mut request = head.into_bytes();
        if body.len() <= CHUNK {
            request.extend_from_slice(body);
        }
        connection.write_all(&request).await.unwrap();
        let mut response = Vec::new();
        timeout(Duration::from_secs(5), connection.read_to_end(&mut response)).await.unwrap().unwrap();
        let end = response.windows(4).position(|s| s == b"\r\n\r\n").unwrap();
        let headers = std::str::from_utf8(&response[..end]).unwrap().to_ascii_lowercase();
        let status = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
        (status, headers, response[end + 4..].to_vec())
    }

    #[tokio::test]
    async fn only_private_servers_can_opt_in() {
        let public = Config::from_env(|_| None).unwrap();
        let (off, _) = private(false);
        assert_eq!(off.jam_writer_limits, off.limits);
        let (on, _) = private(true);
        assert_eq!((on.jam_writer_limits.frames_per_minute, on.limits.frames_per_minute), (2400, 240));
        let custom = Config::from_env(|name| match name {
            "NORI_SYNC_AUTH_HASH" => Some(AuthKey::new(|| 5).setting().split_once('=').unwrap().1.into()),
            "NORI_SYNC_JAM_AUDIO" => Some("true".into()),
            "NORI_SYNC_FRAMES_PER_MINUTE" => Some("600".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(custom.jam_writer_limits.frames_per_minute, 600);
        for config in [public, off] {
            let (addr, server) = listen(&config).await;
            for method in ["GET", "POST", "OPTIONS"] {
                assert_eq!(exchange(addr, method, "", &[]).await.0, 404);
            }
            server.abort();
        }
        let no_key = Config::from_env(|name| (name == "NORI_SYNC_JAM_AUDIO").then(|| "true".into()));
        assert!(no_key.err().unwrap().contains("NORI_SYNC_AUTH_HASH"));
    }

    #[tokio::test]
    async fn only_a_private_writer_can_store_an_opaque_chunk_of_the_right_size() {
        let (config, access) = private(true);
        let (addr, server) = listen(&config).await;
        let binary = "Content-Type: application/octet-stream\r\n";
        let auth = format!("Authorization: Bearer {access}\r\n");
        let post = format!("{binary}{auth}");
        for (headers, size, expected) in
            [(binary, 0, 401), ("Authorization: Bearer bad\r\n", 0, 401), (&auth, 0, 415), (&post, 0, 400), (&post, CHUNK + 1, 413)]
        {
            let (status, headers, _) = exchange(addr, "POST", headers, &vec![0; size]).await;
            assert_eq!(status, expected);
            assert!(headers.contains("cache-control: no-store"));
        }
        server.abort();
    }

    #[tokio::test]
    async fn probe_preflight_and_ticket_reads() {
        let (config, access) = private(true);
        let (addr, server) = listen(&config).await;
        let (status, headers, probe) = exchange(addr, "GET", "", &[]).await;
        assert_eq!((status, probe.as_slice()), (200, b"nori-jam-audio-v1".as_slice()));
        assert!(headers.contains("cache-control: no-store"));
        let (status, headers, _) = exchange(addr, "OPTIONS", "Origin: https://app.example\r\n", &[]).await;
        assert_eq!(status, 204);
        assert!(headers.contains("access-control-allow-origin: *"));
        assert!(headers.contains("access-control-allow-methods: get, post, options"));
        assert!(headers.contains("access-control-allow-headers: authorization, content-type"));
        assert!(!headers.contains("allow-credentials") && !headers.contains("set-cookie"));

        let post = format!("Content-Type: application/octet-stream\r\nAuthorization: Bearer {access}\r\n");
        let mut tickets = Vec::new();
        for bytes in [vec![0], vec![255; CHUNK]] {
            let (status, headers, ticket) = exchange(addr, "POST", &post, &bytes).await;
            assert_eq!(status, 201);
            assert!(headers.contains("cache-control: no-store"));
            assert_eq!(ticket.len(), 64);
            assert!(ticket.iter().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
            let token = format!("Authorization: Bearer {}\r\n", std::str::from_utf8(&ticket).unwrap());
            for _ in 0..2 {
                let (status, headers, received) = exchange(addr, "GET", &token, &[]).await;
                assert_eq!(status, 200);
                assert!(headers.contains("content-type: application/octet-stream") && headers.contains("cache-control: no-store"));
                assert_eq!(received, bytes);
            }
            assert_eq!(exchange(addr, "POST", &token, &[]).await.0, 401);
            tickets.push(ticket);
        }
        assert_ne!(tickets[0], tickets[1]);
        assert_eq!(exchange(addr, "GET", &post, &[]).await.0, 404);
        assert_eq!(exchange(addr, "GET", "Authorization: Basic bad\r\n", &[]).await.0, 404);
        server.abort();
    }

    #[tokio::test]
    async fn private_writers_can_authorize_a_range_but_a_read_ticket_cannot() {
        let (mut config, access) = private(true);
        let post = format!(
            "Content-Type: application/json
Authorization: Bearer {access}
"
        );
        let body = br#"{"kind":"subsonic","servers":["https://music.example/library"],"id":"s1","start":4}"#;
        let (addr, server) = listen(&config).await;
        assert_eq!(exchange(addr, "POST", &post, body).await.0, 415);
        assert!(!exchange(addr, "GET", "", &[]).await.1.contains("x-nori-jam-source"));
        server.abort();

        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", upstream.local_addr().unwrap());
        config.music = crate::music::Music::from_env(|name| match name {
            "NORI_SYNC_MUSIC_URL" => Some(base.clone()),
            "NORI_SYNC_MUSIC_PUBLIC_URL" => Some("https://music.example/library/".into()),
            "NORI_SYNC_MUSIC_USER" => Some("listener".into()),
            "NORI_SYNC_MUSIC_PASSWORD" => Some("server-only".into()),
            _ => None,
        })
        .unwrap()
        .map(Arc::new);
        let app = Router::new().route(
            "/rest/stream",
            axum::routing::get(|headers: HeaderMap| async move {
                assert_eq!(headers[header::RANGE], "bytes=4-262147");
                (StatusCode::PARTIAL_CONTENT, [(header::CONTENT_TYPE, "audio/flac"), (header::CONTENT_RANGE, "bytes 4-7/8")], "part")
            }),
        );
        let music = tokio::spawn(async move { axum::serve(upstream, app).await.unwrap() });
        let (addr, server) = listen(&config).await;
        let (_, headers, probe) = exchange(addr, "GET", "", &[]).await;
        assert_eq!(probe, VERSION.as_bytes());
        assert!(headers.contains("x-nori-jam-source: fetch-v1"));
        assert!(headers.contains("access-control-expose-headers: x-nori-jam-source"));
        assert_eq!(
            exchange(
                addr,
                "POST",
                "Content-Type: application/json
",
                body
            )
            .await
            .0,
            401
        );
        assert_eq!(exchange(addr, "POST", &post, &vec![0; 8193]).await.0, 413);
        assert_eq!(exchange(addr, "POST", &post, b"{}").await.0, 400);
        let wrong = br#"{"kind":"subsonic","servers":["https://music.example/other"],"id":"s1","start":4}"#;
        assert_eq!(exchange(addr, "POST", &post, wrong).await.0, 502);
        let (status, _, reply) = exchange(addr, "POST", &post, body).await;
        assert_eq!(status, 201);
        let reply: serde_json::Value = serde_json::from_slice(&reply).unwrap();
        let ticket = reply["ticket"].as_str().unwrap();
        assert_eq!(ticket.len(), 64);
        assert_eq!(reply, serde_json::json!({"ticket":ticket, "total":8}));
        let read = format!(
            "Authorization: Bearer {ticket}
Content-Type: application/json
"
        );
        assert_eq!(exchange(addr, "POST", &read, body).await.0, 401);
        for _ in 0..2 {
            assert_eq!(exchange(addr, "GET", &read, &[]).await.2, b"part");
        }
        server.abort();
        music.abort();
    }

    #[test]
    fn oldest_goes_first_and_reads_never_extend_the_lifetime() {
        let now = Instant::now();
        let mut cache = Cache::new(2 * charge(1));
        for (i, ticket) in ["a", "b", "c"].iter().enumerate() {
            let bytes = Bytes::from_owner(Stored { bytes: Box::new([1]), _budget: cache.reserve(1).unwrap() });
            cache.chunks.push_back(Chunk { ticket: ticket.to_string(), bytes, expires: now + LIFETIME + Duration::from_secs(i as u64) });
        }
        assert!(cache.get("a", now).is_none());
        let expiry = now + Duration::from_secs(46);
        assert!(cache.get("b", expiry - Duration::from_nanos(1)).is_some());
        assert!(cache.get("b", expiry).is_none());
        assert_eq!(cache.expire(expiry), Some(expiry + Duration::from_secs(1)));
        let reading = cache.get("c", expiry).unwrap();
        assert_eq!(cache.expire(expiry + Duration::from_secs(1)), None);
        assert_eq!(cache.budget.available_permits(), charge(1), "an outstanding read still owns its bytes");
        drop(reading);
        assert_eq!(cache.budget.available_permits(), 2 * charge(1));
    }
}
