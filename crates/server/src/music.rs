//! Optional private Jam source. A host may name a song from this one library, never the URL to fetch.

use std::time::Duration;

use md5::{Digest, Md5};
use reqwest::header::{ACCEPT_ENCODING, AUTHORIZATION, CONTENT_ENCODING, CONTENT_RANGE, CONTENT_TYPE, HeaderValue, RANGE};
use reqwest::{Client, Response, StatusCode, Url};
use serde::Deserialize;
use tokio::sync::Mutex;

const CHUNK: usize = 256 * 1024;
const DEADLINE: Duration = Duration::from_secs(4);
const JELLYFIN: &str = r#"MediaBrowser Client="nori sync", Device="nori sync", DeviceId="nori-sync", Version="1""#;

pub struct Music {
    client: Client,
    base: Url,
    public: Option<Url>,
    user: String,
    password: String,
    provider: Provider,
}

enum Provider {
    Subsonic,
    Jellyfin(Mutex<Option<HeaderValue>>),
}

impl Music {
    pub fn from_env(var: impl Fn(&str) -> Option<String>) -> Result<Option<Self>, String> {
        let var = |key: &str| var(key).filter(|s| !s.is_empty());
        let url = var("NORI_SYNC_MUSIC_URL");
        let public = var("NORI_SYNC_MUSIC_PUBLIC_URL");
        let user = var("NORI_SYNC_MUSIC_USER");
        let password = var("NORI_SYNC_MUSIC_PASSWORD");
        let kind = var("NORI_SYNC_MUSIC_KIND");
        if [&url, &public, &user, &password, &kind].iter().all(|v| v.is_none()) {
            return Ok(None);
        }
        let base = url.as_deref().and_then(base_url).ok_or("NORI_SYNC_MUSIC_URL must be an HTTP(S) server address")?;
        let public = public.map(|s| base_url(&s).ok_or("NORI_SYNC_MUSIC_PUBLIC_URL must be an HTTP(S) server address")).transpose()?;
        let user = user.filter(|s| !s.trim().is_empty()).ok_or("NORI_SYNC_MUSIC_USER is required")?;
        let password = password.filter(|s| !s.is_empty()).ok_or("NORI_SYNC_MUSIC_PASSWORD is required")?;
        let provider = match kind.as_deref().unwrap_or("subsonic") {
            "subsonic" => Provider::Subsonic,
            "jellyfin" => Provider::Jellyfin(Mutex::new(None)),
            _ => return Err("NORI_SYNC_MUSIC_KIND must be subsonic or jellyfin".into()),
        };
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(2))
            .timeout(DEADLINE)
            .build()
            .map_err(|_| "could not initialize the Jam music client")?;
        Ok(Some(Self { client, base, public, user, password, provider }))
    }

    pub async fn fetch(&self, kind: &str, servers: &[String], id: &str, start: u64) -> Option<(Vec<u8>, u64)> {
        if !valid_id(id) || !servers.iter().filter_map(|s| base_url(s)).any(|url| url == self.base || Some(&url) == self.public.as_ref()) {
            return None;
        }
        // Include login, a possible refresh, and body reads in one deadline. Leave time to fall back.
        tokio::time::timeout(DEADLINE, self.read(kind, id, start)).await.ok()?
    }

    async fn read(&self, kind: &str, id: &str, start: u64) -> Option<(Vec<u8>, u64)> {
        let end = start.checked_add(CHUNK as u64 - 1)?;
        let range = |url| self.client.get(url).header(RANGE, format!("bytes={start}-{end}")).header(ACCEPT_ENCODING, "identity");
        let response = match (&self.provider, kind) {
            (Provider::Subsonic, "subsonic") => {
                let mut url = self.base.join("rest/stream").ok()?;
                let mut random = [0; 16];
                getrandom::fill(&mut random).ok()?;
                let salt = u128::from_le_bytes(random);
                let salt = format!("{salt:032x}");
                // Subsonic's token authentication uses the MD5 of password followed by salt.
                let token = format!("{:x}", Md5::new().chain_update(&self.password).chain_update(&salt).finalize());
                url.query_pairs_mut().extend_pairs([
                    ("u", self.user.as_str()),
                    ("t", &token),
                    ("s", &salt),
                    ("v", "1.16.1"),
                    ("c", "nori"),
                    ("id", id),
                    ("format", "raw"),
                ]);
                range(url).send().await.ok()?
            }
            (Provider::Jellyfin(session), "jellyfin") if guid(id) => {
                let url = self.base.join(&format!("Audio/{id}/stream?Static=true")).ok()?;
                let send = |auth| range(url.clone()).header(AUTHORIZATION, auth).send();
                let auth = self.login(session, None).await?;
                let response = send(auth.clone()).await.ok()?;
                if response.status() == StatusCode::UNAUTHORIZED {
                    drop(response);
                    send(self.login(session, Some(&auth)).await?).await.ok()?
                } else {
                    response
                }
            }
            _ => return None,
        };
        audio(response, start, end).await
    }

    /// Serialize logins, including simultaneous 401s from reads using the same expired session.
    async fn login(&self, session: &Mutex<Option<HeaderValue>>, expired: Option<&HeaderValue>) -> Option<HeaderValue> {
        #[derive(Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct Login {
            access_token: String,
        }

        let mut current = session.lock().await;
        if let Some(auth) = current.as_ref().filter(|auth| Some(*auth) != expired) {
            return Some(auth.clone());
        }
        *current = None;
        let response = self
            .client
            .post(self.base.join("Users/AuthenticateByName").ok()?)
            .header(AUTHORIZATION, JELLYFIN)
            .header(CONTENT_TYPE, "application/json")
            .body(serde_json::json!({ "Username": self.user, "Pw": self.password }).to_string())
            .send()
            .await
            .ok()?;
        if response.status() != StatusCode::OK {
            return None;
        }
        let login: Login = serde_json::from_slice(&bounded(response, 64 * 1024).await?).ok()?;
        let token = login.access_token;
        if token.is_empty() || token.len() > 1024 || !token.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')) {
            return None;
        }
        let mut auth = HeaderValue::from_str(&format!(r#"{JELLYFIN}, Token="{token}""#)).ok()?;
        auth.set_sensitive(true);
        *current = Some(auth.clone());
        Some(auth)
    }
}

