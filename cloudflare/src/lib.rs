//! The nori sync server on Cloudflare. The Worker serves the pages and routes each room's connections to
//! one Durable Object named by the room. The object accepts hibernating WebSockets, so an idle room is
//! unloaded and costs nothing; each event builds a [`Here`] from the object's connections and storage and
//! hands it to the room logic, which keeps nothing in memory between events.

use std::cell::OnceCell;
use std::rc::Rc;

use nori_sync_room::{Access, Alarm, Count, Key, Limits, Member, Platform, Refusal, Unavailable};
use worker::*;

#[event(start)]
fn start() {
    std::panic::set_hook(Box::new(|info| console_error!("panic: {info}")));
}

#[event(fetch)]
async fn fetch(req: Request, env: Env, _ctx: Context) -> Result<Response> {
    let url = req.url()?;
    let public = matches!(url.host_str(), Some("sync.nori.fm" | "sync.norifm.com"));
    match url.path() {
        "/" => text(nori_sync_room::ABOUT),
        // Old public invitations point at the relay. A redirect without a fragment lets
        // the browser carry the key to the player without sending it to either server.
        "/jam" if public => Response::redirect_with_status(Url::parse("https://app.nori.fm/jam")?, 302),
        "/jam" => page(nori_sync_room::INVITE_PAGE),
        // A link's item is in its fragment, which the browser carries across the redirect the same way.
        "/share" if public => Response::redirect_with_status(Url::parse("https://app.nori.fm/share")?, 302),
        "/share" => page(nori_sync_room::SHARE_PAGE),
        "/.well-known/assetlinks.json" => {
            let list = |name: &str| env.var(name).map(|v| nori_sync_room::setting_list(&v.to_string())).unwrap_or_default();
            match nori_sync_room::asset_links(&list("NORI_SYNC_APP_LINK_PACKAGES"), &list("NORI_SYNC_APP_LINK_FINGERPRINTS")) {
                Some(json) => {
                    let mut response = Response::ok(json)?;
                    response.headers_mut().set("Content-Type", "application/json")?;
                    Ok(response)
                }
                None => Response::error("not found", 404),
            }
        }
        path => match nori_sync_room::parse_connect(path, url.query()) {
            None => Response::error("not found", 404),
            Some(_) if req.headers().get("Upgrade")?.is_none_or(|u| !u.eq_ignore_ascii_case("websocket")) => Response::error("expected a WebSocket", 426),
            Some(Err(refusal)) => refuse(refusal),
            Some(Ok(connect)) => {
                let room = env.durable_object("ROOMS")?.get_by_name(connect.name)?;
                match room.fetch_with_request(req).await {
                    Ok(response) => Ok(response),
                    // The free plan's daily limit fails the call into the object.
                    Err(error) if error.to_string().contains("xceeded") => refuse(Refusal::DailyLimit),
                    Err(_) => {
                        console_error!("a room could not be reached");
                        refuse(Refusal::Unavailable)
                    }
                }
            }
        },
    }
}

fn text(body: &str) -> Result<Response> {
    let mut response = Response::ok(body)?;
    response.headers_mut().set("Content-Type", "text/plain; charset=utf-8")?;
    Ok(response)
}

/// One of the relay's own pages: nothing fetched, nothing kept, no referrer sent on.
fn page(html: &str) -> Result<Response> {
    let mut response = Response::from_html(html)?;
    let headers = response.headers_mut();
    headers.set("Cache-Control", "no-cache")?;
    headers.set("Content-Security-Policy", nori_sync_room::INVITE_PAGE_POLICY)?;
    headers.set("Referrer-Policy", "no-referrer")?;
    headers.set("X-Content-Type-Options", "nosniff")?;
    Ok(response)
}

/// Completes the handshake only to close at once with the refusal, so a browser can read why.
fn refuse(refusal: Refusal) -> Result<Response> {
    console_log!("refused {}", refusal.name());
    let pair = WebSocketPair::new()?;
    pair.server.accept()?;
    pair.server.close(Some(refusal.code()), Some(refusal.name()))?;
    Response::from_websocket(pair.client)
}

#[durable_object]
#[derive(Clone)]
pub struct Room {
    state: Rc<State>,
    env: Env,
    limits: Limits,
    access: Access,
    /// Logs `room loaded` and `room event` lines for the conformance suite.
    debug_events: bool,
}

impl Room {
    fn here<'a>(&'a self, sockets: &'a OnceCell<Vec<WebSocket>>) -> Here<'a> {
        if self.debug_events {
            console_log!("room event");
        }
        Here { room: self, sockets }
    }
}

impl DurableObject for Room {
    fn new(state: State, env: Env) -> Self {
        // The text keep-alive is answered by the runtime without waking the object.
        if let Ok(pair) = worker_sys::WebSocketRequestResponsePair::new(nori_sync_room::PING, nori_sync_room::PONG) {
            state.set_websocket_auto_response(&pair);
        }
        let var = |name: &str| env.var(name).ok().map(|v| v.to_string());
        let limits = Limits::from_vars(var).unwrap_or_else(|error| {
            console_error!("{error}; the defaults are used");
            Limits::default()
        });
        let access = Access::from_vars(var).unwrap_or_else(|error| {
            console_error!("{error}; no device is let in");
            Access::NoOne
        });
        let debug_events = env.var("NORI_SYNC_DEBUG_EVENTS").is_ok_and(|v| v.to_string() == "1");
        if debug_events {
            console_log!("room loaded");
        }
        Room { state: Rc::new(state), env, limits, access, debug_events }
    }

    async fn fetch(&self, req: Request) -> Result<Response> {
        let url = req.url()?;
        let Some(Ok(connect)) = nori_sync_room::parse_connect(url.path(), url.query()) else { return Response::error("not a room", 400) };
        let address = req.headers().get("CF-Connecting-IP")?.unwrap_or_default();
        let (kind, ours) = (connect.kind, self.access.admits(connect.auth));
        let pair = WebSocketPair::new()?;
        let room = self.clone();
        // The new-room limiter awaits outside storage's input gate. Finish admission before
        // another join can see the same vacancies and allocate the same member number.
        self.state
            .block_concurrency_while(async move {
                room.state.accept_web_socket(&pair.server);
                let sockets = OnceCell::new();
                let mut here = room.here(&sockets);
                nori_sync_room::Room::new(&mut here, &room.limits).join(&pair.server, kind, &address, ours).await;
                Ok(pair.client)
            })
            .await
            .and_then(Response::from_websocket)
    }

    async fn websocket_message(&self, ws: WebSocket, message: WebSocketIncomingMessage) -> Result<()> {
        let sockets = OnceCell::new();
        let mut here = self.here(&sockets);
        let mut room = nori_sync_room::Room::new(&mut here, &self.limits);
        match message {
            WebSocketIncomingMessage::Binary(frame) => room.frame(&ws, &frame).await,
            WebSocketIncomingMessage::String(_) => room.text(&ws),
        }
        Ok(())
    }

    async fn websocket_close(&self, ws: WebSocket, _code: usize, _reason: String, _clean: bool) -> Result<()> {
        let sockets = OnceCell::new();
        let mut here = self.here(&sockets);
        nori_sync_room::Room::new(&mut here, &self.limits).closed(&ws);
        // Answers the member's close frame; it may have been answered already.
        let _ = ws.close(Some(1000), Some("bye"));
        Ok(())
    }

    async fn websocket_error(&self, ws: WebSocket, _error: Error) -> Result<()> {
        let sockets = OnceCell::new();
        let mut here = self.here(&sockets);
        nori_sync_room::Room::new(&mut here, &self.limits).closed(&ws);
        Ok(())
    }