fn base_url(s: &str) -> Option<Url> {
    let (_, rest) = s.split_once("://")?;
    if rest.starts_with('/') || s.contains(['\\', '@', '?', '#']) || s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    // Reject ambiguous prefixes before URL parsing can silently collapse a dot segment.
    for segment in rest.split('/') {
        let segment = segment.to_ascii_lowercase();
        if matches!(segment.replace("%2e", ".").as_str(), "." | "..") || segment.contains("%2f") || segment.contains("%5c") {
            return None;
        }
    }
    let mut url = Url::parse(s).ok()?;
    if !matches!(url.scheme(), "http" | "https") || !url.has_host() {
        return None;
    }
    url.path_segments_mut().ok()?.pop_if_empty().push("");
    Some(url)
}

fn valid_id(id: &str) -> bool {
    (1..=256).contains(&id.len())
        && !matches!(id, "." | "..")
        && !id.get(..4).is_some_and(|s| s.eq_ignore_ascii_case("ext-"))
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn guid(id: &str) -> bool {
    match id.len() {
        32 => id.bytes().all(|b| b.is_ascii_hexdigit()),
        36 => id.bytes().enumerate().all(|(i, b)| if matches!(i, 8 | 13 | 18 | 23) { b == b'-' } else { b.is_ascii_hexdigit() }),
        _ => false,
    }
}

async fn bounded(mut response: Response, limit: usize) -> Option<Vec<u8>> {
    let length = response.content_length();
    if length.is_some_and(|len| len > limit as u64) {
        return None;
    }
    let mut data = Vec::with_capacity(length.unwrap_or_default() as usize);
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > limit - data.len() {
            return None;
        }
        data.extend_from_slice(&chunk);
    }
    Some(data)
}

async fn audio(response: Response, start: u64, end: u64) -> Option<(Vec<u8>, u64)> {
    let headers = response.headers();
    if headers.get_all(CONTENT_ENCODING).iter().any(|v| v != "identity") || headers.get_all(CONTENT_RANGE).iter().nth(1).is_some() {
        return None;
    }
    let mime = headers.get(CONTENT_TYPE)?.to_str().ok()?.split(';').next()?.trim().to_ascii_lowercase();
    if !matches!(mime.as_str(), "application/octet-stream" | "application/ogg")
        && (!mime.starts_with("audio/") || mime.contains("mpegurl") || mime.contains("scpls"))
    {
        return None;
    }
    let total = match response.status() {
        StatusCode::PARTIAL_CONTENT => {
            let value = headers.get(CONTENT_RANGE)?.to_str().ok()?;
            let (range, size) = value.split_once('/')?;
            let total = size.parse::<u64>().ok()?;
            if total <= start || !size.bytes().all(|b| b.is_ascii_digit()) || range != format!("bytes {start}-{}", end.min(total - 1)) {
                return None;
            }
            Some(total)
        }
        StatusCode::OK if start == 0 && !headers.contains_key(CONTENT_RANGE) => None,
        _ => return None,
    };
    let expected = total.map(|n| (n - start).min(CHUNK as u64) as usize);
    let bytes = bounded(response, expected.unwrap_or(CHUNK)).await?;
    if bytes.is_empty() || expected.is_some_and(|length| bytes.len() != length) {
        return None;
    }
    // A Subsonic error can have a successful HTTP status and an audio MIME type.
    // Generic binary responses need a recognizable first block. Other ranges may
    // start in the middle of any frame.
    if start == 0 {
        let first = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes).trim_ascii_start();
        if first.is_empty() || first.starts_with(b"#EXTM3U") || matches!(first[0], b'<' | b'{' | b'[') {
            return None;
        }
        if mime == "application/octet-stream" && !audio_header(&bytes) {
            return None;
        }
    }
    let total = total.unwrap_or(bytes.len() as u64);
    Some((bytes, total))
}