    async fn alarm(&self) -> Result<Response> {
        let sockets = OnceCell::new();
        let mut here = self.here(&sockets);
        // An error makes the runtime ring the alarm again later.
        nori_sync_room::Room::new(&mut here, &self.limits).alarm().await.map_err(|_| Error::RustError("the room's storage failed".into()))?;
        Response::ok("")
    }
}

/// One room's view of Cloudflare, for one event.
struct Here<'a> {
    room: &'a Room,
    // A clock sample or a kept-copy read needs only the sending socket.
    sockets: &'a OnceCell<Vec<WebSocket>>,
}

fn unavailable(error: Error) -> Unavailable {
    console_error!("storage: {error}");
    Unavailable
}

impl<'a> Platform for Here<'a> {
    type Conn = &'a WebSocket;

    fn now_us(&self) -> i64 {
        Date::now().as_millis() as i64 * 1000
    }

    fn connections(&self) -> Vec<Self::Conn> {
        self.sockets.get_or_init(|| self.room.state.get_websockets()).iter().collect()
    }

    fn member(&self, conn: Self::Conn) -> Option<Member> {
        conn.deserialize_attachment::<Member>().ok().flatten()
    }

    fn set_member(&mut self, conn: Self::Conn, member: &Member) {
        let _ = conn.serialize_attachment(member);
    }

    fn send(&mut self, conn: Self::Conn, frame: &[u8]) {
        let _ = conn.send_with_bytes(frame);
    }

    fn close(&mut self, conn: Self::Conn, refusal: Refusal) {
        let _ = conn.close(Some(refusal.code()), Some(refusal.name()));
    }

    fn count(&mut self, what: Count) {
        // Cloudflare counts connections and messages itself; refusals are counted from these lines.
        if let Count::Refused(refusal) = what {
            console_log!("refused {}", refusal.name());
        }
    }

    async fn load(&mut self, key: Key) -> std::result::Result<Option<Vec<u8>>, Unavailable> {
        let value = self.room.state.storage().get::<serde_bytes::ByteBuf>(key.name()).await.map_err(unavailable)?;
        Ok(value.map(serde_bytes::ByteBuf::into_vec))
    }

    async fn alarm_at_us(&mut self) -> std::result::Result<Option<i64>, Unavailable> {
        self.room.state.storage().get_alarm().await.map(|at| at.map(|ms| ms * 1000)).map_err(unavailable)
    }

    async fn commit(&mut self, put: &[(Key, &[u8])], erase: &[Key], alarm: Alarm) -> std::result::Result<(), Unavailable> {
        let storage = self.room.state.storage();
        let write = async {
            if !put.is_empty() {
                let values = js_sys::Object::new();
                for (key, bytes) in put {
                    js_sys::Reflect::set(&values, &key.name().into(), &js_sys::Uint8Array::from(*bytes))?;
                }
                storage.put_multiple_raw(values).await?;
            }
            Ok::<_, Error>(())
        };
        let remove = async {
            if !erase.is_empty() {
                storage.delete_multiple(erase.iter().map(|k| k.name()).collect()).await?;
            }
            Ok::<_, Error>(())
        };
        let schedule = async {
            match alarm {
                Alarm::Keep => Ok(()),
                Alarm::At(at) => storage.set_alarm(ScheduledTime::new(js_sys::Date::new(&(at as f64 / 1000.0).into()))).await,
                Alarm::Clear => storage.delete_alarm().await,
            }
        };
        // Durable Objects commit writes issued without an intervening await in one transaction.
        futures_util::try_join!(write, remove, schedule).map(|_| ()).map_err(unavailable)
    }

    async fn may_open_room(&mut self, address: &str) -> bool {
        let Ok(limiter) = self.room.env.rate_limiter("NEW_ROOMS") else {
            console_error!("no NEW_ROOMS rate limiter: rooms are opened without a limit");
            return true;
        };
        // A limiter that fails lets the room open: this limit is a guard, not a gate.
        match limiter.limit(address.to_string()).await {
            Ok(outcome) => outcome.success,
            Err(_) => {
                console_error!("the new-room limiter failed");
                true
            }
        }
    }
}