fn audio_header(data: &[u8]) -> bool {
    data.starts_with(b"ID3")
        || matches!(data.get(..4), Some(b"fLaC" | b"OggS" | b"wvpk" | b"MAC " | b"MPCK" | b"DSD " | b"FRM8" | b"caff" | b".snd"))
        || data.get(4..8) == Some(b"ftyp")
        || matches!(data.get(..4), Some(b"RIFF" | b"RF64")) && data.get(8..12) == Some(b"WAVE")
        || data.starts_with(b"FORM") && matches!(data.get(8..12), Some(b"AIFF" | b"AIFC"))
        || data.starts_with(&[0x30, 0x26, 0xb2, 0x75, 0x8e, 0x66, 0xcf, 0x11]) // ASF
        || data.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) // Matroska or WebM
        || matches!(data, [0xff, b, ..] if b & 0xe0 == 0xe0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Bytes;
    use axum::extract::Query;
    use axum::http::{HeaderMap, Uri};
    use axum::response::{IntoResponse, Redirect};
    use axum::routing::{get, post};
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const PUBLIC: &str = "https://music.example/collection";
    const TRACK: &str = "0123456789abcdef0123456789abcdef";

    fn configured(base: &str, kind: Option<&str>) -> Music {
        Music::from_env(|name| match name {
            "NORI_SYNC_MUSIC_URL" => Some(base.into()),
            "NORI_SYNC_MUSIC_PUBLIC_URL" => Some(PUBLIC.into()),
            "NORI_SYNC_MUSIC_USER" => Some("read only".into()),
            "NORI_SYNC_MUSIC_PASSWORD" => Some("secret".into()),
            "NORI_SYNC_MUSIC_KIND" => kind.map(String::from),
            _ => None,
        })
        .unwrap()
        .unwrap()
    }

    async fn serve(app: Router) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (base, task)
    }

    #[test]
    fn only_a_complete_configuration_enables_one_music_server() {
        assert!(Music::from_env(|_| None).unwrap().is_none());
        assert!(Music::from_env(|_| Some(String::new())).unwrap().is_none());
        for key in ["URL", "PUBLIC_URL", "PASSWORD", "USER", "KIND"] {
            let error = Music::from_env(|name| (name == format!("NORI_SYNC_MUSIC_{key}")).then(|| "secret".to_string())).err().unwrap();
            assert!(!error.contains("secret"));
        }
        for bad in ["file:///etc", "https://user:pw@example", "http://example?x", "https://example#k", "https://example/x/../y", "https://example/%2e%2e/y"] {
            assert!(base_url(bad).is_none());
        }
        assert_eq!(base_url("https://MUSIC.example:443/collection/"), base_url(PUBLIC));
        assert_eq!(base_url("https://music.example").unwrap().as_str(), "https://music.example/");
    }

    #[tokio::test]
    async fn subsonic_matches_the_configured_prefix_only_and_asks_for_raw_ranges() {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let app = Router::new().route(
            "/prefix/rest/stream",
            get(move |headers: HeaderMap, Query(q): Query<HashMap<String, String>>| {
                let count = count.clone();
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(headers[RANGE], "bytes=10-262153");
                    assert_eq!(headers[ACCEPT_ENCODING], "identity");
                    assert_eq!(q["u"], "read only");
                    assert_eq!(q["id"], "tr-17");
                    assert_eq!(q["format"], "raw");
                    assert!(!q.contains_key("p") && !q["s"].is_empty());
                    assert!(q["t"] == format!("{:x}", Md5::digest(format!("secret{}", q["s"]))));
                    (StatusCode::PARTIAL_CONTENT, [(CONTENT_RANGE, "bytes 10-13/14"), (CONTENT_TYPE, "audio/mpeg")], b"data".to_vec())
                }
            }),
        );
        let (base, task) = serve(app).await;
        let server = format!("{base}/prefix");
        let music = configured(&server, None);
        for id in ["ext-42", "EXT-song", "", "..", "a/b", "one?x", "%2e", "x\\y", "x#f", "a&b"] {
            assert!(music.fetch("subsonic", &[PUBLIC.into()], id, 10).await.is_none());
        }
        for other in ["https://music.example", "https://music.example/collection2", "https://music.example/collection/child", "http://music.example/collection"]
        {
            assert!(music.fetch("subsonic", &[other.into()], "tr-17", 10).await.is_none());
        }
        assert!(music.fetch("jellyfin", &[PUBLIC.into()], TRACK, 10).await.is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        for servers in [vec![server], vec![base, "https://MUSIC.example:443/collection/".into()]] {
            let got = music.fetch("subsonic", &servers, "tr-17", 10).await.unwrap();
            assert_eq!(got, (b"data".to_vec(), 14));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        task.abort();
    }

    #[tokio::test]
    async fn jellyfin_reuses_the_session_and_refreshes_once_on_rejection() {
        let logins = Arc::new(AtomicUsize::new(0));
        let count = logins.clone();
        let login = post(move |headers: HeaderMap, body: Bytes| {
            let count = count.clone();
            async move {
                assert_eq!(headers[AUTHORIZATION], JELLYFIN);
                let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert!(body["Username"] == "read only" && body["Pw"] == "secret");
                let n = count.fetch_add(1, Ordering::SeqCst);
                serde_json::json!({"AccessToken":format!("token{n}")}).to_string()
            }
        });
        let stream = get(|headers: HeaderMap, uri: Uri| async move {
            assert_eq!(uri.query(), Some("Static=true"));
            let second = headers[RANGE] == "bytes=4-262147";
            let token = headers[AUTHORIZATION].to_str().unwrap();
            if second && token.ends_with(r#"Token="token0""#) {
                return StatusCode::UNAUTHORIZED.into_response();
            }
            assert!(token.ends_with(if second { r#"Token="token1""# } else { r#"Token="token0""# }));
            let range = if second { "bytes 4-7/8" } else { "bytes 0-7/8" };
            let data = if second { "more" } else { "fLaCmore" };
            (StatusCode::PARTIAL_CONTENT, [(CONTENT_RANGE, range), (CONTENT_TYPE, "application/octet-stream")], data).into_response()
        });
        let app = Router::new().route("/Users/AuthenticateByName", login).route(&format!("/Audio/{TRACK}/stream"), stream);
        let (base, task) = serve(app).await;
        let music = configured(&base, Some("jellyfin"));
        let servers = [PUBLIC.into()];
        assert!(music.fetch("jellyfin", &servers, "invalid", 0).await.is_none());
        assert_eq!(logins.load(Ordering::SeqCst), 0);
        for _ in 0..2 {
            assert_eq!(music.fetch("jellyfin", &servers, TRACK, 0).await.unwrap(), (b"fLaCmore".to_vec(), 8));
        }
        assert_eq!(logins.load(Ordering::SeqCst), 1);
        assert_eq!(music.fetch("jellyfin", &servers, TRACK, 4).await.unwrap(), (b"more".to_vec(), 8));
        assert_eq!(logins.load(Ordering::SeqCst), 2);
        task.abort();
    }

    #[tokio::test]
    async fn invalid_or_misaddressed_audio_falls_back_without_following_redirects() {
        let app = Router::new()
            .route(
                "/rest/stream",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    let whole = || ([(CONTENT_TYPE, "audio/flac")], "fLaC").into_response();
                    let partial = |r| (StatusCode::PARTIAL_CONTENT, [(CONTENT_TYPE, "audio/flac"), (CONTENT_RANGE, r)], "fLaC").into_response();
                    match q["id"].as_str() {
                        "redirect" => Redirect::temporary("/elsewhere").into_response(),
                        "whole" => whole(),
                        "large" => ([(CONTENT_TYPE, "audio/flac")], vec![0; CHUNK + 1]).into_response(),
                        "partial" => partial("bytes 0-3/8"),
                        "wrong" => partial("bytes 1-4/5"),
                        "short" => partial("bytes 0-4/5"),
                        "long" => partial("bytes 0-2/3"),
                        "binary" => ([(CONTENT_TYPE, "application/octet-stream")], "error").into_response(),
                        "html" => ([(CONTENT_TYPE, "text/html")], "<html>").into_response(),
                        "xml" => ([(CONTENT_TYPE, "audio/mpeg")], " <subsonic-response>").into_response(),
                        "playlist" => ([(CONTENT_TYPE, "audio/flac")], "#EXTM3U").into_response(),
                        "duplicate" => {
                            let mut response = partial("bytes 0-3/4");
                            response.headers_mut().append(CONTENT_RANGE, HeaderValue::from_static("bytes 0-3/5"));
                            response
                        }
                        "full" => {
                            let mut body = vec![1; CHUNK];
                            body[..4].copy_from_slice(b"fLaC");
                            (StatusCode::PARTIAL_CONTENT, [(CONTENT_TYPE, "audio/flac"), (CONTENT_RANGE, "bytes 0-262143/262145")], body).into_response()
                        }
                        _ => StatusCode::NOT_FOUND.into_response(),
                    }
                }),
            )
            .route("/elsewhere", get(|| async { ([(CONTENT_TYPE, "audio/flac")], "fLaC") }));
        let (base, task) = serve(app).await;
        let music = configured(&base, None);
        let servers = [PUBLIC.into()];
        for id in ["redirect", "large", "partial", "wrong", "short", "long", "binary", "html", "xml", "playlist", "duplicate"] {
            assert!(music.fetch("subsonic", &servers, id, 0).await.is_none(), "{id}");
        }
        assert!(music.fetch("subsonic", &servers, "whole", 4).await.is_none());
        assert_eq!(music.fetch("subsonic", &servers, "whole", 0).await.unwrap(), (b"fLaC".to_vec(), 4));
        let (chunk, total) = music.fetch("subsonic", &servers, "full", 0).await.unwrap();
        assert_eq!((chunk.len(), total), (CHUNK, 262145));
        task.abort();
    }
}
